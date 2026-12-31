use super::*;

/// Only native turns without a journal need to be supplied with a fork request.
pub fn fork_history_fallback<'a>(base: &Path, session: &'a Session) -> Result<Option<&'a Session>, String> {
    if session.turns.is_empty() || events::has_records(base, &session.id.0)? {
        return Ok(None);
    }
    Ok(Some(session))
}

pub(crate) fn fork_history(
    base: &Path, thread_id: &crate::agent::ThreadId, native_history: Option<&Session>,
) -> Result<Vec<ThreadEvent>, String> {
    let records = events::load(base, &thread_id.0)?;
    if !records.is_empty() {
        return Ok(records);
    }
    let Some(session) = native_history else { return Ok(records) };
    let mut records = Vec::new();
    for turn in &session.turns {
        let turn_id = format!("inherited-{}", turn.index);
        let at = turn.started_at.or(session.started_at).unwrap_or_default();
        let mut push = |event| records.push(ThreadEvent {
            thread_id: thread_id.clone(),
            seq: records.len() as u64 + 1,
            at_ms: at,
            event,
        });
        push(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
        for (index, item) in turn.items.iter().enumerate() {
            if let TurnItem::OutputPreviews { previews } = item {
                push(AgentEvent::OutputPreviews {
                    turn_id: turn_id.clone(), item_id: format!("{turn_id}-{index}"), previews: previews.clone(),
                });
                continue;
            }
            if let TurnItem::OutputImages { images, tool } = item {
                push(AgentEvent::OutputImages {
                    turn_id: turn_id.clone(), item_id: format!("{turn_id}-{index}"), images: images.clone(), tool: *tool,
                });
                continue;
            }
            let (kind, text) = match item {
                TurnItem::UserMessage { text } => (ItemKind::UserMessage, text),
                TurnItem::AssistantMessage { text } => (ItemKind::AgentMessage, text),
                TurnItem::Reasoning { text } => (ItemKind::Reasoning, text),
                _ => continue,
            };
            push(AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: format!("{turn_id}-{index}"),
                phase: ItemPhase::Completed, kind, text: text.clone(), exit_code: None, outcome: None,
            });
        }
        let outcome = match &turn.status {
            TurnStatus::Completed => TurnOutcome::Completed,
            _ => TurnOutcome::Interrupted,
        };
        push(AgentEvent::TurnCompleted { turn_id, outcome });
    }
    Ok(records)
}

pub fn turn_ids(base: &Path, thread_id: &str) -> Vec<String> {
    let Ok(records) = events::load(base, thread_id) else {
        return Vec::new();
    };
    let claude = load_meta(base, thread_id).is_some_and(|meta| meta.agent == "claude");
    visible_turn_ids(&records, claude)
}

pub fn visible_turn_ids(records: &[ThreadEvent], claude: bool) -> Vec<String> {
    let mut turns = VisibleTurnIds::default();
    for record in records {
        turns.apply(&record.event, claude);
    }
    turns.ids
}

#[derive(Default)]
pub(super) struct VisibleTurnIds {
    pub(super) ids: Vec<String>,
    pub(super) explicit: bool,
}

impl VisibleTurnIds {
    pub(super) fn apply(&mut self, event: &AgentEvent, claude: bool) {
        match event {
            AgentEvent::Started { .. } => self.explicit = false,
            AgentEvent::TurnStarted { turn_id } => {
                self.ids.push(turn_id.clone());
                self.explicit = true;
            }
            AgentEvent::TurnCompleted { turn_id, .. } => {
                if claude && !self.explicit {
                    self.ids.push(turn_id.clone());
                }
                self.explicit = false;
            }
            AgentEvent::TurnReverted { before_turn_id, .. } => {
                if let Some(pos) = self.ids.iter().rposition(|id| id == before_turn_id) {
                    self.ids.truncate(pos);
                }
            }
            _ => {}
        }
    }
}

pub fn truncate_before(base: &Path, thread_id: &str, before_turn_id: &str) -> Result<u32, String> {
    let records = events::load(base, thread_id).map_err(|e| e.to_string())?;
    let cut = records.iter().position(|event| {
        matches!(&event.event, AgentEvent::TurnStarted { turn_id } if turn_id == before_turn_id)
    });
    let Some(cut) = cut else {
        return Err("指定のターンがありません".into());
    };
    let path = log_path(base, thread_id).map_err(|e| e.to_string())?;
    let keep = &records[..cut];
    let mut raw = String::new();
    for event in keep {
        raw.push_str(&serde_json::to_string(event).map_err(|e| e.to_string())?);
        raw.push('\n');
    }
    fs::write(&path, raw).map_err(|e| e.to_string())?;
    Ok((records.len() - keep.len()) as u32)
}

/// 保存した会話と同じ場所で起動する。会話の再開と、新しい会話への再起動で共用する。
pub fn owned_start_params(
    base: &Path, thread: &crate::agent::ThreadId, session: &Session,
    permission: crate::session::PermissionMode, options: &crate::agent::TurnOptions,
    resume: bool,
) -> Result<(crate::agent::StartParams, u64), String> {
    let (mut params, seq, previous) = owned_params(base, thread, session, permission, options)?;
    if resume {
        params.resume_native_id = Some(previous.ok_or("会話 ID がありません")?);
    }
    Ok((params, seq))
}

pub fn owned_restart_params(
    base: &Path, thread: &crate::agent::ThreadId, session: &Session,
    permission: crate::session::PermissionMode,
) -> Result<(crate::agent::StartParams, u64, Option<String>), String> {
    owned_params(base, thread, session, permission, &Default::default())
}

#[derive(Default)]
pub(super) struct OwnedResumeInfo {
    pub(super) has_events: bool,
    pub(super) max_seq: u64,
    pub(super) native_id: Option<String>,
    pub(super) model: Option<String>,
}

pub(super) fn scan_owned_resume_info(
    base: &Path,
    thread_id: &str,
    meta: Option<&ThreadMeta>,
) -> Result<OwnedResumeInfo, &'static str> {
    const TAIL_EVENTS: usize = 32;
    let path = log_path(base, thread_id)?;
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(OwnedResumeInfo::default()),
        Err(_) => return Err("会話の履歴を読めません"),
    };
    let metadata_has_native = meta.and_then(|meta| meta.native_session_id.as_deref())
        .is_some_and(|id| !id.is_empty() && id != thread_id);
    let metadata_has_model = meta.and_then(|meta| meta.model.as_deref())
        .is_some_and(|value| !value.is_empty());
    let mut has_events = false;
    let mut max_seq = 0u64;
    let mut last_seq = None;
    let mut reversed = false;
    let mut valid_events = 0usize;
    let mut native_id: Option<(u64, String)> = None;
    let mut model: Option<(u64, String)> = None;
    let mut inspect = |line: &[u8]| {
        let Ok(event) = serde_json::from_slice::<ThreadEvent>(line) else {
            return None;
        };
        has_events = true;
        max_seq = max_seq.max(event.seq);
        if last_seq.is_some_and(|later| event.seq > later) {
            reversed = true;
            return Some(());
        }
        last_seq = Some(event.seq);
        valid_events += 1;
        match event.event {
            AgentEvent::Started { native_session_id, model: next_model } => {
                if !native_session_id.is_empty()
                    && native_id.as_ref().is_none_or(|(seq, _)| event.seq > *seq)
                {
                    native_id = Some((event.seq, native_session_id));
                }
                if !next_model.is_empty()
                    && model.as_ref().is_none_or(|(seq, _)| event.seq > *seq)
                {
                    model = Some((event.seq, next_model));
                }
            }
            AgentEvent::TurnReverted { native_session_id: Some(id), .. }
                if native_id.as_ref().is_none_or(|(seq, _)| event.seq > *seq) =>
            {
                native_id = Some((event.seq, id));
            }
            _ => {}
        }
        (valid_events >= TAIL_EVENTS
            && (native_id.is_some() || metadata_has_native)
            && (model.is_some() || metadata_has_model))
            .then_some(())
    };
    events::find_from_log_end(file, &mut inspect).map_err(|_| "会話の履歴を読めません")?;
    if reversed {
        return scan_owned_resume_info_forward(base, thread_id);
    }
    Ok(OwnedResumeInfo { has_events, max_seq, native_id: native_id.map(|(_, value)| value), model: model.map(|(_, value)| value) })
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

fn extract_seq_fast(bytes: &[u8]) -> Option<u64> {
    if !bytes.starts_with(b"{") || !bytes.ends_with(b"}") {
        return None;
    }
    let mut i = 0;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                if depth == 1 && bytes[i..].starts_with(b"\"seq\"") {
                    let mut j = i + 5;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b':' {
                        j += 1;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        let start = j;
                        let mut val = 0u64;
                        while j < bytes.len() && bytes[j].is_ascii_digit() {
                            val = val.checked_mul(10)?.checked_add(u64::from(bytes[j] - b'0'))?;
                            j += 1;
                        }
                        if j > start
                            && (j == bytes.len() || matches!(bytes[j], b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n'))
                        {
                            return Some(val);
                        }
                        return None;
                    }
                }
                in_string = true;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    None
}

fn scan_owned_resume_info_forward(base: &Path, thread_id: &str) -> Result<OwnedResumeInfo, &'static str> {
    use std::io::BufRead;

    #[derive(Deserialize)]
    struct SeqLine {
        pub(super) seq: u64,
    }

    let path = log_path(base, thread_id)?;
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(OwnedResumeInfo::default()),
        Err(_) => return Err("会話の履歴を読めません"),
    };
    let mut reader = std::io::BufReader::new(file);
    let mut buf = Vec::new();
    let mut has_events = false;
    let mut max_seq = 0u64;
    let mut state_events: Vec<(usize, u64, usize, Option<String>, Option<String>)> = Vec::new();
    let mut line_index = 0usize;
    let mut process = events::ProcessGeneration::default();

    loop {
        buf.clear();
        let read = reader.read_until(b'\n', &mut buf).map_err(|_| "会話の履歴を読めません")?;
        if read == 0 {
            break;
        }
        let Ok(text) = std::str::from_utf8(&buf) else {
            process.interrupt();
            line_index += 1;
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let bytes = trimmed.as_bytes();
        if contains_subslice(bytes, b"\"started\"")
            || contains_subslice(bytes, b"\"turn_reverted\"")
            || contains_subslice(bytes, b"\"exited\"")
            || contains_subslice(bytes, b"\"title\"")
        {
            if let Ok(ev) = serde_json::from_str::<ThreadEvent>(trimmed) {
                has_events = true;
                max_seq = max_seq.max(ev.seq);
                process.observe(&ev);
                let generation = process.generation();
                match ev.event {
                    AgentEvent::Started { native_session_id, model } => {
                        state_events.push((
                            generation,
                            ev.seq,
                            line_index,
                            (!native_session_id.is_empty()).then_some(native_session_id),
                            (!model.is_empty()).then_some(model),
                        ));
                    }
                    AgentEvent::TurnReverted { native_session_id: Some(id), .. } => {
                        state_events.push((generation, ev.seq, line_index, Some(id), None));
                    }
                    _ => {}
                }
            } else {
                process.interrupt();
            }
        } else if let Some(seq) = extract_seq_fast(bytes)
            .or_else(|| serde_json::from_str::<SeqLine>(trimmed).ok().map(|line| line.seq))
        {
            has_events = true;
            max_seq = max_seq.max(seq);
            process.observe_other(seq);
        }
        line_index += 1;
    }

    state_events.sort_by_key(|(generation, seq, order, _, _)| (*generation, *seq, *order));
    let mut native_id = None;
    let mut model = None;
    for (_, _, _, next_native, next_model) in state_events {
        if next_native.is_some() {
            native_id = next_native;
        }
        if next_model.is_some() {
            model = next_model;
        }
    }
    Ok(OwnedResumeInfo { has_events, max_seq, native_id, model })
}

fn owned_params(
    base: &Path, thread: &crate::agent::ThreadId, session: &Session,
    permission: crate::session::PermissionMode, options: &crate::agent::TurnOptions,
) -> Result<(crate::agent::StartParams, u64, Option<String>), String> {
    let meta = load_meta(base, &thread.0);
    let info = scan_owned_resume_info(base, &thread.0, meta.as_ref()).map_err(|_| "会話の履歴を読めません")?;
    if !info.has_events && meta.is_none() {
        return Err("会話の履歴を読めません".into());
    }
    let meta_cwd = meta.as_ref().and_then(|item| item.cwd.as_deref()).map(PathBuf::from);
    let meta_location = meta.as_ref().and_then(|item| item.location.clone()).or_else(|| {
        let (distro, _) = location::unc_linux(meta.as_ref()?.cwd.as_deref()?)?;
        Some(Location::Wsl { distro })
    });
    let saved_native = info.native_id.or_else(|| meta.as_ref().and_then(|item| item.native_session_id.clone()));
    let saved_model = info.model.or_else(|| meta.as_ref().and_then(|item| item.model.clone()));
    let cwd = meta_cwd.or_else(|| session.cwd.clone()).ok_or("フォルダがありません")?;
    let location = meta_location.or_else(|| session.location.clone()).unwrap_or_default();
    let previous = saved_native.filter(|id| id != &thread.0);
    let provider = session.agent.runtime_name();
    let additional_folders = crate::agent_projects::project_of(base, &crate::threads::ThreadKey::for_runtime(provider, &thread.0))
        .and_then(|id| id.map_or(Ok(None), |id| crate::agent_projects::load(base, &id)))
        .unwrap_or_else(|error| {
            crate::dlog::err("agent_projects.resume_folders", &format!("thread={} {error}", thread.0));
            None
        })
        .map(|project| project.additional_folders(provider, &location, &cwd.to_string_lossy()))
        .unwrap_or_default();
    let params = crate::agent::StartParams {
        project: None,
        side_session: meta.as_ref().is_some_and(|item| item.side_session),
        account_profile: meta.and_then(|item| item.account_profile),
        cwd,
        additional_folders,
        model: options.model.clone().or(saved_model).or_else(|| session.model.model.clone()),
        permission_mode: options.permission_mode.clone().unwrap_or(permission),
        initial_prompt: None,
        resume_native_id: None,
        service_tier: options.service_tier,
        fork_from_native_id: None,
        effort: options.effort.clone(),
        location,
    };
    Ok((params, info.max_seq, previous))
}

pub fn trim_after_turn(session: &mut Session, before_index: u32) {
    session.turns.retain(|turn| turn.index < before_index);
}

// ACP の出力通知にはターン番号の代わりにセッション番号が載る。
pub(super) fn output_turn_id<'a>(id: &'a str, native: Option<&str>, last_started: Option<&'a str>) -> &'a str {
    if native == Some(id) {
        last_started.unwrap_or(id)
    } else {
        id
    }
}
