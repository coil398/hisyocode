//! 会話本文は自前イベント履歴から復元する。

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent::location::{self, Location};
use crate::agent::{
    AgentEvent, ApprovalDecision, ApprovalKind as AgentApprovalKind, DeltaStream, ItemKind,
    ItemOutcome, ItemPhase, ThreadEvent,
    TurnOutcome,
};
use crate::events::{self, events_dir, log_path};
use crate::session::{CommandEnd, 
    AgentKind, ApprovalKind, ApprovalRequest, ModelSelection, Session, SessionId,
    Timestamp, TokenUsage, ToolOperation, ToolUpdate, Turn, TurnEventIds, TurnItem, TurnStatus,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadMeta {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub side_session: bool,
    #[serde(default, alias = "codexProfile", skip_serializing_if = "Option::is_none")]
    pub account_profile: Option<String>,
    pub thread_id: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

pub fn meta_path(base: &Path, thread_id: &str) -> Result<PathBuf, &'static str> {
    let log = log_path(base, thread_id)?;
    Ok(log.with_extension("meta.json"))
}

pub fn save_meta(base: &Path, meta: &ThreadMeta) -> Result<(), String> {
    let path = meta_path(base, &meta.thread_id).map_err(|e| e.to_string())?;
    let mut touched = TOUCHED_META.lock().unwrap_or_else(|err| err.into_inner());
    write_meta(&path, meta)?;
    touched.remove(&path);
    Ok(())
}

fn write_meta(path: &Path, meta: &ThreadMeta) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| "meta dir missing".to_string())?;
    events::ensure_dir(dir).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(meta).map_err(|e| e.to_string())?;
    events::save_atomic(dir, path, &bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
thread_local! {
    static META_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn load_meta(base: &Path, thread_id: &str) -> Option<ThreadMeta> {
    let path = meta_path(base, thread_id).ok()?;
    #[cfg(test)]
    META_READS.set(META_READS.get() + 1);
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn live_meta(supervisor: &crate::agent::Supervisor, info: &crate::agent::ThreadInfo) -> Option<ThreadMeta> {
    let (provider, params, _) = supervisor.start_meta(&info.thread_id)?;
    Some(ThreadMeta {
        side_session: params.side_session,
        account_profile: params.account_profile,
        thread_id: info.thread_id.0.clone(),
        agent: provider.0,
        cwd: Some(params.cwd.to_string_lossy().into_owned()),
        location: Some(params.location),
        title: info.prompt_title.clone(),
        native_session_id: info.native_session_id.clone(),
        model: params.model,
        parent: None,
    })
}

/// スレッドが最後に使ったモデル。まだ記録がなければ起動時の指定を返す。
pub fn current_model(base: &Path, meta: &ThreadMeta) -> Option<String> {
    let native = (meta.agent == "codex").then_some(meta.native_session_id.as_deref()).flatten().and_then(|id| {
        // Codex の会話 ID は UUIDv7 で、先頭 48 ビットが作成時刻。
        let started_at = uuid::Uuid::parse_str(id).ok().filter(|id| id.get_version_num() == 7)
            .map(|id| (id.as_u128() >> 80) as u64);
        crate::agent::codex::native_transcript(
            base, meta.location.as_ref().unwrap_or(&Location::Native), id,
            meta.account_profile.as_deref(), started_at,
        ).and_then(|path| crate::agent::codex::native_model(&path))
    });
    native.or_else(|| load_meta(base, &meta.thread_id).and_then(|saved| saved.model))
        .or_else(|| meta.model.clone())
}

/// 本文が届かなかったスレッドを一覧から隠す。履歴と入力待ちの内容は保持する。
pub fn hide_if_no_prompt(base: &Path, thread_id: &str) -> bool {
    let Ok(records) = events::load(base, thread_id) else { return false };
    if records.iter().any(|record| matches!(
        &record.event,
        AgentEvent::Item { kind: ItemKind::UserMessage, .. } | AgentEvent::Attachment { .. }
    )) {
        return false;
    }
    let Some(meta) = load_meta(base, thread_id) else { return false };
    let session = session_from_events(thread_id, Some(&meta), &records);
    let key = crate::threads::ThreadKey::of(&session);

    #[derive(Deserialize)]
    struct Draft { #[serde(default)] text: String }
    let drafts_path = base.join(".hisyocode").join("drafts.json");
    let drafts: BTreeMap<String, Draft> = match fs::read_to_string(drafts_path) {
        Ok(raw) => match serde_json::from_str(&raw) { Ok(drafts) => drafts, Err(_) => return false },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(_) => return false,
    };
    if drafts.get(&format!("thread:{}", key.0)).is_some_and(|draft| !draft.text.trim().is_empty()) {
        return false;
    }
    let Ok(queue) = crate::queue::QueueStore::load(base) else { return false };
    if queue.threads.get(&key).is_some_and(|thread| !thread.items.is_empty()) {
        return false;
    }
    let Ok(mut store) = crate::threads::MetaStore::load(base) else { return false };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    let undo = store.delete(key.clone(), now);
    let meta = store.threads.get(&key).cloned();
    if crate::threads::MetaStore::save_edits(base, &[(undo, meta)], false).is_err() {
        return false;
    }
    crate::dlog::kv("events.hide_empty", &[("thread", thread_id)]);
    true
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub files: u32,
    pub bytes: u64,
}

pub fn usage(base: &Path) -> Usage {
    let root = events_dir(base);
    let mut out = Usage::default();
    let Ok(entries) = list_event_files(&root, false) else {
        return out;
    };
    for path in entries {
        out.files += 1;
        out.bytes += fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    }
    out
}

pub fn list_thread_ids(base: &Path) -> Vec<String> {
    let root = events_dir(base);
    let Ok(files) = list_event_files(&root, false) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for path in files {
        if let Some(id) = thread_id_from_path(&root, &path, ".jsonl") {
            ids.push(id);
        }
    }
    ids.sort();
    ids
}

pub(crate) fn plan_candidate_ids(base: &Path) -> Result<Vec<String>, String> {
    let root = events_dir(base);
    let files = list_event_files(&root, true)?;
    Ok(files.into_iter().filter_map(|path| {
        let suffix = if path.extension().is_some_and(|ext| ext == "jsonl") {
            ".jsonl"
        } else {
            ".meta.json"
        };
        thread_id_from_path(&root, &path, suffix)
    }).collect())
}

fn list_event_files(root: &Path, include_meta: bool) -> Result<Vec<PathBuf>, String> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>, include_meta: bool) -> Result<(), String> {
        let entries = fs::read_dir(dir).map_err(|e| e.to_string())?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out, include_meta)?;
            } else if path.extension().is_some_and(|ext| ext == "jsonl")
                || (include_meta && path.file_name().and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".meta.json")))
            {
                out.push(path);
            }
        }
        Ok(())
    }
    walk(root, &mut out, include_meta)?;
    Ok(out)
}

fn thread_id_from_path(root: &Path, path: &Path, suffix: &str) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts: Vec<String> = rel
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    if let Some(last) = parts.last_mut() {
        if let Some(stem) = last.strip_suffix(suffix) {
            *last = stem.to_string();
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

pub fn append(base: &Path, event: &ThreadEvent) -> Result<(), String> {
    events::append(base, event).map_err(|e| e.to_string())
}

pub fn replay(base: &Path, thread_id: &str) -> Result<Session, String> {
    replay_with_supervisor(base, thread_id, None)
}

/// Checkpoint numbering follows the journal reducer, including legacy
/// implicit turns and reverts. Native history only enriches existing turns.
pub fn next_turn_number(base: &Path, thread_id: &str) -> Result<u32, String> {
    use std::io::BufRead;

    let path = log_path(base, thread_id).map_err(|error| error.to_string())?;
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(1),
        Err(err) => return Err(err.to_string()),
    };
    let meta = load_meta(base, thread_id);
    let mut replay = ReplayState::new(thread_id, meta.as_ref());
    let mut reader = std::io::BufReader::new(file);
    let mut buf = Vec::new();
    let mut any_event = false;
    let mut prev_seq: Option<u64> = None;

    #[derive(Deserialize)]
    struct FastTurnEvent<'a> {
        seq: u64,
        #[serde(borrow)]
        event: FastTurnKind<'a>,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum FastTurnKind<'a> {
        Delta {
            #[serde(borrow)]
            turn_id: Cow<'a, str>,
            #[serde(borrow)]
            item_id: Cow<'a, str>,
            stream: DeltaStream,
        },
        GoalUpdated,
        GoalCleared,
        Title,
        AvailableCommands,
        Status,
        GuardianWarning,
        Approval,
        ApprovalResolved,
        Usage,
        ContextWindow,
        ContextCompacted,
        RateLimits,
        Warning,
        Error,
        Subagent,
        Attachment,
        Started,
        TurnStarted,
        TurnCompleted,
        TurnReverted,
        Item,
        OutputPreviews,
        OutputImages,
        ReportedUsage,
        AutoCompactionStarted,
        AutoCompacted,
        QuestionsAnswered,
        CacheCompactionStarted,
        Compacting,
        ApprovalReview,
        Exited,
    }

    loop {
        buf.clear();
        let read = reader.read_until(b'\n', &mut buf).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        let line = std::str::from_utf8(&buf)
            .map_err(|_| "会話の履歴を読めません: ファイルに壊れた行があります".to_string())?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(fast) = serde_json::from_str::<FastTurnEvent<'_>>(trimmed) else {
            if let Ok(ev) = serde_json::from_str::<ThreadEvent>(trimmed) {
                if prev_seq.is_some_and(|prev| ev.seq <= prev) {
                    return next_turn_number_full(base, thread_id, meta.as_ref());
                }
                prev_seq = Some(ev.seq);
                any_event = true;
                replay.apply(&ev, None, None);
            }
            continue;
        };
        if prev_seq.is_some_and(|prev| fast.seq <= prev) {
            return next_turn_number_full(base, thread_id, meta.as_ref());
        }
        prev_seq = Some(fast.seq);
        any_event = true;
        match fast.event {
            FastTurnKind::Delta { turn_id, item_id, stream } => {
                let is_claude = replay.session.agent == AgentKind::Claude;
                let skippable = if is_claude
                    && item_id.len() == 36
                    && item_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
                    && stream == DeltaStream::CommandOutput
                {
                    true
                } else if replay.hook_preamble.is_none() && (!is_claude || replay.last_started.is_some()) {
                    let resolved_turn_id = output_turn_id(
                        turn_id.as_ref(),
                        replay.native.as_deref(),
                        replay.last_started.as_deref(),
                    );
                    if !resolved_turn_id.is_empty() && replay.turn_index.contains_key(resolved_turn_id) {
                        if !is_claude {
                            true
                        } else {
                            let effective_item = if item_id.len() == 36
                                && item_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
                            {
                                match stream {
                                    DeltaStream::Message => "legacy-claude-text",
                                    DeltaStream::UserMessage => item_id.as_ref(),
                                    DeltaStream::Reasoning => "legacy-claude-thought",
                                    DeltaStream::CommandOutput => unreachable!(),
                                }
                            } else {
                                item_id.as_ref()
                            };
                            let key = if stream == DeltaStream::Reasoning {
                                reasoning_item_key(effective_item)
                            } else {
                                Cow::Borrowed(effective_item)
                            };
                            !claude_provider_item(key.as_ref()) || replay.items.contains_key(key.as_ref())
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !skippable {
                    if let Ok(ev) = serde_json::from_str::<ThreadEvent>(trimmed) {
                        replay.apply(&ev, None, None);
                    }
                }
            }
            FastTurnKind::GoalUpdated
            | FastTurnKind::GoalCleared
            | FastTurnKind::Title
            | FastTurnKind::AvailableCommands
            | FastTurnKind::GuardianWarning
            | FastTurnKind::Approval
            | FastTurnKind::ApprovalResolved
            | FastTurnKind::Usage
            | FastTurnKind::ContextWindow
            | FastTurnKind::ContextCompacted
            | FastTurnKind::Compacting
            | FastTurnKind::RateLimits
            | FastTurnKind::Warning
            | FastTurnKind::Error
            | FastTurnKind::Subagent
            | FastTurnKind::Attachment => {}
            FastTurnKind::Status if !replay.cache_compacting => {}
            FastTurnKind::Status
            | FastTurnKind::Started
            | FastTurnKind::TurnStarted
            | FastTurnKind::TurnCompleted
            | FastTurnKind::TurnReverted
            | FastTurnKind::Item
            | FastTurnKind::OutputPreviews
            | FastTurnKind::OutputImages
            | FastTurnKind::ReportedUsage
            | FastTurnKind::AutoCompactionStarted
            | FastTurnKind::AutoCompacted
            | FastTurnKind::QuestionsAnswered
            | FastTurnKind::CacheCompactionStarted
            | FastTurnKind::ApprovalReview
            | FastTurnKind::Exited => {
                if let Ok(ev) = serde_json::from_str::<ThreadEvent>(trimmed) {
                    replay.apply(&ev, None, None);
                }
            }
        }
    }
    if !any_event {
        return Ok(1);
    }
    Ok((replay.session.turns.len() + 1) as u32)
}

fn next_turn_number_full(base: &Path, thread_id: &str, meta: Option<&ThreadMeta>) -> Result<u32, String> {
    let records = events::load(base, thread_id).map_err(|error| error.to_string())?;
    if records.is_empty() {
        return Ok(1);
    }
    let mut replay = ReplayState::new(thread_id, meta);
    for event in &records {
        replay.apply(event, None, None);
    }
    Ok((replay.session.turns.len() + 1) as u32)
}

pub fn replay_with_supervisor(
    base: &Path, thread_id: &str, supervisor: Option<&crate::agent::Supervisor>,
) -> Result<Session, String> {
    let _timer = crate::dlog::slow("events.replay");
    let events = events::load(base, thread_id).map_err(|e| e.to_string())?;
    Ok(replay_loaded(base, thread_id, supervisor, &events))
}

/// A handoff can start as soon as the supervisor marks a turn idle, before its log append.
pub fn replay_with_live_tail(
    base: &Path, thread_id: &str, supervisor: Option<&crate::agent::Supervisor>,
) -> Result<Session, String> {
    let _timer = crate::dlog::slow("events.replay");
    let mut events = events::load(base, thread_id).map_err(|e| e.to_string())?;
    let last_seq = events.last().map_or(0, |event| event.seq);
    if let Some(window) = supervisor.and_then(|supervisor| {
        supervisor.events_since(&crate::agent::ThreadId(thread_id.into()), last_seq).ok()
    }) {
        events.extend(window.events);
    }
    Ok(replay_loaded(base, thread_id, supervisor, &events))
}

fn replay_loaded(
    base: &Path, thread_id: &str, supervisor: Option<&crate::agent::Supervisor>, events: &[ThreadEvent],
) -> Session {
    let (mut session, process_started_seq) = replay_raw(base, thread_id, events);
    finish_live(supervisor, thread_id, &mut session, process_started_seq);
    session
}

fn replay_raw(base: &Path, thread_id: &str, events: &[ThreadEvent]) -> (Session, Option<u64>) {
    let meta = load_meta(base, thread_id);
    let mut session = session_from_events(thread_id, meta.as_ref(), events);
    let legacy_end = session.turns.iter().position(has_user_message).unwrap_or(session.turns.len());
    let process_started_seq = events.iter().rfind(|event| matches!(event.event, AgentEvent::Started { .. }))
        .map(|event| event.seq);
    finish_replay(base, thread_id, &mut session, legacy_end, |_| true, &mut Default::default());
    apply_native_title(base, thread_id, &mut session);
    apply_native_effort(base, thread_id, meta.as_ref(), &mut session);
    (session, process_started_seq)
}

fn apply_native_effort(base: &Path, thread_id: &str, meta: Option<&ThreadMeta>, session: &mut Session) {
    if session.agent != AgentKind::Claude || session.id.0 == thread_id || session.model.effort.is_some() {
        return;
    }
    let Some(cwd) = session.cwd.as_ref() else { return };
    let effort = crate::agent::claude::native_effort(
        base, &session.location.clone().unwrap_or_default(), cwd, &session.id.0,
        meta.and_then(|m| m.account_profile.as_deref()),
    );
    session.model.effort = effort.as_deref().map(crate::scan::parse_effort);
}

fn apply_native_title(base: &Path, thread_id: &str, session: &mut Session) {
    if session.id.0 != thread_id {
        if let Some(title) = crate::provider_titles::owned_title(base, session) {
            session.title = Some(title);
            session.title_from_provider = true;
        }
    }
}

/// サイドバーと同じ順で表示タイトルを決める。手動、プロバイダー、自動生成、最初の依頼の順。
pub fn presented_title(
    base: &Path,
    thread_id: &str,
    session: &mut Session,
    meta: Option<&crate::threads::ThreadMeta>,
) -> Option<String> {
    if session.id.0 == thread_id {
        if let Some(native_id) = native_session_id(base, thread_id) {
            session.id = SessionId(native_id);
        }
    }
    apply_native_title(base, thread_id, session);
    crate::titles::preferred(session, meta)
        .filter(|title| !title.trim().is_empty())
        .map(str::to_owned)
}

pub fn finish_summary(
    base: &Path, thread_id: &str, supervisor: Option<&crate::agent::Supervisor>,
    session: &mut Session, process_started_seq: Option<u64>,
) {
    finish_replay(base, thread_id, session, 0, |_| false, &mut Default::default());
    finish_live(supervisor, thread_id, session, process_started_seq);
    apply_native_title(base, thread_id, session);
}

/// Settle open turns and approvals against the running process. This can wait for the resident supervisor.
pub fn finish_live(
    supervisor: Option<&crate::agent::Supervisor>, thread_id: &str,
    session: &mut Session, process_started_seq: Option<u64>,
) {
    finish_status(|| supervisor.map_or(Ok(None), |supervisor| {
        supervisor.history_state(&crate::agent::ThreadId(thread_id.into()))
    }), session, process_started_seq);
}

fn finish_replay(
    base: &Path, thread_id: &str, session: &mut Session,
    legacy_end: usize, materialized: impl Fn(usize) -> bool,
    images: &mut crate::scan::CodexImages,
) {
    if session.agent == AgentKind::Claude && session.id.0 != thread_id
        && (session.title.is_none() || (0..legacy_end).any(&materialized))
    {
        if let Some(cwd) = session.cwd.as_ref() {
            if let Ok(native) = crate::agent::claude::native_turns(
                base, &session.location.clone().unwrap_or_default(), cwd, &session.id.0,
                load_meta(base, thread_id).and_then(|m| m.account_profile).as_deref(),
            ) {
                if session.title.is_none() {
                    session.title = native.iter().find(|turn| crate::scan::injected_user_turn(&turn.prompt).is_none())
                        .and_then(|turn| crate::titles::from_prompt(&turn.prompt));
                }
                for pos in (0..legacy_end).filter(|&pos| materialized(pos)) {
                    if let Some(prompt) = legacy_native_prompt(&session.turns, pos, &native) {
                        session.turns[pos].prepend_user_message(prompt.to_owned());
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    if needs_legacy_codex_location(session, thread_id) {
        let roots = crate::scan::roots(base).into_iter().filter_map(|root| {
            if root.runtime != "codex" { return None; }
            let (distro, _) = location::unc_linux(&root.path.to_string_lossy())?;
            Some((Location::Wsl { distro }, root.path))
        });
        restore_legacy_codex_location(session, roots);
    }
    if session.agent == AgentKind::Codex && session.id.0 != thread_id {
        let profile = load_meta(base, thread_id).and_then(|meta| meta.account_profile);
        if let Some(path) = crate::agent::codex::native_transcript(
            base, session.location.as_ref().unwrap_or(&Location::Native), &session.id.0,
            profile.as_deref(), session.started_at,
        ) {
            if let Some(model) = crate::agent::codex::native_model(&path) {
                session.model.model = Some(model);
            }
            restore_codex_images(session, &path, images);
        }
    }
}

fn restore_codex_images(session: &mut Session, path: &Path, index: &mut crate::scan::CodexImages) {
    if !session.turns.iter().any(|turn| !turn.event_ids.image_items.is_empty()) {
        return;
    }
    if let Err(error) = index.refresh(path) {
        crate::dlog::err("events.codex_images", &error.to_string());
        return;
    }
    for turn in &mut session.turns {
        for (&slot, id) in &turn.event_ids.image_items {
            if let Some(TurnItem::OutputImages { images, .. }) = turn.items.get_mut(slot) {
                if let Some(source) = index.embedded(id) {
                    images[0].source = source.clone();
                }
            }
        }
    }
}

fn has_user_message(turn: &Turn) -> bool {
    turn.items.iter().any(|item| matches!(item, TurnItem::UserMessage { .. }))
}

fn legacy_native_prompt<'a>(
    turns: &[Turn], pos: usize, native: &'a [crate::agent::claude::NativeTurn],
) -> Option<&'a str> {
    // Legacy logs start a turn with its first output, after Claude records the prompt.
    let start = turns[pos].started_at?;
    let prior = pos.checked_sub(1).and_then(|pos| turns[pos].completed_at.or(turns[pos].started_at));
    let prompt = native.iter().rev().find(|turn| {
        turn.at_ms.is_some_and(|at| at <= start && prior.is_none_or(|prior| at > prior))
    }).or_else(|| {
        // Preserve recovery for a single old turn whose native record has no timestamp.
        match native {
            [only] if turns.len() == 1 && only.at_ms.is_none() && turns[pos].completed_at.is_some() => Some(only),
            _ => None,
        }
    })?;
    crate::scan::injected_user_turn(&prompt.prompt).is_none().then_some(&prompt.prompt)
}

fn finish_status(
    live: impl FnOnce() -> Result<Option<(std::collections::BTreeSet<String>, Option<u64>)>, crate::agent::AgentError>,
    session: &mut Session, process_started_seq: Option<u64>,
) {
    if session.pending_approvals.is_empty() && session.compacting_since.is_none()
        && !session.turns.iter().any(|turn| matches!(turn.status, TurnStatus::Running | TurnStatus::WaitingApproval))
    {
        return;
    }
    let Ok(live) = live() else { return };
    if let Some((pending, resumed_after)) = live {
        if session.agent == AgentKind::Claude && resumed_after.is_some_and(|seq| process_started_seq.unwrap_or(0) <= seq) {
            // Claude can send Running and startup hooks before publishing Started.
            close_open_turns(&mut session.turns, None);
        }
        session.pending_approvals.retain(|request| pending.contains(&request.call_id));
        if session.pending_approvals.is_empty() {
            if let Some(turn) = session.turns.last_mut().filter(|turn| turn.status == TurnStatus::WaitingApproval) {
                turn.status = TurnStatus::Running;
            }
        }
    } else {
        session.pending_approvals.clear();
        session.compacting_since = None;
        close_open_turns(&mut session.turns, None);
    }
}

#[cfg(any(windows, test))]
fn needs_legacy_codex_location(session: &Session, thread_id: &str) -> bool {
    session.location.is_none() && session.agent == AgentKind::Codex && session.id.0 != thread_id
        && session.cwd.as_ref().is_some_and(|cwd| cwd.to_string_lossy().starts_with('/'))
}

#[cfg(any(windows, test))]
fn restore_legacy_codex_location(session: &mut Session, roots: impl IntoIterator<Item = (Location, PathBuf)>) {
    // 旧ログの Linux パスだけではディストロを区別できない。Codex の会話 ID で照合する。
    let suffix = format!("-{}.jsonl", session.id.0);
    let mut matched = None;
    for (location, root) in roots {
        let mut visited = std::collections::HashMap::new();
        if walkdir::WalkDir::new(root).max_depth(4).follow_links(true)
            .into_iter()
            .filter_entry(|entry| !entry.file_type().is_dir()
                || crate::scan::visit_session_dir(entry.path(), entry.depth(), &mut visited))
            .filter_map(Result::ok)
            .any(|entry| entry.file_type().is_file() && entry.file_name().to_string_lossy().ends_with(&suffix))
        {
            if matched.as_ref().is_some_and(|previous| previous != &location) {
                return;
            }
            matched = Some(location);
        }
    }
    session.location = matched;
}

fn close_open_turns(turns: &mut [Turn], at: Option<Timestamp>) {
    for turn in turns {
        if matches!(turn.status, TurnStatus::Running | TurnStatus::WaitingApproval) {
            turn.status = TurnStatus::Interrupted;
            turn.completed_at = at;
        }
    }
}

pub fn persist_supervised(base: PathBuf, supervisor: &crate::agent::Supervisor) {
    supervisor.subscribe_to_history(base);
}

/// ログから復元した実行中の表示を失効させ、次の更新までの時間を返す。
pub fn refresh_running(session: &mut Session, now: u64) -> Option<Duration> {
    let turn = session.turns.last_mut().filter(|turn| turn.status == TurnStatus::Running)?;
    if let Some(at) = session.updated_at {
        let remaining = (crate::scan::RUNNING_MS as u64).saturating_sub(now.saturating_sub(at));
        if remaining > 0 {
            return Some(Duration::from_millis(remaining));
        }
    }
    turn.status = TurnStatus::Interrupted;
    None
}

/// 一覧の id（プロバイダー側の会話番号が分かればそれ）から、hisyocode 側のスレッド id を引く。
/// 履歴は hisyocode 側の id（h-…）の名前で保存されるため、会話番号のままでは見つからない。
/// その id の履歴がそのままあればそれ、無ければメタか先頭の Started に会話番号が一致するもの。
pub fn thread_id_for(base: &Path, session_id: &str) -> Option<String> {
    if session_id.is_empty() {
        return None;
    }
    if log_path(base, session_id).map(|path| path.is_file()).unwrap_or(false) {
        return Some(session_id.to_string());
    }
    list_thread_ids(base).into_iter()
        .find(|id| native_session_id(base, id).as_deref() == Some(session_id))
}

pub fn native_session_id(base: &Path, thread_id: &str) -> Option<String> {
    load_meta(base, thread_id).and_then(|meta| meta.native_session_id)
        .filter(|id| !id.is_empty())
        .or_else(|| started_native(base, thread_id))
}

fn started_native(base: &Path, thread_id: &str) -> Option<String> {
    use std::io::BufRead;
    let file = fs::File::open(log_path(base, thread_id).ok()?).ok()?;
    for line in std::io::BufReader::new(file).lines().take(16) {
        let Ok(event) = serde_json::from_str::<ThreadEvent>(&line.ok()?) else {
            continue;
        };
        if let AgentEvent::Started { native_session_id, .. } = event.event {
            return Some(native_session_id).filter(|id| !id.is_empty());
        }
    }
    None
}

/// 一覧の id（スレッド id でも会話番号でもよい）で、履歴から会話を組み直す。
pub fn replay_any(base: &Path, session_id: &str) -> Option<Session> {
    let thread_id = thread_id_for(base, session_id)?;
    replay(base, &thread_id).ok()
}

pub fn list_sessions(base: &Path) -> Vec<Session> {
    list_supervised_sessions(base, None)
}

pub fn list_supervised_sessions(base: &Path, supervisor: Option<&crate::agent::Supervisor>) -> Vec<Session> {
    owned_sessions(base, supervisor).into_iter().map(|(_, session)| session).collect()
}

fn owned_sessions(base: &Path, supervisor: Option<&crate::agent::Supervisor>) -> Vec<(String, Session)> {
    let ids = list_thread_ids(base);
    let parent_ids: BTreeMap<String, String> = ids.iter().filter_map(|id| {
        let meta = load_meta(base, id)?;
        Some((id.clone(), meta.native_session_id.unwrap_or(id.clone())))
    }).collect();
    let mut sessions: Vec<_> = ids
        .into_iter()
        .filter_map(|id| replay_with_supervisor(base, &id, supervisor).ok().map(|session| (id, session)))
        .collect();
    for (_, session) in &mut sessions {
        if let Some(parent) = session.parent.as_mut() {
            if let Some(native) = parent_ids.get(&parent.0) { parent.0 = native.clone(); }
        }
    }
    sessions
}

pub fn session_from_events(thread_id: &str, meta: Option<&ThreadMeta>, events: &[ThreadEvent]) -> Session {
    replay_events(thread_id, meta, events, None)
}

pub(crate) struct UsageStamp {
    pub at_ms: Timestamp,
    pub model: Option<String>,
    pub event_index: usize,
}

struct CachedTurnUsage {
    event_index: usize,
    records: Vec<crate::usage_history::UsageRecord>,
}

/// In-memory replay for callers that receive a continuous stream in batches.
pub struct EventReplay {
    state: ReplayState,
    usage_stamps: Vec<Option<UsageStamp>>,
    usage_records: Vec<Option<CachedTurnUsage>>,
    limits: Option<crate::agent::UsageState>,
    visible_turns: VisibleTurnIds,
}

impl EventReplay {
    pub fn new(thread_id: &str, meta: &ThreadMeta) -> Self {
        Self {
            state: ReplayState::new(thread_id, Some(meta)),
            usage_stamps: Vec::new(),
            usage_records: Vec::new(),
            limits: None,
            visible_turns: VisibleTurnIds::default(),
        }
    }

    pub fn append(&mut self, events: &[ThreadEvent]) {
        for event in events {
            self.state.apply(event, Some(&mut self.usage_stamps), None);
            self.visible_turns.apply(&event.event, self.state.session.agent == AgentKind::Claude);
            crate::usage_history::observe_limits(&mut self.limits, event);
        }
    }

    pub fn snapshot(&self, title: Option<&str>) -> Session {
        let mut session = self.state.header();
        session.turns.clone_from(&self.state.session.turns);
        if !self.state.title_from_event {
            if let Some(title) = title {
                session.title = Some(title.to_owned());
            }
        }
        session
    }

    pub fn usage(&mut self) -> crate::usage_history::ThreadUsage {
        let mut usage = crate::usage_history::ThreadUsage {
            records: Vec::new(),
            limits: self.limits.clone(),
        };
        self.usage_records.resize_with(self.usage_stamps.len(), || None);
        // A turn's records change only when replay replaces its usage stamp.
        for (pos, (stamp, cached)) in self.usage_stamps.iter().zip(&mut self.usage_records).enumerate() {
            let Some(stamp) = stamp else {
                *cached = None;
                continue;
            };
            if cached.as_ref().is_none_or(|cached| cached.event_index != stamp.event_index) {
                *cached = Some(CachedTurnUsage {
                    event_index: stamp.event_index,
                    records: stamp.records(&self.state.session.turns[pos]).collect(),
                });
            }
            usage.records.extend(cached.as_ref().unwrap().records.iter().cloned());
        }
        usage
    }

    pub fn latest_turn_id(&self) -> Option<&str> {
        self.visible_turns.ids.last().map(String::as_str)
    }
}

pub(crate) fn replay_events(
    thread_id: &str,
    meta: Option<&ThreadMeta>,
    events: &[ThreadEvent],
    mut usage_stamps: Option<&mut Vec<Option<UsageStamp>>>,
) -> Session {
    let mut replay = ReplayState::new(thread_id, meta);
    for event in events {
        replay.apply(event, usage_stamps.as_deref_mut(), None);
    }
    replay.into_session()
}

#[derive(Clone, Copy)]
struct PendingHook {
    turn: usize,
    slot: usize,
    started_at: Option<Timestamp>,
}

mod body;
mod history;
use body::{Change, Index as BodyIndex, Record};
pub(crate) use history::file_identity;
pub use history::{unread_events, ArchivedHooks, History, TurnStub, RECENT_TURNS};

#[derive(Clone)]
struct ReplayState {
    session: Session,
    native: Option<String>,
    native_from_event: bool,
    native_seed_used: bool,
    title_from_event: bool,
    prompt_title: Option<String>,
    model_from_event: bool,
    pending: BTreeMap<String, ApprovalRequest>,
    approval_items: BTreeMap<String, String>,
    turn_index: BTreeMap<String, usize>,
    items: BTreeMap<String, (usize, usize)>,
    hook_runs: BTreeMap<String, std::collections::VecDeque<PendingHook>>,
    hook_preamble: Option<(String, usize)>,
    cache_compacting: bool,
    stream_prefixes: BTreeMap<(usize, usize), Vec<usize>>,
    last_started: Option<String>,
    process_started_seq: Option<u64>,
    revert_index: BTreeMap<String, usize>,
    legacy_claude_turn: Option<usize>,
    subagent_items: BTreeMap<String, (usize, usize)>,
    pending_details: Vec<(TurnItem, Option<Record>, Timestamp)>,
    pending_attachments: Vec<(TurnItem, Option<Record>, Timestamp)>,
    fatal_status: Option<(usize, TurnStatus)>,
    index: usize,
}

impl ReplayState {
    fn new(thread_id: &str, meta: Option<&ThreadMeta>) -> Self {
        Self {
            session: Session {
                id: SessionId(thread_id.to_owned()),
                agent: meta.map(|m| agent_kind(&m.agent)).unwrap_or(AgentKind::Other("unknown".into())),
                title: meta.and_then(|m| m.title.clone()),
                title_from_provider: false,
                cwd: meta.and_then(|m| m.cwd.as_ref().map(PathBuf::from)),
                location: meta.and_then(|m| m.location.clone()).or_else(|| {
                    let (distro, _) = location::unc_linux(meta?.cwd.as_deref()?)?;
                    Some(Location::Wsl { distro })
                }),
                git: None,
                parent: meta.and_then(|m| m.parent.clone()).map(SessionId),
                model: ModelSelection {
                    model: meta.and_then(|m| m.model.clone()),
                    effort: None,
                    service_tier: None,
                    provider: None,
                },
                turns: Vec::new(),
                pending_approvals: Vec::new(),
                usage: TokenUsage::default(),
                context: None,
                goal: None,
                context_updated_at: None,
                compacting_since: None,
                started_at: None,
                updated_at: None,
            },
            native: meta.and_then(|m| m.native_session_id.clone()),
            native_from_event: false,
            native_seed_used: false,
            title_from_event: false,
            prompt_title: None,
            model_from_event: false,
            pending: BTreeMap::new(),
            approval_items: BTreeMap::new(),
            turn_index: BTreeMap::new(),
            items: BTreeMap::new(),
            hook_runs: BTreeMap::new(),
            hook_preamble: None,
            cache_compacting: false,
            stream_prefixes: BTreeMap::new(),
            last_started: None,
            process_started_seq: None,
            revert_index: BTreeMap::new(),
            legacy_claude_turn: None,
            subagent_items: BTreeMap::new(),
            pending_details: Vec::new(),
            pending_attachments: Vec::new(),
            fatal_status: None,
            index: 0,
        }
    }

    fn into_session(mut self) -> Session {
        self.session.title_from_provider = self.provider_named();
        if let Some(native) = self.native {
            self.session.id.0 = native;
        }
        self.session.pending_approvals = self.pending.into_values().collect();
        self.session
    }

    fn rebase_meta(&mut self, seed: Self) {
        self.session.agent = seed.session.agent;
        self.session.cwd = seed.session.cwd;
        self.session.location = seed.session.location;
        self.session.parent = seed.session.parent;
        if !self.native_from_event {
            self.native = seed.native;
        }
        if !self.title_from_event {
            self.session.title = seed.session.title.or_else(|| self.prompt_title.clone());
        }
        if !self.model_from_event {
            self.session.model.model = seed.session.model.model;
        }
    }

    fn provider_named(&self) -> bool {
        self.title_from_event && (self.session.title_from_provider || self.session.title != self.prompt_title)
    }

    fn header(&self) -> Session {
        let session = &self.session;
        Session {
            id: self.native.as_ref().map_or_else(|| session.id.clone(), |id| SessionId(id.clone())),
            agent: session.agent.clone(),
            title: session.title.clone(),
            title_from_provider: self.provider_named(),
            cwd: session.cwd.clone(),
            location: session.location.clone(),
            git: session.git.clone(),
            parent: session.parent.clone(),
            model: session.model.clone(),
            turns: Vec::new(),
            pending_approvals: self.pending.values().cloned().collect(),
            usage: session.usage.clone(),
            context: session.context.clone(),
            goal: session.goal.clone(),
            context_updated_at: session.context_updated_at,
            compacting_since: session.compacting_since,
            started_at: session.started_at,
            updated_at: session.updated_at,
        }
    }

    fn hook_target(&self, turn_id: &str, event: &str) -> Option<usize> {
        let claude = self.session.agent == AgentKind::Claude;
        self.turn_index.get(turn_id).copied().or_else(|| {
            self.hook_preamble.as_ref().filter(|(id, _)| !claude || id == turn_id).map(|(_, pos)| *pos)
        })
            .or_else(|| {
                if claude && !turn_id.is_empty() {
                    return None;
                }
                let pos = self.session.turns.len().checked_sub(1)?;
                match event {
                    "SessionStart" | "Setup" => None,
                    "UserPromptSubmit" if !turn_id.is_empty() || !self.session.turns[pos].status.is_active() => None,
                    _ => Some(pos),
                }
            })
    }

    fn content_target(&self, event: &AgentEvent) -> [Option<usize>; 2] {
        let last = || self.session.turns.len().checked_sub(1);
        let pos = match event {
            AgentEvent::Item { turn_id, item_id, phase, kind: ItemKind::Hook { event, .. }, .. } => {
                let running = (*phase != ItemPhase::Started)
                    .then(|| self.hook_runs.get(item_id)?.front().map(|run| run.turn))
                    .flatten();
                running.or_else(|| self.hook_target(turn_id, event))
            }
            AgentEvent::Item { turn_id, kind: ItemKind::HookContext { event }, .. } =>
                self.hook_target(turn_id, event),
            AgentEvent::AutoCompactionStarted { .. } | AgentEvent::AutoCompacted { .. } | AgentEvent::QuestionsAnswered { .. } | AgentEvent::CacheCompactionStarted => last(),
            AgentEvent::Item { turn_id, .. } | AgentEvent::Delta { turn_id, .. }
            | AgentEvent::ApprovalReview { turn_id, .. } | AgentEvent::OutputImages { turn_id, .. }
            | AgentEvent::OutputPreviews { turn_id, .. } => {
                let id = output_turn_id(turn_id, self.native.as_deref(), self.last_started.as_deref());
                self.turn_index.get(id).copied().or_else(|| {
                    unmapped_output_turn(&self.session.turns, self.hook_preamble.as_ref(), id,
                        self.session.agent == AgentKind::Claude)
                })
            }
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Failed { .. } } => {
                self.legacy_claude_turn.or_else(|| self.turn_index.get(turn_id).copied())
            }
            AgentEvent::Subagent { id, started, .. } => {
                self.subagent_items.get(id).map(|&(pos, _)| pos).filter(|&pos| pos < self.session.turns.len())
                    .or_else(|| if *started { last() } else { None })
            }
            AgentEvent::Approval { .. } | AgentEvent::GuardianWarning { .. }
            | AgentEvent::Error { .. } | AgentEvent::Attachment { .. } => last(),
            AgentEvent::ApprovalResolved { approval_id, decision } => {
                let command = if matches!(decision, Some(ApprovalDecision::Decline)) {
                    self.approval_items.get(approval_id).and_then(|id| self.items.get(id)).map(|&(pos, _)| pos)
                } else {
                    None
                };
                return [last(), command];
            }
            _ => None,
        };
        [pos, None]
    }

    fn apply(&mut self, ev: &ThreadEvent, mut usage_stamps: Option<&mut Vec<Option<UsageStamp>>>,
        journal: Option<(Record, &mut BodyIndex)>,
    ) {
        let (source, mut body_index) = journal.map_or((None, None), |(source, body)| (Some(source), Some(body)));
        macro_rules! record {
            ($pos:expr, $change:expr) => {
                if let (Some(source), Some(journal)) = (source, body_index.as_deref_mut()) {
                    journal.record($pos, source, $change);
                }
            };
        }
        let index = self.index;
        self.index += 1;
        let hook_target = match &ev.event {
            AgentEvent::Item { turn_id, kind: ItemKind::Hook { event, .. } | ItemKind::HookContext { event }, .. } =>
                self.hook_target(turn_id, event),
            _ => None,
        };
        let Self {
            session, native, pending, approval_items, turn_index, items, stream_prefixes,
            last_started, process_started_seq, revert_index, legacy_claude_turn, subagent_items, pending_details,
            pending_attachments, fatal_status, native_from_event, native_seed_used,
            title_from_event, prompt_title, model_from_event, hook_runs, hook_preamble, cache_compacting, ..
        } = self;
        let Session {
            agent, cwd: session_cwd, title, title_from_provider, model: ModelSelection { model, .. }, started_at, updated_at, context,
            context_updated_at, compacting_since, turns, usage: total_usage, goal, ..
        } = session;
        let is_claude = *agent == AgentKind::Claude;
        started_at.get_or_insert(ev.at_ms);

        let prev_turns = turns.len();
        *updated_at = Some(ev.at_ms);
        if let Some((pos, status)) = fatal_status.take() {
            if matches!(ev.event, AgentEvent::Exited { .. }) {
                turns[pos].status = status;
            }
        }
        match &ev.event {
            AgentEvent::GoalUpdated { goal: updated } => *goal = Some(updated.clone()),
            AgentEvent::GoalCleared => *goal = None,
            AgentEvent::Started {
                native_session_id,
                model: ev_model,
            } => {
                // 再開したプロセスに、以前の承認やターン内 ID を引き継がない。
                *process_started_seq = Some(ev.seq);
                *compacting_since = None;
                pending.clear();
                approval_items.clear();
                close_open_turns(turns, None);
                turn_index.clear();
                items.retain(|id, _| is_claude && claude_provider_item(id));
                stream_prefixes.clear();
                *last_started = None;
                *legacy_claude_turn = None;
                if !native_session_id.is_empty() {
                    if *native_from_event && native.as_deref() != Some(native_session_id.as_str()) {
                        *goal = None;
                    }
                    *native = Some(native_session_id.clone());
                    *native_from_event = true;
                }
                if !ev_model.is_empty() {
                    *model = Some(ev_model.clone());
                    *model_from_event = true;
                }
            }
            AgentEvent::Title { title: next } => {
                let suitable = if *agent == AgentKind::OpenCode {
                    crate::provider_titles::opencode_title(next)
                } else {
                    crate::provider_titles::usable(next)
                };
                if let Some(next) = suitable {
                    *title = Some(next.to_owned());
                    *title_from_event = true;
                    *title_from_provider = prompt_title.is_some();
                }
            }
            AgentEvent::TurnStarted { turn_id } => {
                if is_claude && turn_index.contains_key(turn_id) {
                    return;
                }
                *last_started = Some(turn_id.clone());
                // A provider can report startup hooks before it announces the turn.
                let pos = hook_preamble.take()
                    .filter(|(id, pos)| !is_claude || (id.is_empty() || id == turn_id) && *pos + 1 == turns.len())
                    .map_or(turns.len(), |(_, pos)| pos);
                if is_claude {
                    close_open_turns(&mut turns[..pos], None);
                    *legacy_claude_turn = None;
                    if let Some(native) = native.as_deref() {
                        turn_index.remove(native);
                    }
                }
                turn_index.insert(turn_id.clone(), pos);
                revert_index.insert(turn_id.clone(), pos);
                if pos < turns.len() {
                    turns[pos].status = TurnStatus::Running;
                } else {
                    turns.push(new_turn(pos, ev, TurnStatus::Running));
                }
            }
            AgentEvent::TurnCompleted { turn_id, outcome } => {
                *cache_compacting = false;
                *compacting_since = None;
                let pos = if let Some(pos) = legacy_claude_turn.take() {
                    // Old Claude logs use the session ID for output and the result UUID for completion.
                    *native_seed_used |= !*native_from_event;
                    if let Some(native) = native.as_deref() {
                        turn_index.remove(native);
                    }
                    items.retain(|id, _| claude_provider_item(id));
                    pos
                } else { *turn_index.entry(turn_id.clone()).or_insert_with(|| {
                    turns.push(new_turn(turns.len(), ev, TurnStatus::Running));
                    turns.len() - 1
                }) };
                revert_index.insert(turn_id.clone(), pos);
                if is_claude {
                    *last_started = None;
                }
                let turn = &mut turns[pos];
                turn.completed_at = Some(ev.at_ms);
                turn.status = match outcome {
                    TurnOutcome::Completed => TurnStatus::Completed,
                    TurnOutcome::Interrupted => TurnStatus::Interrupted,
                    TurnOutcome::Failed { message } => {
                        let class = crate::scan::classify_error(message);
                        if !turn.items.iter().any(|item| matches!(item, TurnItem::Error { message: previous, .. } if previous == message)) {
                            push_event_item(turn, ev, pushed_item(ev).unwrap());
                            record!(pos, Change::Push);
                        }
                        TurnStatus::Failed(class)
                    }
                };
            }
            AgentEvent::TurnReverted { before_turn_id, native_session_id } => {
                if let Some(id) = native_session_id {
                    *native = Some(id.clone());
                    *native_from_event = true;
                }
                if let Some(&pos) = revert_index.get(before_turn_id.as_str()) {
                    for turn in &turns[pos..] {
                        replace_usage(total_usage, turn.usage.as_ref(), None);
                    }
                    turns.truncate(pos);
                    *hook_preamble = hook_preamble.take().filter(|(_, index)| *index < pos);
                    if let Some(stamps) = &mut usage_stamps {
                        stamps.truncate(pos);
                    }
                    revert_index.retain(|_, index| *index < pos);
                    turn_index.retain(|_, index| *index < pos);
                    items.retain(|_, (index, _)| *index < pos);
                    hook_runs.retain(|_, runs| {
                        runs.retain(|run| run.turn < pos);
                        !runs.is_empty()
                    });
                    stream_prefixes.retain(|(index, _), _| *index < pos);
                    pending.clear();
                    pending_attachments.clear();
                    approval_items.clear();
                    *legacy_claude_turn = None;
                    *last_started = None;
                    *context = None;
                    *context_updated_at = None;
                }
            }
            AgentEvent::Item {
                turn_id, item_id, phase, kind: ItemKind::Hook { .. }, ..
            } => {
                let previous = hook_runs.get_mut(item_id).and_then(|runs| match phase {
                    ItemPhase::Started => None,
                    ItemPhase::Updated => runs.front().copied(),
                    ItemPhase::Completed => runs.pop_front(),
                });
                if let Some(PendingHook { turn, slot, started_at }) = previous {
                    update_hook(&mut turns[turn].items[slot], ev, started_at);
                    turns[turn].record_item_time(slot, ev.at_ms);
                    record!(turn, Change::Hook { slot, started_at });
                } else {
                    let pos = hook_target.unwrap_or_else(|| {
                        let pos = turns.len();
                        turns.push(new_turn(pos, ev, TurnStatus::Completed));
                        *hook_preamble = Some((turn_id.clone(), pos));
                        pos
                    });
                    // The normal pending-attachment splice runs after this item.
                    let slot = turns[pos].items.len() + if turns.len() > prev_turns {
                        pending_attachments.len()
                    } else { 0 };
                    push_event_item(&mut turns[pos], ev, pushed_item(ev).unwrap());
                    record!(pos, Change::Push);
                    if *phase != ItemPhase::Completed {
                        hook_runs.entry(item_id.clone()).or_default().push_back(PendingHook {
                            turn: pos,
                            slot,
                            started_at: (*phase == ItemPhase::Started).then_some(ev.at_ms),
                        });
                    }
                }
                if hook_runs.get(item_id).is_some_and(|runs| runs.is_empty()) {
                    hook_runs.remove(item_id);
                }
            }
            AgentEvent::Item { turn_id, kind: ItemKind::HookContext { .. }, .. } => {
                let pos = hook_target.unwrap_or_else(|| {
                    let pos = turns.len();
                    turns.push(new_turn(pos, ev, TurnStatus::Completed));
                    *hook_preamble = Some((turn_id.clone(), pos));
                    pos
                });
                let item = pushed_item(ev).unwrap();
                if !turns[pos].items.contains(&item) {
                    push_event_item(&mut turns[pos], ev, item);
                    record!(pos, Change::Push);
                }
            }
            AgentEvent::Item { kind: ItemKind::Other { name }, .. } if name == "hookPrompt" => {}
            AgentEvent::Item {
                turn_id,
                item_id,
                phase,
                kind,
                text,
                exit_code,
                outcome,
            } => {
                if *cache_compacting && (matches!(kind, ItemKind::UserMessage) && text == "/compact"
                    || matches!(kind, ItemKind::Other { name } if name == "contextCompaction"))
                {
                    return;
                }
                *native_seed_used |= !*native_from_event && last_started.is_some();
                let turn_id = output_turn_id(turn_id, native.as_deref(), last_started.as_deref());
                let key = if matches!(kind, ItemKind::Reasoning) {
                    reasoning_item_key(item_id)
                } else {
                    Cow::Borrowed(item_id.as_str())
                };
                if is_claude && replayed_claude_item(items, turns, turn_index, &key, turn_id) {
                    return;
                }
                let pos = ensure_output_turn(turns, turn_index, hook_preamble, turn_id, ev, is_claude);
                if is_claude && last_started.is_none() {
                    *legacy_claude_turn = Some(pos);
                }
                if prompt_title.is_none() && matches!(kind, ItemKind::UserMessage)
                    && crate::scan::injected_user_turn(text).is_none()
                {
                    *prompt_title = crate::titles::from_prompt(text);
                    if title.is_none() {
                        title.clone_from(prompt_title);
                    }
                }
                if is_claude {
                    let pending = match kind {
                        ItemKind::AgentMessage => Some("legacy-claude-text"),
                        ItemKind::Reasoning => Some("legacy-claude-thought"),
                        _ => None,
                    };
                    if let Some(slot) = pending.and_then(|id| items.remove(id)).filter(|(turn, _)| *turn == pos) {
                        items.insert(key.to_string(), slot);
                    }
                }
                for (part, text) in item_parts(kind, text).enumerate() {
                    let indexed;
                    let key = if part == 0 {
                        key.as_ref()
                    } else {
                        indexed = format!("{item_id}/file/{part}");
                        &indexed
                    };
                    let turn = &mut turns[pos];
                    if items.get(key).is_some_and(|(item_turn, slot)| {
                        *item_turn == pos
                            && turn.items.get(*slot).is_some_and(|entry| conflicts_with_text_kind(kind, entry))
                    }) {
                        items.remove(key);
                    }
                    let previous = items.get(key).filter(|(turn, _)| *turn == pos);
                    let prefix = previous
                        .filter(|_| matches!(kind, ItemKind::Reasoning | ItemKind::AgentMessage | ItemKind::UserMessage))
                        .and_then(|slot| stream_prefixes.get(slot))
                        .map(Vec::as_slice);
                    let text = strip_stream_prefix(turn, text, prefix);
                    let slot = item_slot(turn, items, key, pos);
                    apply_item_content(turn, slot, kind, text, (*phase, *exit_code, *outcome), (index, ev.at_ms));
                    record_work_item_id(turn, slot, ev.seq, part);
                    if matches!(kind, ItemKind::UserMessage) {
                        if let Some(id) = key.strip_prefix(crate::agent::SEND_ITEM_PREFIX) {
                            turn.user_message_sends.insert(slot, id.to_owned());
                        }
                    }
                    if source.is_some() {
                        record!(pos, Change::Item { slot, part, prefix: prefix.map(Box::from) });
                    }
                    if part == 0
                        && is_claude
                        && *phase == ItemPhase::Completed
                        && matches!(kind, ItemKind::Other { name } if name == "tool_result")
                        && outcome.is_none()
                        && exit_code.is_none_or(|code| code == 0)
                    {
                        let completed = turn.items.get(slot).and_then(|item| match item {
                            TurnItem::Command { command, context, end, .. }
                                if matches!(end, CommandEnd::Finished | CommandEnd::Succeeded) =>
                            {
                                Some((command.clone(), context.cwd.clone()))
                            }
                            _ => None,
                        });
                        let Some((command, command_cwd)) = completed else {
                            continue;
                        };
                        let images = crate::subagents::external::output_images(
                            &command,
                            command_cwd.as_deref().or(session_cwd.as_deref()),
                            &crate::sys::home_dir(),
                        );
                        let key = format!("open-images:{item_id}");
                        let duplicate = items.get(&key)
                            .filter(|(owner, _)| *owner == pos)
                            .and_then(|(_, image_slot)| turn.items.get(*image_slot))
                            .is_some_and(|item| matches!(item,
                                TurnItem::OutputImages { images: prior, tool: true } if prior == &images
                            ));
                        if !images.is_empty() && !duplicate {
                            items.insert(key, (pos, turn.items.len()));
                            push_event_item(turn, ev, TurnItem::OutputImages { images: images.clone(), tool: true });
                            record!(pos, Change::OpenImages(images.into_boxed_slice()));
                        }
                    }
                }
            }
            AgentEvent::OutputPreviews { turn_id, item_id, previews } => {
                let turn_id = output_turn_id(turn_id, native.as_deref(), last_started.as_deref());
                let pos = ensure_output_turn(turns, turn_index, hook_preamble, turn_id, ev, is_claude);
                if is_claude && last_started.is_none() {
                    *legacy_claude_turn = Some(pos);
                }
                let key = format!("preview:{item_id}");
                let turn = &mut turns[pos];
                let previews: Vec<_> = previews.iter().take(crate::conversation_preview::MAX_PREVIEWS)
                    .filter(|preview| preview.valid()).cloned().collect();
                let duplicate = items.get(&key).filter(|&&(p, _)| p == pos)
                    .and_then(|&(_, slot)| turn.items.get(slot))
                    .is_some_and(|item| matches!(item, TurnItem::OutputPreviews { previews: prior } if *prior == previews));
                if !previews.is_empty() && !duplicate {
                    items.insert(key, (pos, turn.items.len()));
                    push_event_item(turn, ev, TurnItem::OutputPreviews { previews });
                    record!(pos, Change::Push);
                }
            }
            AgentEvent::OutputImages { turn_id, item_id, images, tool } => {
                let turn_id = output_turn_id(turn_id, native.as_deref(), last_started.as_deref());
                let pos = ensure_output_turn(turns, turn_index, hook_preamble, turn_id, ev, is_claude);
                if is_claude && last_started.is_none() {
                    *legacy_claude_turn = Some(pos);
                }
                let key = format!("image:{item_id}");
                let turn = &mut turns[pos];
                // Tool updates can repeat their current content. Message chunks append in stream order.
                let duplicate = *tool && items.get(&key).and_then(|&(p, slot)| (p == pos).then_some(slot))
                    .and_then(|slot| turn.items.get(slot))
                    .is_some_and(|item| matches!(item, TurnItem::OutputImages { images: prior, .. } if prior == images));
                if !duplicate {
                    if *tool {
                        items.insert(key, (pos, turn.items.len()));
                    }
                    push_event_item(turn, ev, TurnItem::OutputImages { images: images.clone(), tool: *tool });
                    record!(pos, Change::Push);
                }
            }
            AgentEvent::Subagent { id, started, .. } => {
                let previous = subagent_items.get(id).copied();
                let updated = previous.is_some_and(|(pos, slot)| {
                    turns.get_mut(pos).is_some_and(|turn| {
                        let updated = turn.items.get_mut(slot).is_some_and(|item| update_subagent(item, ev));
                        if updated { turn.record_item_time(slot, ev.at_ms); }
                        updated
                    })
                });
                if updated {
                    let (pos, slot) = previous.unwrap();
                    record!(pos, Change::Subagent(slot));
                } else if *started {
                    let item = pushed_item(ev).unwrap();
                    if let Some(pos) = turns.len().checked_sub(1) {
                        subagent_items.insert(id.clone(), (pos, turns[pos].items.len()));
                        push_event_item(&mut turns[pos], ev, item);
                        record!(pos, Change::Push);
                    } else {
                        pending_details.push((item, source, ev.at_ms));
                    }
                }
            }
            AgentEvent::Attachment { .. } => {
                let item = pushed_item(ev).unwrap();
                if let Some(pos) = turns.len().checked_sub(1).filter(|&pos| turns[pos].status.is_active()) {
                    push_event_item(&mut turns[pos], ev, item);
                    record!(pos, Change::Push);
                } else {
                    pending_attachments.push((item, source, ev.at_ms));
                }
            }
            AgentEvent::Delta {
                turn_id,
                item_id,
                stream,
                text,
            } => {
                *native_seed_used |= !*native_from_event && last_started.is_some();
                let turn_id = output_turn_id(turn_id, native.as_deref(), last_started.as_deref());
                let item_id = if is_claude && item_id.len() == 36
                    && item_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
                {
                    match stream {
                        DeltaStream::Message => "legacy-claude-text",
                        DeltaStream::UserMessage => item_id,
                        DeltaStream::Reasoning => "legacy-claude-thought",
                        // Old Claude JSON-input chunks repeated the tool arguments as output.
                        DeltaStream::CommandOutput => return,
                    }
                } else { item_id.as_str() };
                let key = if *stream == DeltaStream::Reasoning {
                    reasoning_item_key(item_id)
                } else {
                    Cow::Borrowed(item_id)
                };
                let key = key.as_ref();
                if is_claude && replayed_claude_item(items, turns, turn_index, key, turn_id) {
                    return;
                }
                let pos = ensure_output_turn(turns, turn_index, hook_preamble, turn_id, ev, is_claude);
                if is_claude && last_started.is_none() {
                    *legacy_claude_turn = Some(pos);
                }
                let turn = &mut turns[pos];
                let previous = items.get(key).copied()
                    .filter(|&(owner, slot)| owner == pos && slot < turn.items.len());
                if let Some(slot) = previous {
                    if !delta_matches_item(&turn.items[slot.1], *stream)
                        && !(*stream == DeltaStream::CommandOutput && crate::tool_view::is_tool(&turn.items[slot.1]))
                    {
                        items.remove(key);
                    } else if matches!(stream, DeltaStream::Message | DeltaStream::Reasoning | DeltaStream::UserMessage)
                        && turn.items[slot.1 + 1..].iter().any(|entry| separates_stream(*stream, entry))
                    {
                        let mut prefix = stream_prefixes.remove(&slot).unwrap_or_default();
                        prefix.push(slot.1);
                        let next = (pos, turn.items.len());
                        stream_prefixes.insert(next, prefix);
                        items.remove(key);
                    }
                }
                let slot = item_slot(turn, items, key, pos);
                apply_delta_content(turn, slot, *stream, text, index, ev.at_ms);
                record_work_item_id(turn, slot, ev.seq, 0);
                record!(pos, Change::Delta(slot));
            }
            AgentEvent::ApprovalReview { turn_id, review } => {
                let pos = ensure_output_turn(turns, turn_index, hook_preamble, turn_id, ev, is_claude);
                let turn = &mut turns[pos];
                let slot = item_slot(turn, items, &format!("approval-review/{}", review.id), pos);
                if let Some(item) = turn.items.get(slot) {
                    if matches!(item, TurnItem::ApprovalReview(previous)
                        if previous.decision != crate::session::ApprovalReviewDecision::InProgress
                            && review.decision == crate::session::ApprovalReviewDecision::InProgress)
                    {
                        return;
                    }
                }
                apply_approval_review(turn, slot, review, ev.at_ms);
                record!(pos, Change::ApprovalReview(slot));
            }
            AgentEvent::GuardianWarning { .. } => {
                if let Some(pos) = turns.len().checked_sub(1) {
                    push_event_item(&mut turns[pos], ev, pushed_item(ev).unwrap());
                    record!(pos, Change::Push);
                }
            }
            AgentEvent::Approval { request } => {
                pending.insert(request.id.clone(), map_approval(request, ev.at_ms));
                if let Some(item_id) = request.item_id.as_ref().filter(|id| !id.is_empty()) {
                    approval_items.insert(request.id.clone(), item_id.clone());
                }
                if let Some(pos) = turns.len().checked_sub(1) {
                    push_event_item(&mut turns[pos], ev, pushed_item(ev).unwrap());
                    record!(pos, Change::Push);
                    if !matches!(turns[pos].status, TurnStatus::Completed | TurnStatus::Failed(_)) {
                        turns[pos].status = TurnStatus::WaitingApproval;
                    }
                }
            }
            AgentEvent::ApprovalResolved { approval_id, decision } => {
                pending.remove(approval_id);
                if matches!(decision, Some(ApprovalDecision::Decline)) {
                    if let Some(item_id) = approval_items.get(approval_id) {
                        if let Some((turn_pos, item_pos)) = items.get(item_id).copied() {
                            mark_command_rejected(&mut turns[turn_pos].items[item_pos]);
                            record!(turn_pos, Change::Reject(item_pos));
                        }
                    }
                }
                if let Some(pos) = turns.len().checked_sub(1) {
                    push_event_item(&mut turns[pos], ev, pushed_item(ev).unwrap());
                    record!(pos, Change::Push);
                    if pending.is_empty() && matches!(turns[pos].status, TurnStatus::WaitingApproval) {
                        turns[pos].status = TurnStatus::Running;
                    }
                }
            }
            AgentEvent::Usage { usage: next } => {
                let usage = TokenUsage {
                    input: next.input,
                    cached_input: next.cached_input,
                    cache_write: next.cache_write,
                    output: next.output,
                    reasoning: next.reasoning,
                };
                if let Some(turn) = turns.last_mut() {
                    replace_usage(total_usage, turn.usage.as_ref(), Some(&usage));
                    turn.usage = Some(usage);
                    if let Some(stamps) = &mut usage_stamps {
                        stamps.resize_with(turns.len(), || None);
                        stamps[turns.len() - 1] = Some(UsageStamp { at_ms: ev.at_ms, model: model.clone(), event_index: index });
                    }
                }
            }
            AgentEvent::ReportedUsage { records } => {
                let pos = ensure_turn(turns, turn_index, "", ev);
                turns[pos].reported_usage = records.clone();
                if let Some(stamps) = &mut usage_stamps {
                    stamps.resize_with(turns.len(), || None);
                    stamps[pos] = Some(UsageStamp { at_ms: ev.at_ms, model: model.clone(), event_index: index });
                }
            }
            AgentEvent::ContextWindow { context: next } => {
                *context_updated_at = Some(ev.at_ms);
                *context = Some(next.clone());
            }
            AgentEvent::ContextCompacted { context: compacted } => {
                if context_updated_at.is_none_or(|at| at < ev.at_ms) {
                    *context_updated_at = Some(ev.at_ms);
                    *context = compacted.clone();
                }
            }
            // 送信前の圧縮は、そのターンが終わるまでを圧縮中とする。
            AgentEvent::Compacting { active } if !*cache_compacting => {
                *compacting_since = active.then_some(ev.at_ms);
            }
            AgentEvent::AutoCompactionStarted { .. } | AgentEvent::AutoCompacted { .. } | AgentEvent::QuestionsAnswered { .. } | AgentEvent::CacheCompactionStarted => {
                let kind = if matches!(ev.event, AgentEvent::CacheCompactionStarted) {
                    *cache_compacting = true;
                    *compacting_since = Some(ev.at_ms);
                    "cache-compact"
                } else if matches!(ev.event, AgentEvent::QuestionsAnswered { .. }) {
                    "questions-answered"
                } else {
                    "auto-compact"
                };
                let pos = turns.len().checked_sub(1).unwrap_or_else(|| {
                    let id = format!("{kind}-{}", ev.seq);
                    let pos = ensure_turn(turns, turn_index, &id, ev);
                    turns[pos].status = TurnStatus::Completed;
                    pos
                });
                push_event_item(&mut turns[pos], ev, pushed_item(ev).unwrap());
                record!(pos, Change::Push);
            }
            AgentEvent::Error { message, fatal } => {
                let pos = turns.len().checked_sub(1);
                if let Some(turn) = turns.last_mut() {
                    let class = crate::scan::classify_error(message);
                    if !*cache_compacting || !turn.items.iter().any(|item|
                        matches!(item, TurnItem::Error { message: previous, .. } if previous == message)
                    ) {
                        push_event_item(turn, ev, pushed_item(ev).unwrap());
                        record!(pos.unwrap(), Change::Push);
                    }
                    if *fatal {
                        *fatal_status = pos.map(|pos| (pos, std::mem::replace(&mut turn.status, TurnStatus::Failed(class))));
                    }
                }
            }
            AgentEvent::Exited { .. } => {
                *cache_compacting = false;
                *compacting_since = None;
                *hook_preamble = None;
                for PendingHook { turn, slot, .. } in std::mem::take(hook_runs).into_values().flatten() {
                    update_hook(&mut turns[turn].items[slot], ev, None);
                    turns[turn].record_item_time(slot, ev.at_ms);
                    record!(turn, Change::Hook { slot, started_at: None });
                }
                pending.clear();
                close_open_turns(turns, Some(ev.at_ms));
            }
            AgentEvent::Status { status: crate::agent::RunStatus::Idle } => {
                *cache_compacting = false;
                *compacting_since = None;
            }
            _ => {}
        }
        if !pending_details.is_empty() {
            if let Some(turn) = turns.first_mut() {
                for (item, origin, at) in pending_details.drain(..) {
                    if let TurnItem::ProviderSubagent(report) = &item {
                        subagent_items.insert(report.id.clone(), (0, turn.items.len()));
                    }
                    let slot = turn.items.len();
                    turn.items.push(item);
                    turn.record_item_time(slot, at);
                    if let Some((source, journal)) = origin.zip(body_index.as_deref_mut()) {
                        journal.record(0, source, Change::Push);
                    }
                }
            }
        }
        if !pending_attachments.is_empty() && turns.len() > prev_turns {
            let pos = turns.len() - 1;
            turns[pos].event_ids.shift_work_items(pending_attachments.len());
            let count = pending_attachments.len();
            turns[pos].shift_item_times(0, count);
            let attachments: Vec<_> = pending_attachments.drain(..).enumerate().collect();
            for (slot, (_, _, at)) in &attachments { turns[pos].record_item_time(*slot, *at); }
            turns[pos].items.splice(0..0, attachments.into_iter().map(|(slot, (item, origin, _))| {
                if let Some((source, journal)) = origin.zip(body_index.as_deref_mut()) {
                    journal.record(pos, source, Change::PrependAttachment(slot));
                }
                item
            }));
        }
    }
}

fn replace_usage(total: &mut TokenUsage, before: Option<&TokenUsage>, after: Option<&TokenUsage>) {
    if let Some(before) = before {
        total.input -= before.input;
        total.cached_input -= before.cached_input;
        total.cache_write -= before.cache_write;
        total.output -= before.output;
        total.reasoning -= before.reasoning;
    }
    if let Some(after) = after {
        total.add(after);
    }
}

fn ensure_output_turn(
    turns: &mut Vec<Turn>, turn_index: &mut BTreeMap<String, usize>,
    hook_preamble: &mut Option<(String, usize)>, id: &str, event: &ThreadEvent, claude: bool,
) -> usize {
    if let Some(&pos) = turn_index.get(id) {
        return pos;
    }
    if let Some(pos) = unmapped_output_turn(turns, hook_preamble.as_ref(), id, claude) {
        if !id.is_empty() {
            // Notification turns have no TurnStarted, so their first output claims the preamble.
            *hook_preamble = None;
            turn_index.insert(id.to_owned(), pos);
            turns[pos].status = TurnStatus::Running;
        }
        return pos;
    }
    ensure_turn(turns, turn_index, id, event)
}

fn unmapped_output_turn(
    turns: &[Turn], hook_preamble: Option<&(String, usize)>, id: &str, claude: bool,
) -> Option<usize> {
    let last = turns.len().checked_sub(1)?;
    (id.is_empty() || claude && hook_preamble.is_some_and(|(hook_id, pos)| hook_id.is_empty() && *pos == last))
        .then_some(last)
}

fn ensure_turn(
    turns: &mut Vec<Turn>,
    turn_index: &mut BTreeMap<String, usize>,
    turn_id: &str,
    event: &ThreadEvent,
) -> usize {
    if let Some(pos) = turn_index.get(turn_id).copied() {
        return pos;
    }
    if turn_id.is_empty() {
        if let Some(pos) = turns.len().checked_sub(1) {
            return pos;
        }
    }
    let pos = turns.len();
    if !turn_id.is_empty() {
        turn_index.insert(turn_id.to_string(), pos);
    }
    turns.push(new_turn(pos, event, TurnStatus::Running));
    pos
}

fn new_turn(index: usize, event: &ThreadEvent, status: TurnStatus) -> Turn {
    Turn {
        index: index as u32,
        status,
        started_at: Some(event.at_ms),
        completed_at: None,
        items: Vec::new(),
        usage: None,
        user_message_sends: Default::default(),
        tool_updates: Default::default(),
        event_ids: TurnEventIds { turn: Some(event.seq), ..Default::default() },
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    }
}

fn item_parts<'a>(kind: &ItemKind, text: &'a str) -> impl Iterator<Item = &'a str> {
    let (first, remaining) = if matches!(kind, ItemKind::FileChange) {
        text.split_once('\n').unwrap_or((text, ""))
    } else {
        (text, "")
    };
    std::iter::once(first).chain(remaining.lines())
}

fn conflicts_with_text_kind(kind: &ItemKind, entry: &TurnItem) -> bool {
    matches!(
        (kind, entry),
        (ItemKind::AgentMessage, TurnItem::Reasoning { .. } | TurnItem::UserMessage { .. })
            | (ItemKind::Reasoning, TurnItem::AssistantMessage { .. } | TurnItem::UserMessage { .. })
            | (ItemKind::UserMessage, TurnItem::AssistantMessage { .. } | TurnItem::Reasoning { .. })
    )
}

fn separates_stream(stream: DeltaStream, entry: &TurnItem) -> bool {
    crate::tool_view::is_tool(entry)
        || match entry {
            TurnItem::UserMessage { .. } => stream != DeltaStream::UserMessage,
            TurnItem::AssistantMessage { .. } => stream != DeltaStream::Message,
            TurnItem::Reasoning { .. } => stream != DeltaStream::Reasoning,
            TurnItem::Notice { .. }
            | TurnItem::Error { .. }
            | TurnItem::Attachment { .. }
            | TurnItem::OutputImages { .. } => true,
            TurnItem::Hook(run) if run.continuation().is_some() => true,
            _ => false,
        }
}

fn strip_stream_prefix<'a>(turn: &Turn, mut text: &'a str, prefix: Option<&[usize]>) -> &'a str {
    // A final snapshot can repeat text already displayed before a tool or intervening message.
    for &part in prefix.unwrap_or_default() {
        match &turn.items[part] {
            TurnItem::Reasoning { text: previous }
            | TurnItem::AssistantMessage { text: previous }
            | TurnItem::UserMessage { text: previous } => {
                text = text.strip_prefix(previous.as_str()).unwrap_or("");
            }
            _ => {}
        }
    }
    text
}

fn item_slot(turn: &Turn, items: &mut BTreeMap<String, (usize, usize)>, id: &str, pos: usize) -> usize {
    if let Some(&(_, slot)) = items.get(id).filter(|&&(turn_pos, slot)| turn_pos == pos && slot < turn.items.len()) {
        return slot;
    }
    let slot = turn.items.len();
    if !id.is_empty() {
        items.insert(id.to_owned(), (pos, slot));
    }
    slot
}

const REASONING_ITEM_PREFIX: &str = "reasoning:";

fn reasoning_item_key(id: &str) -> Cow<'_, str> {
    if id.is_empty() || id == "legacy-claude-thought" {
        Cow::Borrowed(id)
    } else {
        Cow::Owned(format!("{REASONING_ITEM_PREFIX}{id}"))
    }
}

fn claude_provider_item(id: &str) -> bool {
    let id = id.strip_prefix(REASONING_ITEM_PREFIX).unwrap_or(id);
    id.starts_with("msg_") || id.starts_with("toolu_") || id.starts_with(crate::agent::SEND_ITEM_PREFIX)
}

fn replayed_claude_item(
    items: &BTreeMap<String, (usize, usize)>, turns: &[Turn],
    turn_index: &BTreeMap<String, usize>, item_id: &str, turn_id: &str,
) -> bool {
    claude_provider_item(item_id) && items.get(item_id).is_some_and(|&(owner, _)| {
        turn_index.get(turn_id) != Some(&owner) || !turns[owner].status.is_active()
    })
}

fn apply_item_content(turn: &mut Turn, slot: usize, kind: &ItemKind, text: &str,
    update: (ItemPhase, Option<i32>, Option<ItemOutcome>), (index, at): (usize, Timestamp),
) {
    let (phase, exit_code, outcome) = update;
    if let Some(item) = turn.items.get_mut(slot) {
        update_item(item, kind, text, phase, exit_code, outcome);
    } else {
        turn.items.push(new_item(kind, text, phase, exit_code, outcome));
    }
    turn.record_item_time(slot, at);
    if let TurnItem::Command { context, .. } = &mut turn.items[slot] {
        if phase != ItemPhase::Completed && matches!(kind, ItemKind::Command | ItemKind::CommandIn { .. }) {
            context.started_at.get_or_insert(at);
        }
        if let ItemKind::CommandIn { cwd } = kind {
            context.cwd = Some(cwd.clone());
        }
    }
    if crate::tool_view::is_tool(&turn.items[slot]) {
        use crate::agent::FileToolAction;
        let previous = turn.tool_updates.get(&slot);
        let operation = match kind {
            ItemKind::FileTool { action, .. } => Some(match action {
                FileToolAction::Read => ToolOperation::Read,
                FileToolAction::Edit => ToolOperation::Edit,
                FileToolAction::Write => ToolOperation::Write,
            }),
            ItemKind::FileRead => Some(ToolOperation::Read),
            ItemKind::Command | ItemKind::CommandIn { .. } | ItemKind::FileChange => None,
            _ => previous.and_then(|update| update.operation),
        };
        let arguments = match kind {
            ItemKind::FileTool { arguments, .. } => Some(arguments.clone()),
            _ => previous.and_then(|update| update.arguments.clone()),
        };
        let output = if !matches!(&turn.items[slot], TurnItem::Command { .. }) && !text.is_empty()
            && matches!(kind, ItemKind::Other { name } if name == "tool_result")
        {
            Some(text.to_owned())
        } else {
            previous.and_then(|update| update.output.clone())
        };
        turn.tool_updates.insert(slot, ToolUpdate {
            order: index,
            finished: phase == ItemPhase::Completed || outcome.is_some(),
            operation,
            arguments,
            outcome,
            output,
        });
    }
}

fn record_work_item_id(turn: &mut Turn, slot: usize, seq: u64, part: usize) {
    let item = &turn.items[slot];
    if crate::tool_view::is_tool(item) || matches!(item, TurnItem::Reasoning { .. }) {
        turn.event_ids.work_items.entry(slot).or_insert((seq, part));
    }
}

fn push_event_item(turn: &mut Turn, event: &ThreadEvent, item: TurnItem) {
    let slot = turn.items.len();
    if let AgentEvent::OutputImages { item_id, images, tool: true, .. } = &event.event {
        if images.len() == 1 && matches!(images[0].source, crate::conversation_image::ImageSource::Reference(_)) {
            turn.event_ids.image_items.insert(slot, item_id.clone());
        }
    }
    turn.items.push(item);
    turn.record_item_time(slot, event.at_ms);
    record_work_item_id(turn, slot, event.seq, 0);
}

fn apply_approval_review(turn: &mut Turn, slot: usize, review: &crate::session::ApprovalReview, at: Timestamp) {
    let item = TurnItem::ApprovalReview(review.clone());
    if let Some(previous) = turn.items.get_mut(slot) {
        *previous = item;
    } else {
        turn.items.push(item);
    }
    turn.record_item_time(slot, at);
}

fn pushed_item(ev: &ThreadEvent) -> Option<TurnItem> {
    use crate::subagents::{Report, Status};
    Some(match &ev.event {
        AgentEvent::Item { kind: ItemKind::Hook { event, label, status, source, duration_ms }, text, exit_code, .. } => {
            TurnItem::Hook(crate::session::HookRun {
                event: event.clone(), label: label.clone(), status: *status,
                exit_code: *exit_code, output: text.clone(),
                at: Some(ev.at_ms),
                source: source.clone(),
                duration_ms: *duration_ms,
            })
        }
        AgentEvent::Item { kind: ItemKind::HookContext { event }, text, .. } =>
            TurnItem::HookContext(crate::session::HookContext { event: event.clone(), text: text.clone() }),
        AgentEvent::AutoCompactionStarted { used_percent, threshold_percent } => TurnItem::Notice {
            text: format!("自動圧縮を開始（使用率 {used_percent:.1}%・設定 {threshold_percent}%）"),
        },
        AgentEvent::AutoCompacted { pre_tokens, post_tokens } => TurnItem::Notice {
            text: match (pre_tokens, post_tokens) {
                (Some(pre), Some(post)) => format!("自動で圧縮しました（{} → {}トークン）",
                    crate::usage::format_tokens(*pre), crate::usage::format_tokens(*post)),
                _ => "自動で圧縮しました".into(),
            },
        },
        AgentEvent::QuestionsAnswered { answers } => TurnItem::Notice {
            text: format!("質問に回答しました{}", answers.iter().map(|answer| format!("\n{}\n→ {}", answer.question, answer.answer)).collect::<String>()),
        },
        AgentEvent::GuardianWarning { message } => TurnItem::Notice { text: message.clone() },
        AgentEvent::CacheCompactionStarted => TurnItem::Notice { text: "送信前に圧縮".into() },
        AgentEvent::Subagent { id, title, status, summary, .. } => TurnItem::ProviderSubagent(Report {
            id: id.clone(), title: title.clone(), status: *status, summary: summary.clone(),
            started_at: (*status == Status::Running).then_some(ev.at_ms), updated_at: ev.at_ms,
        }),
        AgentEvent::OutputPreviews { previews, .. } => TurnItem::OutputPreviews { previews: previews.clone() },
        AgentEvent::OutputImages { images, tool, .. } => TurnItem::OutputImages { images: images.clone(), tool: *tool },
        AgentEvent::Attachment { path } => TurnItem::Attachment { path: path.clone() },
        AgentEvent::Approval { request } => TurnItem::OtherTool { name: format!("承認 {}", approval_label(request)) },
        AgentEvent::ApprovalResolved { decision, .. } => TurnItem::OtherTool {
            name: if matches!(decision, Some(ApprovalDecision::Decline)) { "拒否しました" } else { "承認しました" }.into(),
        },
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. } | AgentEvent::Error { message, .. } => {
            TurnItem::Error { class: crate::scan::classify_error(message), message: message.clone() }
        }
        _ => return None,
    })
}

fn update_hook(item: &mut TurnItem, ev: &ThreadEvent, started_at: Option<Timestamp>) {
    let TurnItem::Hook(run) = item else { return };
    match &ev.event {
        AgentEvent::Item { kind: ItemKind::Hook { status, source, duration_ms, .. }, phase, text, exit_code, .. } => {
            run.status = *status;
            run.exit_code = *exit_code;
            if let Some(source) = source {
                run.source = Some(source.clone());
            }
            if *phase == ItemPhase::Completed {
                run.duration_ms = duration_ms.or_else(|| ev.at_ms.checked_sub(started_at?));
            }
            if !text.is_empty() {
                run.output.clone_from(text);
            }
        }
        AgentEvent::Exited { .. } => run.status = crate::agent::HookStatus::Unknown,
        _ => {}
    }
}

fn update_subagent(item: &mut TurnItem, ev: &ThreadEvent) -> bool {
    let (TurnItem::ProviderSubagent(report), AgentEvent::Subagent { title, status, summary, .. }) = (item, &ev.event)
    else { return false };
    if title.is_some() {
        report.title.clone_from(title);
    }
    if report.status != *status || *status == crate::subagents::Status::Running {
        report.updated_at = ev.at_ms;
    }
    report.status = *status;
    if !summary.is_empty() {
        report.summary.clone_from(summary);
    }
    true
}

fn command_end(phase: ItemPhase, exit_code: Option<i32>, outcome: Option<ItemOutcome>) -> CommandEnd {
    match outcome {
        Some(ItemOutcome::Rejected) => CommandEnd::Rejected,
        Some(ItemOutcome::Failed) => CommandEnd::Failed,
        _ if matches!(phase, ItemPhase::Completed) => {
            if exit_code.filter(|code| *code != 0).is_some() {
                CommandEnd::Failed
            } else {
                CommandEnd::Finished
            }
        }
        _ => CommandEnd::Unspecified,
    }
}

fn mark_command_rejected(item: &mut TurnItem) {
    if let TurnItem::Command { end, .. } = item {
        *end = CommandEnd::Rejected;
    }
}

fn new_item(
    kind: &ItemKind,
    text: &str,
    phase: ItemPhase,
    exit_code: Option<i32>,
    outcome: Option<ItemOutcome>,
) -> TurnItem {
    match kind {
        ItemKind::UserMessage => TurnItem::UserMessage { text: text.to_string() },
        ItemKind::AgentMessage => TurnItem::AssistantMessage { text: text.to_string() },
        ItemKind::Reasoning => TurnItem::Reasoning { text: text.to_string() },
        ItemKind::Command | ItemKind::CommandIn { .. } => TurnItem::Command {
            context: Default::default(),
            command: text.to_string(),
            exit_code,
            output: None,
            end: command_end(phase, exit_code, outcome),
        },
        ItemKind::FileChange | ItemKind::FileTool {
            action: crate::agent::FileToolAction::Edit | crate::agent::FileToolAction::Write, ..
        } => TurnItem::FileChange {
            path: PathBuf::from(text.lines().next().unwrap_or(text)),
            additions: None,
            deletions: None,
        },
        ItemKind::ToolCall | ItemKind::FileRead | ItemKind::FileTool {
            action: crate::agent::FileToolAction::Read, ..
        } => TurnItem::OtherTool { name: text.to_string() },
        ItemKind::Hook { .. } | ItemKind::HookContext { .. } =>
            unreachable!("hooks are replayed with their own lifecycle"),
        ItemKind::Plan => TurnItem::Plan { steps: parse_plan_steps(text) },
        ItemKind::Other { name } => TurnItem::OtherTool { name: name.clone() },
    }
}

fn parse_plan_steps(text: &str) -> Vec<crate::session::PlanStep> {
    use crate::session::{PlanStep, PlanStepStatus};
    text.lines()
        .filter_map(|raw| {
            let line = raw.trim();
            if line.is_empty() {
                return None;
            }
            let (status, rest) = if let Some(rest) = line.strip_prefix("[completed]") {
                (PlanStepStatus::Completed, rest)
            } else if let Some(rest) = line.strip_prefix("[in_progress]") {
                (PlanStepStatus::InProgress, rest)
            } else if let Some(rest) = line.strip_prefix("[pending]") {
                (PlanStepStatus::Pending, rest)
            } else if let Some(rest) = line
                .strip_prefix("- [x]")
                .or_else(|| line.strip_prefix("- [X]"))
                .or_else(|| line.strip_prefix("* [x]"))
                .or_else(|| line.strip_prefix("* [X]"))
            {
                (PlanStepStatus::Completed, rest)
            } else if let Some(rest) = line
                .strip_prefix("- [~]")
                .or_else(|| line.strip_prefix("* [~]"))
            {
                (PlanStepStatus::InProgress, rest)
            } else if let Some(rest) = line
                .strip_prefix("- [ ]")
                .or_else(|| line.strip_prefix("* [ ]"))
            {
                (PlanStepStatus::Pending, rest)
            } else if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
                (PlanStepStatus::Pending, rest)
            } else {
                (PlanStepStatus::Pending, line)
            };
            let step_text = rest.trim();
            if step_text.is_empty() {
                None
            } else {
                Some(PlanStep {
                    text: step_text.to_string(),
                    status,
                })
            }
        })
        .collect()
}

fn update_item(
    item: &mut TurnItem,
    kind: &ItemKind,
    text: &str,
    phase: ItemPhase,
    next_exit: Option<i32>,
    outcome: Option<ItemOutcome>,
) {
    match item {
        TurnItem::UserMessage { text: dest }
        | TurnItem::AssistantMessage { text: dest }
        | TurnItem::Reasoning { text: dest } => {
            if !text.is_empty() {
                *dest = text.to_string();
            }
        }
        TurnItem::Command { command, exit_code, end, output, .. } => {
            if matches!(kind, ItemKind::Other { name } if name == "tool_result") && !text.is_empty() {
                *output = Some(text.to_owned());
            }
            if matches!(kind, ItemKind::Command | ItemKind::CommandIn { .. }) && !text.is_empty() {
                *command = text.to_string();
            }
            if next_exit.is_some() {
                *exit_code = next_exit;
            }
            let next = command_end(phase, next_exit.or(*exit_code), outcome);
            // 先に拒否と分かっていれば、後からの完了で上書きしない。
            if !matches!(*end, CommandEnd::Rejected) {
                *end = next;
            }
        }
        TurnItem::FileChange { path, .. } => {
            if matches!(kind, ItemKind::FileChange | ItemKind::FileTool { .. }) && !text.is_empty() {
                *path = PathBuf::from(text.lines().next().unwrap_or(text));
            }
        }
        TurnItem::Plan { steps } => {
            if matches!(kind, ItemKind::Plan) && !text.is_empty() {
                *steps = parse_plan_steps(text);
            }
        }
        TurnItem::OtherTool { name } => {
            if matches!(kind, ItemKind::Command | ItemKind::CommandIn { .. } | ItemKind::FileChange
                | ItemKind::FileTool { action: crate::agent::FileToolAction::Edit | crate::agent::FileToolAction::Write, .. }) {
                *item = new_item(kind, text, phase, next_exit, outcome);
            } else if !text.is_empty() && !matches!(kind, ItemKind::Other { name } if name == "tool_result") {
                *name = text.to_string();
            }
        }
        _ => {}
    }
}

fn apply_delta_content(turn: &mut Turn, slot: usize, stream: DeltaStream, text: &str, index: usize, at: Timestamp) {
    if let Some(item) = turn.items.get_mut(slot) {
        append_delta(item, stream, text);
    } else {
        let mut item = match stream {
            DeltaStream::Message => TurnItem::AssistantMessage { text: String::new() },
            DeltaStream::UserMessage => TurnItem::UserMessage { text: String::new() },
            DeltaStream::Reasoning => TurnItem::Reasoning { text: String::new() },
            DeltaStream::CommandOutput => TurnItem::Command {
                context: Default::default(),
                command: String::new(),
                exit_code: None,
                output: Some(String::new()),
                end: crate::session::CommandEnd::Unspecified,
            },
        };
        append_delta(&mut item, stream, text);
        turn.items.push(item);
    }
    turn.record_item_time(slot, at);
    if stream == DeltaStream::CommandOutput {
        let update = turn.tool_updates.entry(slot).or_insert(ToolUpdate {
            order: index, finished: false, operation: None, arguments: None, outcome: None, output: None,
        });
        if !update.finished {
            update.order = index;
        }
    }
}

fn delta_matches_item(item: &TurnItem, stream: DeltaStream) -> bool {
    matches!((item, stream),
        (TurnItem::AssistantMessage { .. }, DeltaStream::Message)
        | (TurnItem::UserMessage { .. }, DeltaStream::UserMessage)
        | (TurnItem::Reasoning { .. }, DeltaStream::Reasoning)
        | (TurnItem::Command { .. }, DeltaStream::CommandOutput)
    )
}

fn append_delta(item: &mut TurnItem, stream: DeltaStream, text: &str) {
    match (item, stream) {
        (TurnItem::UserMessage { text: dest }, DeltaStream::UserMessage)
        | (TurnItem::AssistantMessage { text: dest }, DeltaStream::Message)
        | (TurnItem::Reasoning { text: dest }, DeltaStream::Reasoning) => dest.push_str(text),
        (TurnItem::Command { output, .. }, DeltaStream::CommandOutput) => {
            let dest = output.get_or_insert_with(String::new);
            dest.push_str(text);
        }
        _ => {}
    }
}

fn map_approval(request: &crate::agent::ApprovalRequest, at: Timestamp) -> ApprovalRequest {
    let (kind, detail) = match &request.kind {
        AgentApprovalKind::Command { command, cwd } => (
            ApprovalKind::Command,
            format!("{command} ({cwd})"),
        ),
        AgentApprovalKind::FileChange { summary, .. } => (ApprovalKind::FilePatch, summary.clone()),
        AgentApprovalKind::Permissions { summary } => (ApprovalKind::Permissions, summary.clone()),
        AgentApprovalKind::UserInput { prompt, .. } => (ApprovalKind::UserInput, prompt.clone()),
        AgentApprovalKind::Other { summary } => (ApprovalKind::Permissions, summary.clone()),
    };
    ApprovalRequest {
        kind,
        detail,
        requested_at: Some(at),
        call_id: request.id.clone(),
    }
}

fn approval_label(request: &crate::agent::ApprovalRequest) -> String {
    request
        .detail
        .clone()
        .unwrap_or_else(|| request.id.clone())
}

pub(crate) fn agent_kind(runtime: &str) -> AgentKind {
    match runtime.to_ascii_lowercase().as_str() {
        "codex" => AgentKind::Codex,
        "claude" => AgentKind::Claude,
        "cursor" => AgentKind::Cursor,
        "grok" => AgentKind::Grok,
        "opencode" => AgentKind::OpenCode,
        "devin" => AgentKind::Devin,
        "deepseek" => AgentKind::DeepSeek,
        "sakana" => AgentKind::Sakana,
        other => AgentKind::Other(other.to_string()),
    }
}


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
struct VisibleTurnIds {
    ids: Vec<String>,
    explicit: bool,
}

impl VisibleTurnIds {
    fn apply(&mut self, event: &AgentEvent, claude: bool) {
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetaHint {
    pub side_session: bool,
    pub account_profile: Option<String>,
    pub agent: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub native_session_id: Option<String>,
    pub location: Option<Location>,
    pub parent: Option<String>,
    pub title: Option<String>,
}

const TOUCHED_META_LIMIT: usize = 512;
static TOUCHED_META: LazyLock<Mutex<HashMap<PathBuf, Option<MetaHint>>>> =
    LazyLock::new(Mutex::default);

pub fn persist(base: &Path, event: &ThreadEvent, hint: Option<&MetaHint>) -> Result<(), String> {
    let meta = touch_meta(base, event, hint);
    append(base, event)?;
    meta
}

pub fn touch_meta(base: &Path, event: &ThreadEvent, hint: Option<&MetaHint>) -> Result<(), String> {
    let path = meta_path(base, &event.thread_id.0).map_err(|e| e.to_string())?;
    let updates_meta = matches!(
        &event.event,
        AgentEvent::Started { .. } | AgentEvent::Title { .. } | AgentEvent::TurnReverted { .. }
    );
    // Keep the cache in step with the disk write and with explicit save_meta calls.
    let mut touched = TOUCHED_META.lock().unwrap_or_else(|err| err.into_inner());
    if !updates_meta && touched.get(&path).is_some_and(|saved| saved.as_ref() == hint) {
        let check_exists = matches!(
            &event.event,
            AgentEvent::TurnStarted { .. } | AgentEvent::TurnCompleted { .. }
                | AgentEvent::Error { .. } | AgentEvent::Exited { .. }
        );
        if !check_exists || path.exists() {
            return Ok(());
        }
        touched.remove(&path);
    }
    let previous = load_meta(base, &event.thread_id.0);
    let mut meta = previous.clone().unwrap_or_else(|| ThreadMeta {
        side_session: false,
        account_profile: hint.and_then(|item| item.account_profile.clone()),
        thread_id: event.thread_id.0.clone(),
        agent: hint
            .map(|item| item.agent.clone())
            .filter(|item| !item.is_empty())
            .unwrap_or_else(|| "unknown".into()),
        cwd: hint.and_then(|item| item.cwd.clone()),
        title: hint.and_then(|item| item.title.clone()),
        native_session_id: hint.and_then(|item| item.native_session_id.clone()),
        model: hint.and_then(|item| item.model.clone()),
        location: None,
        parent: None,
    });
    if let Some(hint) = hint {
        meta.side_session |= hint.side_session;
        if !hint.agent.is_empty() {
            meta.agent = hint.agent.clone();
        }
        if hint.cwd.is_some() {
            meta.cwd = hint.cwd.clone();
        }
        if hint.account_profile.is_some() {
            meta.account_profile.clone_from(&hint.account_profile);
        }
        if meta.model.is_none() {
            meta.model.clone_from(&hint.model);
        }
        if meta.title.is_none() {
            meta.title.clone_from(&hint.title);
        }
        if hint.location.is_some() {
            meta.location.clone_from(&hint.location);
        }
        if hint.parent.is_some() {
            meta.parent.clone_from(&hint.parent);
        }
        if hint.native_session_id.is_some() {
            meta.native_session_id = hint.native_session_id.clone();
        }
    }
    match &event.event {
        AgentEvent::Started {
            native_session_id,
            model,
        } => {
            if !native_session_id.is_empty() {
                meta.native_session_id = Some(native_session_id.clone());
            }
            if !model.is_empty() {
                meta.model = Some(model.clone());
            }
        }
        AgentEvent::Title { title } if !title.trim().is_empty() => {
            meta.title = Some(title.clone());
        }
        AgentEvent::TurnReverted { native_session_id: Some(id), .. } => {
            meta.native_session_id = Some(id.clone());
        }
        _ => {}
    }
    if previous.as_ref() != Some(&meta) {
        write_meta(&path, &meta)?;
    }
    if touched.len() >= TOUCHED_META_LIMIT && !touched.contains_key(&path) {
        touched.clear();
    }
    touched.insert(path, hint.cloned());
    Ok(())
}

/// スキャン結果に、自前履歴があるスレッドを足す／上書きする。
pub fn merge_sessions(scanned: Vec<Session>, owned: Vec<Session>) -> Vec<Session> {
    let mut out = scanned;
    for session in owned {
        let matched = out.iter().position(|item| item.id == session.id).or_else(|| {
            out.iter().position(|item| {
                item.parent.is_none() && session.parent.is_none() && item.cwd == session.cwd
                    && item.agent == session.agent
                    && item.title == session.title
                    && item.title.is_some()
            })
        });
        if let Some(index) = matched {
            let existing = &mut out[index];
            let same_id = existing.id == session.id;
            let owned_status = session.turns.last().map(|turn| turn.status.clone());
            existing.goal = session.goal;
            if session.parent.is_some() {
                existing.parent = session.parent;
            }
            if session.context_updated_at.is_some() && session.context_updated_at >= existing.context_updated_at {
                existing.context_updated_at = session.context_updated_at;
                existing.context = session.context;
            }
            if same_id && session.location.is_some() {
                existing.location = session.location;
                existing.cwd = session.cwd.clone();
            }
            if same_id && session.title.is_some() {
                existing.title.clone_from(&session.title);
            }
            let owned_items: usize = session.turns.iter().map(|turn| turn.items.len()).sum();
            let existing_items: usize = existing.turns.iter().map(|turn| turn.items.len()).sum();
            let rewound_owned = same_id
                && !session.turns.is_empty()
                && existing.turns.len() > session.turns.len()
                && session.updated_at > existing.updated_at
                && existing.turns.first().and_then(|t| t.started_at)
                    == session.turns.first().and_then(|t| t.started_at);
            let richer_same_len = existing.turns.len() == session.turns.len()
                && (owned_items > existing_items
                    || (same_id && owned_items == existing_items && !session.turns.is_empty()));
            if existing.turns.len() < session.turns.len()
                || existing.turns.iter().all(|turn| turn.items.is_empty())
                || richer_same_len
                || rewound_owned
            {
                existing.turns = session.turns;
                if existing.title.is_none() {
                    existing.title = session.title;
                }
                if existing.cwd.is_none() {
                    existing.cwd = session.cwd;
                }
                existing.usage = session.usage;
                existing.updated_at = session.updated_at.or(existing.updated_at);
            }
            if same_id {
                existing.pending_approvals = session.pending_approvals;
                if let (Some(status), Some(last)) = (owned_status, existing.turns.last_mut()) {
                    if matches!(last.status, TurnStatus::Running | TurnStatus::WaitingApproval)
                        || matches!(status, TurnStatus::Running | TurnStatus::WaitingApproval)
                    {
                        last.status = status;
                    }
                }
            }
        } else {
            out.push(session);
        }
    }
    out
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
struct OwnedResumeInfo {
    has_events: bool,
    max_seq: u64,
    native_id: Option<String>,
    model: Option<String>,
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

fn scan_owned_resume_info(base: &Path, thread_id: &str) -> Result<OwnedResumeInfo, &'static str> {
    use std::io::BufRead;

    #[derive(Deserialize)]
    struct SeqLine {
        seq: u64,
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
    let mut state_events: Vec<(u64, usize, Option<String>, Option<String>)> = Vec::new();
    let mut line_index = 0usize;

    loop {
        buf.clear();
        let read = reader.read_until(b'\n', &mut buf).map_err(|_| "会話の履歴を読めません")?;
        if read == 0 {
            break;
        }
        let text = std::str::from_utf8(&buf).map_err(|_| "会話の履歴を読めません")?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let bytes = trimmed.as_bytes();
        if contains_subslice(bytes, b"\"started\"") || contains_subslice(bytes, b"\"turn_reverted\"") {
            if let Ok(ev) = serde_json::from_str::<ThreadEvent>(trimmed) {
                has_events = true;
                max_seq = max_seq.max(ev.seq);
                match ev.event {
                    AgentEvent::Started { native_session_id, model } => {
                        state_events.push((
                            ev.seq,
                            line_index,
                            (!native_session_id.is_empty()).then_some(native_session_id),
                            (!model.is_empty()).then_some(model),
                        ));
                    }
                    AgentEvent::TurnReverted { native_session_id: Some(id), .. } => {
                        state_events.push((ev.seq, line_index, Some(id), None));
                    }
                    _ => {}
                }
            }
        } else if let Some(seq) = extract_seq_fast(bytes)
            .or_else(|| serde_json::from_str::<SeqLine>(trimmed).ok().map(|line| line.seq))
        {
            has_events = true;
            max_seq = max_seq.max(seq);
        }
        line_index += 1;
    }

    state_events.sort_by_key(|(seq, order, _, _)| (*seq, *order));
    let mut native_id = None;
    let mut model = None;
    for (_, _, next_native, next_model) in state_events {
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
    let info = scan_owned_resume_info(base, &thread.0).map_err(|_| "会話の履歴を読めません")?;
    let meta = load_meta(base, &thread.0);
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
    let params = crate::agent::StartParams {
        project: None,
        side_session: meta.as_ref().is_some_and(|item| item.side_session),
        account_profile: meta.and_then(|item| item.account_profile),
        cwd,
        additional_folders: Vec::new(),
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
fn output_turn_id<'a>(id: &'a str, native: Option<&str>, last_started: Option<&'a str>) -> &'a str {
    if native == Some(id) {
        last_started.unwrap_or(id)
    } else {
        id
    }
}

#[cfg(test)]
mod tests {
    fn empty_thread_events() -> Vec<AgentEvent> {
        vec![
            AgentEvent::Item {
                turn_id: "t".into(), item_id: "hook".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Hook { event: "SessionStart".into(), label: "SessionStart".into(),
                    status: crate::agent::HookStatus::Succeeded, source: None, duration_ms: None },
                text: String::new(), exit_code: None, outcome: None,
            },
            AgentEvent::Exited { code: Some(1) },
        ]
    }

    fn save_hide_test_thread(base: &Path, events: Vec<AgentEvent>) -> (String, crate::threads::ThreadKey) {
        let thread_id = "h-hide-empty";
        let meta = ThreadMeta {
            side_session: false,
            account_profile: None, thread_id: thread_id.into(), agent: "codex".into(),
            cwd: None, location: None, title: None, native_session_id: Some("native-hide-empty".into()),
            model: None, parent: None,
        };
        save_meta(base, &meta).unwrap();
        for (index, event) in events.into_iter().enumerate() {
            append(base, &ThreadEvent {
                thread_id: ThreadId(thread_id.into()), seq: index as u64 + 1, at_ms: index as u64 + 1, event,
            }).unwrap();
        }
        let records = events::load(base, thread_id).unwrap();
        let session = session_from_events(thread_id, Some(&meta), &records);
        (thread_id.into(), crate::threads::ThreadKey::of(&session))
    }

    #[test]
    fn next_turn_number_matches_replay_with_legacy_turns_and_rewinds() {
        let base = tempfile::tempdir().unwrap();
        let thread_id = "h-next-turn";
        save_meta(base.path(), &ThreadMeta {
            side_session: false, account_profile: None, thread_id: thread_id.into(), agent: "claude".into(),
            cwd: None, location: None, title: None, native_session_id: Some("native".into()),
            model: None, parent: None,
        }).unwrap();
        let records = [
            AgentEvent::Item {
                turn_id: "native".into(), item_id: "legacy-answer".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: "old reply".into(), exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id: "legacy-result".into(), outcome: TurnOutcome::Completed },
            AgentEvent::TurnStarted { turn_id: "new-turn".into() },
            AgentEvent::TurnStarted { turn_id: "new-turn".into() },
            AgentEvent::TurnReverted { before_turn_id: "new-turn".into(), native_session_id: Some("rewound".into()) },
        ];
        assert_eq!(next_turn_number(base.path(), thread_id), Ok(1));
        for (index, event) in records.into_iter().enumerate() {
            append(base.path(), &ThreadEvent {
                thread_id: ThreadId(thread_id.into()), seq: index as u64, at_ms: index as u64, event,
            }).unwrap();
            let session = replay_with_supervisor(base.path(), thread_id, None).unwrap();
            assert_eq!(next_turn_number(base.path(), thread_id), Ok(session.turns.len() as u32 + 1));
        }
        assert_eq!(next_turn_number(base.path(), thread_id), Ok(2));
    }

    #[test]
    fn next_turn_number_propagates_journal_read_errors() {
        let base = tempfile::tempdir().unwrap();
        let thread_id = "h-next-turn-unreadable";
        assert_eq!(next_turn_number(base.path(), thread_id), Ok(1));

        let path = events::log_path(base.path(), thread_id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, [0xff, b'\n']).unwrap();
        assert!(next_turn_number(base.path(), thread_id).is_err());
    }

    #[test]
    fn completed_turn_saves_its_first_hint_and_deltas_skip_meta_reads() {
        let base = tempfile::tempdir().unwrap();
        let completed = ev(1, AgentEvent::TurnCompleted {
            turn_id: "turn".into(),
            outcome: TurnOutcome::Completed,
        });
        let hint = MetaHint {
            agent: "claude".into(),
            title: Some("launch marker".into()),
            native_session_id: Some("native".into()),
            ..Default::default()
        };
        persist(base.path(), &completed, Some(&hint)).unwrap();
        let meta = load_meta(base.path(), &completed.thread_id.0).unwrap();
        assert_eq!(meta.agent, hint.agent);
        assert_eq!(meta.title, hint.title);
        assert_eq!(meta.native_session_id, hint.native_session_id);

        let reads = META_READS.get();
        for seq in 2..=17 {
            let delta = ev(seq, AgentEvent::Delta {
                turn_id: "turn".into(),
                item_id: "text".into(),
                stream: DeltaStream::Message,
                text: "hello".into(),
            });
            persist(base.path(), &delta, Some(&hint)).unwrap();
        }
        assert_eq!(META_READS.get(), reads);
    }

    #[test]
    fn turn_boundary_restores_removed_meta_without_delta_reads() {
        let base = tempfile::tempdir().unwrap();
        let hint = MetaHint { agent: "claude".into(), cwd: Some("/project".into()), ..Default::default() };
        let start = ev(1, AgentEvent::TurnStarted { turn_id: "turn".into() });
        touch_meta(base.path(), &start, Some(&hint)).unwrap();
        let path = meta_path(base.path(), &start.thread_id.0).unwrap();
        fs::remove_file(&path).unwrap();

        let reads = META_READS.get();
        let delta = ev(2, AgentEvent::Delta {
            turn_id: "turn".into(), item_id: "text".into(),
            stream: DeltaStream::Message, text: "hello".into(),
        });
        persist(base.path(), &delta, Some(&hint)).unwrap();
        assert_eq!(META_READS.get(), reads);
        assert!(!path.exists());

        let complete = ev(3, AgentEvent::TurnCompleted {
            turn_id: "turn".into(), outcome: TurnOutcome::Completed,
        });
        persist(base.path(), &complete, Some(&hint)).unwrap();
        let meta = load_meta(base.path(), &complete.thread_id.0).unwrap();
        assert_eq!(meta.agent, hint.agent);
        assert_eq!(meta.cwd, hint.cwd);
    }

    #[test]
    fn changed_stream_hint_and_title_merge_with_disk_meta() {
        let base = tempfile::tempdir().unwrap();
        let path = base.path();
        let hint = MetaHint { agent: "claude".into(), ..Default::default() };
        let started = ev(1, AgentEvent::Started { native_session_id: "native".into(), model: "model".into() });
        persist(path, &started, Some(&hint)).unwrap();
        let delta = ev(2, AgentEvent::Delta {
            turn_id: "turn".into(), item_id: "text".into(), stream: DeltaStream::Message, text: "hello".into(),
        });
        let stream_hint = MetaHint { cwd: Some("/stream".into()), ..hint };
        persist(path, &delta, Some(&stream_hint)).unwrap();
        let mut meta = load_meta(path, &delta.thread_id.0).unwrap();
        assert_eq!(meta.cwd, stream_hint.cwd);

        meta.cwd = Some("/saved".into());
        save_meta(path, &meta).unwrap();
        persist(path, &delta, Some(&stream_hint)).unwrap();
        meta.cwd.clone_from(&stream_hint.cwd);
        assert_eq!(load_meta(path, &delta.thread_id.0), Some(meta.clone()));

        meta.parent = Some("external-parent".into());
        let meta_path = meta_path(path, &delta.thread_id.0).unwrap();
        fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
        let titled = ev(3, AgentEvent::Title { title: "new title".into() });
        persist(path, &titled, Some(&stream_hint)).unwrap();
        meta.title = Some("new title".into());
        assert_eq!(load_meta(path, &delta.thread_id.0), Some(meta));
    }

    #[test]
    fn a_failed_turn_can_create_meta_from_its_hint() {
        let base = tempfile::tempdir().unwrap();
        let event = ev(1, AgentEvent::TurnCompleted {
            turn_id: "failed".into(), outcome: TurnOutcome::Failed { message: "failed".into() },
        });
        let hint = MetaHint { agent: "claude".into(), title: Some("prompt".into()), ..Default::default() };
        persist(base.path(), &event, Some(&hint)).unwrap();
        let meta = load_meta(base.path(), &event.thread_id.0).unwrap();
        assert_eq!(meta.agent, "claude");
        assert_eq!(meta.title.as_deref(), Some("prompt"));
    }

    #[test]
    fn hide_if_no_prompt_hides_hook_only_history() {
        let base = tempfile::tempdir().unwrap();
        let (thread, key) = save_hide_test_thread(base.path(), empty_thread_events());
        assert!(hide_if_no_prompt(base.path(), &thread));
        let store = crate::threads::MetaStore::load(base.path()).unwrap();
        assert!(crate::threads::is_deleted(store.threads.get(&key)));
    }

    #[test]
    fn hide_if_no_prompt_keeps_user_message_history() {
        let base = tempfile::tempdir().unwrap();
        let mut events = empty_thread_events();
        events.insert(1, AgentEvent::Item {
            turn_id: "t".into(), item_id: "user".into(), phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage, text: "hello".into(), exit_code: None, outcome: None,
        });
        let (thread, key) = save_hide_test_thread(base.path(), events);
        assert!(!hide_if_no_prompt(base.path(), &thread));
        let store = crate::threads::MetaStore::load(base.path()).unwrap();
        assert!(!crate::threads::is_deleted(store.threads.get(&key)));
    }

    #[test]
    fn hide_if_no_prompt_keeps_thread_with_saved_draft() {
        let base = tempfile::tempdir().unwrap();
        let (thread, key) = save_hide_test_thread(base.path(), empty_thread_events());
        let dir = base.path().join(".hisyocode");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("drafts.json"), format!(r#"{{"thread:{}":{{"text":" draft "}}}}"#, key.0)).unwrap();
        assert!(!hide_if_no_prompt(base.path(), &thread));
        let store = crate::threads::MetaStore::load(base.path()).unwrap();
        assert!(!crate::threads::is_deleted(store.threads.get(&key)));
    }

    #[test]
    fn hide_if_no_prompt_keeps_thread_with_queued_item() {
        let base = tempfile::tempdir().unwrap();
        let (thread, key) = save_hide_test_thread(base.path(), empty_thread_events());
        let mut queue = crate::queue::QueueStore::default();
        queue.enqueue(key.clone(), "queued", 1).unwrap();
        queue.save(base.path()).unwrap();
        assert!(!hide_if_no_prompt(base.path(), &thread));
        let store = crate::threads::MetaStore::load(base.path()).unwrap();
        assert!(!crate::threads::is_deleted(store.threads.get(&key)));
    }

    #[test]
    fn reasoning_stays_between_tools_when_a_provider_reuses_the_item_id() {
        let delta = |text: &str| AgentEvent::Delta {
            turn_id: "t".into(), item_id: "thought".into(), stream: DeltaStream::Reasoning, text: text.into(),
        };
        let item = |id: &str, kind, phase, text: &str| AgentEvent::Item {
            turn_id: "t".into(), item_id: id.into(), phase, kind, text: text.into(), exit_code: None, outcome: None,
        };
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, delta("まず")),
            ev(3, delta("調べる。")),
            ev(4, item("cmd", ItemKind::Command, ItemPhase::Started, "git status")),
            ev(5, item("cmd", ItemKind::Command, ItemPhase::Completed, "git status")),
            ev(6, delta("続けて")),
            ev(7, delta("読む。")),
            ev(8, item("thought", ItemKind::Reasoning, ItemPhase::Completed, "まず調べる。続けて読む。")),
            ev(9, item("read", ItemKind::FileRead, ItemPhase::Started, "package.json")),
        ];
        let session = session_from_events("h-1", None, &events);
        let turn = &session.turns[0];
        assert!(matches!(turn.items.as_slice(), [
            TurnItem::Reasoning { text: first }, TurnItem::Command { .. },
            TurnItem::Reasoning { text: second }, TurnItem::OtherTool { .. },
        ] if first == "まず調べる。" && second == "続けて読む。"));
        assert_eq!(crate::tool_view::current_activity(turn, 0..4).unwrap().text, "package.json を読んでいる");
    }

    fn shared_acp_delta(stream: DeltaStream, text: &str) -> AgentEvent {
        AgentEvent::Delta {
            turn_id: "t".into(), item_id: "step-59".into(), stream, text: text.into(),
        }
    }

    #[test]
    fn saved_acp_log_restores_all_text_when_thought_and_reply_share_an_id() {
        let base = tempfile::tempdir().unwrap();
        let id = "h-1";
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, shared_acp_delta(DeltaStream::Reasoning, "調べました。")),
            ev(3, shared_acp_delta(DeltaStream::Message, "返答の前半。")),
            ev(4, shared_acp_delta(DeltaStream::Message, "返答の後半。")),
            ev(5, AgentEvent::TurnCompleted { turn_id: "t".into(), outcome: TurnOutcome::Completed }),
        ];
        for event in &events {
            append(base.path(), event).unwrap();
        }

        let expected = [
            TurnItem::Reasoning { text: "調べました。".into() },
            TurnItem::AssistantMessage { text: "返答の前半。返答の後半。".into() },
        ];
        let session = replay(base.path(), id).unwrap();
        assert_eq!(session.turns[0].items.as_slice(), expected);

        let mut history = History::new(base.path(), id);
        history.refresh().unwrap();
        assert!(history.snapshot(None).1.contains_key(&0));
        history.set_window(0..1).unwrap();
        assert_eq!(history.snapshot(None).0.turns[0].items.as_slice(), expected);
    }

    #[test]
    fn work_block_times_match_live_replay_and_history_restore() {
        let events = [
            (1_000, AgentEvent::TurnStarted { turn_id: "t".into() }),
            (2_000, AgentEvent::Item { turn_id: "t".into(), item_id: "thought".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Reasoning, text: "考える".into(), exit_code: None, outcome: None }),
            (6_000, AgentEvent::Delta { turn_id: "t".into(), item_id: "reply".into(), stream: DeltaStream::Message, text: "途中の返答".into() }),
            (7_000, AgentEvent::Item { turn_id: "t".into(), item_id: "command".into(), phase: ItemPhase::Started,
                kind: ItemKind::Command, text: "echo test".into(), exit_code: None, outcome: None }),
            (8_000, AgentEvent::Item { turn_id: "t".into(), item_id: "command".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Command, text: "echo test".into(), exit_code: Some(0), outcome: None }),
            (9_000, AgentEvent::TurnCompleted { turn_id: "t".into(), outcome: TurnOutcome::Completed }),
        ].into_iter().enumerate().map(|(i, (at_ms, event))| ThreadEvent {
            thread_id: ThreadId("h-1".into()), seq: i as u64 + 1, at_ms, event,
        }).collect::<Vec<_>>();
        let live = session_from_events("h-1", None, &events);
        let base = tempfile::tempdir().unwrap();
        for event in &events { append(base.path(), event).unwrap(); }
        let mut history = History::new(base.path(), "h-1");
        history.refresh().unwrap();
        history.set_window(0..1).unwrap();
        let restored = history.snapshot(None).0;
        assert_eq!(restored.turns[0].item_times, live.turns[0].item_times);
        assert_eq!(crate::tool_view::work_log_timing(&live.turns[0], 0..1), crate::tool_view::WorkLogTiming::Elapsed("0:04".into()));
        assert_eq!(crate::tool_view::work_log_timing(&restored.turns[0], 0..1), crate::tool_view::WorkLogTiming::Elapsed("0:04".into()));
        assert_eq!(crate::tool_view::work_log_timing(&restored.turns[0], 2..3), crate::tool_view::WorkLogTiming::Elapsed("0:02".into()));
    }

    #[test]
    fn shared_acp_id_keeps_the_reply_between_thoughts_and_strips_the_snapshot_prefix() {
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, shared_acp_delta(DeltaStream::Reasoning, "最初に調べる。")),
            ev(3, shared_acp_delta(DeltaStream::Message, "途中の返答。")),
            ev(4, shared_acp_delta(DeltaStream::Reasoning, "続けて確認する。")),
            ev(5, AgentEvent::Item {
                turn_id: "t".into(), item_id: "step-59".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Reasoning, text: "最初に調べる。続けて確認する。完了。".into(),
                exit_code: None, outcome: None,
            }),
        ];
        let session = session_from_events("h-1", None, &events);
        assert_eq!(session.turns[0].items.as_slice(), [
            TurnItem::Reasoning { text: "最初に調べる。".into() },
            TurnItem::AssistantMessage { text: "途中の返答。".into() },
            TurnItem::Reasoning { text: "続けて確認する。完了。".into() },
        ]);
    }

    #[test]
    fn message_delta_gets_its_own_slot_when_its_id_matches_a_command() {
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, AgentEvent::Item {
                turn_id: "t".into(), item_id: "step-59".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Command, text: "git status".into(), exit_code: Some(0), outcome: None,
            }),
            ev(3, shared_acp_delta(DeltaStream::Message, "コマンドの")),
            ev(4, shared_acp_delta(DeltaStream::Message, "結果です。")),
        ];
        let session = session_from_events("h-1", None, &events);
        assert!(matches!(session.turns[0].items.as_slice(), [
            TurnItem::Command { command, .. }, TurnItem::AssistantMessage { text },
        ] if command == "git status" && text == "コマンドの結果です。"));
    }

    #[test]
    fn reasoning_and_message_deltas_with_same_item_id_replay_as_separate_items() {
        let delta = |stream, text: &str| AgentEvent::Delta {
            turn_id: "t".into(), item_id: "step-35".into(), stream, text: text.into(),
        };
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, delta(DeltaStream::Reasoning, "考えて")),
            ev(3, delta(DeltaStream::Reasoning, "います。")),
            ev(4, delta(DeltaStream::Message, "回答の")),
            ev(5, delta(DeltaStream::Message, "本文です。")),
        ];
        let replayed = session_from_events("h-1", None, &events);
        assert!(matches!(replayed.turns[0].items.as_slice(), [
            TurnItem::Reasoning { text: reasoning },
            TurnItem::AssistantMessage { text: message },
        ] if reasoning == "考えています。" && message == "回答の本文です。"));

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        for event in &events {
            append(&base, event).unwrap();
        }
        let mut history = History::new(&base, "h-1");
        history.refresh().unwrap();
        history.set_window(0..1).unwrap();
        let (snapshot, _) = history.snapshot(None);
        assert_eq!(snapshot.turns[0].items, replayed.turns[0].items);
    }

    #[test]
    fn final_message_item_with_same_id_does_not_overwrite_reasoning() {
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, AgentEvent::Delta {
                turn_id: "t".into(), item_id: "step-35".into(),
                stream: DeltaStream::Reasoning, text: "考えた内容".into(),
            }),
            ev(3, AgentEvent::Item {
                turn_id: "t".into(), item_id: "step-35".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: "回答本文".into(), exit_code: None, outcome: None,
            }),
        ];
        let session = session_from_events("h-1", None, &events);
        assert!(matches!(session.turns[0].items.as_slice(), [
            TurnItem::Reasoning { text: reasoning },
            TurnItem::AssistantMessage { text: message },
        ] if reasoning == "考えた内容" && message == "回答本文"));
    }

    #[test]
    fn reasoning_before_tool_does_not_prefix_message_after_tool() {
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, AgentEvent::Delta {
                turn_id: "t".into(), item_id: "step-35".into(),
                stream: DeltaStream::Reasoning, text: "思考テキスト".into(),
            }),
            ev(3, AgentEvent::Item {
                turn_id: "t".into(), item_id: "tool-1".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Command, text: "cargo check".into(), exit_code: None, outcome: None,
            }),
            ev(4, AgentEvent::Delta {
                turn_id: "t".into(), item_id: "step-35".into(),
                stream: DeltaStream::Message, text: "回答本文".into(),
            }),
            ev(5, AgentEvent::Item {
                turn_id: "t".into(), item_id: "step-35".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: "回答本文".into(), exit_code: None, outcome: None,
            }),
        ];
        let session = session_from_events("h-1", None, &events);
        assert!(matches!(session.turns[0].items.as_slice(), [
            TurnItem::Reasoning { text: reasoning },
            TurnItem::Command { .. },
            TurnItem::AssistantMessage { text: message },
        ] if reasoning == "思考テキスト" && message == "回答本文"));
    }

    #[test]
    fn command_output_delta_keeps_file_change_slot_and_completes_history_update() {
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, AgentEvent::Item {
                turn_id: "t".into(), item_id: "f1".into(), phase: ItemPhase::Started,
                kind: ItemKind::FileChange, text: "a.rs".into(), exit_code: None, outcome: None,
            }),
            ev(3, AgentEvent::Delta {
                turn_id: "t".into(), item_id: "f1".into(),
                stream: DeltaStream::CommandOutput, text: "diff output".into(),
            }),
            ev(4, AgentEvent::Item {
                turn_id: "t".into(), item_id: "f1".into(), phase: ItemPhase::Completed,
                kind: ItemKind::FileChange, text: "a.rs".into(), exit_code: None, outcome: None,
            }),
        ];
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        for event in &events {
            append(&base, event).unwrap();
        }

        let replayed = replay(&base, "h-1").unwrap();
        let turn = &replayed.turns[0];
        assert!(matches!(turn.items.as_slice(), [TurnItem::FileChange { .. }]));
        assert!(turn.tool_updates.get(&0).is_some_and(|update| update.finished));

        let mut history = History::new(&base, "h-1");
        history.refresh().unwrap();
        history.set_window(0..1).unwrap();
        let (snapshot, _) = history.snapshot(None);
        assert_eq!(snapshot.turns[0].items, turn.items);
        assert_eq!(snapshot.turns[0].tool_updates, turn.tool_updates);
    }

    #[test]
    fn reasoning_prefix_does_not_leak_into_message_split_after_tool() {
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, AgentEvent::Delta {
                turn_id: "t".into(), item_id: "step-35".into(),
                stream: DeltaStream::Reasoning, text: "思考テキスト".into(),
            }),
            ev(3, AgentEvent::Delta {
                turn_id: "t".into(), item_id: "step-35".into(),
                stream: DeltaStream::Message, text: "回答の前半".into(),
            }),
            ev(4, AgentEvent::Item {
                turn_id: "t".into(), item_id: "tool-1".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Command, text: "cargo check".into(), exit_code: None, outcome: None,
            }),
            ev(5, AgentEvent::Delta {
                turn_id: "t".into(), item_id: "step-35".into(),
                stream: DeltaStream::Message, text: "回答の後半".into(),
            }),
            ev(6, AgentEvent::Item {
                turn_id: "t".into(), item_id: "step-35".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: "回答の前半回答の後半".into(),
                exit_code: None, outcome: None,
            }),
        ];
        let session = session_from_events("h-1", None, &events);
        assert!(matches!(session.turns[0].items.as_slice(), [
            TurnItem::Reasoning { text: reasoning },
            TurnItem::AssistantMessage { text: first },
            TurnItem::Command { .. },
            TurnItem::AssistantMessage { text: second },
        ] if reasoning == "思考テキスト" && first == "回答の前半" && second == "回答の後半"));
    }

    #[test]
    fn assistant_message_stays_in_order_across_tools_and_steered_user_messages() {
        let native = "ses-agy";
        let delta = |text: &str| AgentEvent::Delta {
            turn_id: native.into(),
            item_id: "message".into(),
            stream: DeltaStream::Message,
            text: text.into(),
        };
        let item = |turn_id: &str, id: &str, kind, phase, text: &str| AgentEvent::Item {
            turn_id: turn_id.into(),
            item_id: id.into(),
            phase,
            kind,
            text: text.into(),
            exit_code: None,
            outcome: None,
        };
        let events = [
            ev(1, AgentEvent::Started { native_session_id: native.into(), model: "gemini".into() }),
            ev(2, AgentEvent::TurnStarted { turn_id: "turn-1".into() }),
            ev(3, item("turn-1", "prompt-1", ItemKind::UserMessage, ItemPhase::Completed, "最初の指示")),
            ev(4, delta("途中報告")),
            ev(5, item(native, "call-1", ItemKind::Command, ItemPhase::Started, "cargo test")),
            ev(6, item(native, "call-1", ItemKind::Command, ItemPhase::Completed, "cargo test")),
            ev(7, delta("調査完了")),
            ev(8, item("turn-1", "prompt-2", ItemKind::UserMessage, ItemPhase::Completed, "割り込み質問")),
            ev(9, item(native, "call-2", ItemKind::FileRead, ItemPhase::Completed, "hooks.json")),
            ev(10, delta("結論")),
        ];
        let session = session_from_events("h-1", None, &events);
        assert_eq!(session.turns.len(), 1);
        assert!(matches!(session.turns[0].items.as_slice(), [
            TurnItem::UserMessage { text: u1 },
            TurnItem::AssistantMessage { text: a1 },
            TurnItem::Command { .. },
            TurnItem::AssistantMessage { text: a2 },
            TurnItem::UserMessage { text: u2 },
            TurnItem::OtherTool { .. },
            TurnItem::AssistantMessage { text: a3 },
        ] if u1 == "最初の指示" && a1 == "途中報告" && a2 == "調査完了" && u2 == "割り込み質問" && a3 == "結論"));

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        for event in &events {
            append(&base, event).unwrap();
        }
        let mut history = History::new(&base, "h-1");
        history.refresh().unwrap();
        history.set_window(0..1).unwrap();
        let (replayed, _) = history.snapshot(None);
        assert_eq!(replayed.turns[0].items, session.turns[0].items);
    }

    #[test]
    fn assistant_message_final_item_strips_split_prefix_and_keeps_uninterrupted_chunks() {
        let delta = |text: &str| AgentEvent::Delta {
            turn_id: "t".into(),
            item_id: "msg".into(),
            stream: DeltaStream::Message,
            text: text.into(),
        };
        let item = |id: &str, kind, phase, text: &str| AgentEvent::Item {
            turn_id: "t".into(),
            item_id: id.into(),
            phase,
            kind,
            text: text.into(),
            exit_code: None,
            outcome: None,
        };
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, item("bg", ItemKind::Command, ItemPhase::Started, "cargo check")),
            ev(3, delta("前")),
            ev(4, item("bg", ItemKind::Command, ItemPhase::Completed, "cargo check")),
            ev(5, item("hook-1", ItemKind::Hook {
                event: "PreToolUse".into(),
                label: "check".into(),
                status: crate::agent::HookStatus::Succeeded,
                source: None,
                duration_ms: None,
            }, ItemPhase::Completed, "")),
            ev(6, item("plan", ItemKind::Plan, ItemPhase::Updated, "- [in_progress] 確認")),
            ev(7, AgentEvent::Subagent {
                id: "child-1".into(),
                title: Some("worker".into()),
                status: crate::subagents::Status::Running,
                summary: String::new(),
                started: true,
            }),
            ev(8, delta("半")),
            ev(9, item("cmd", ItemKind::Command, ItemPhase::Completed, "git status")),
            ev(10, delta("後半")),
            ev(11, item("msg", ItemKind::AgentMessage, ItemPhase::Completed, "前半後半")),
            ev(12, AgentEvent::TurnCompleted { turn_id: "t".into(), outcome: TurnOutcome::Completed }),
        ];
        let session = session_from_events("h-1", None, &events);
        assert!(matches!(session.turns[0].items.as_slice(), [
            TurnItem::Command { command: bg, .. },
            TurnItem::AssistantMessage { text: first },
            TurnItem::Hook(_),
            TurnItem::Plan { .. },
            TurnItem::ProviderSubagent(_),
            TurnItem::Command { command: cmd, .. },
            TurnItem::AssistantMessage { text: second },
        ] if bg == "cargo check" && first == "前半" && cmd == "git status" && second == "後半"));

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        for event in &events {
            append(&base, event).unwrap();
        }
        let mut history = History::new(&base, "h-1");
        history.refresh().unwrap();
        assert!(history.snapshot(None).1.contains_key(&0), "completed turn should be evicted before restore");
        history.set_window(0..1).unwrap();
        let (restored, stubs) = history.snapshot(None);
        assert!(stubs.is_empty());
        assert_eq!(restored.turns[0].items, session.turns[0].items);
    }

    #[test]
    fn output_image_splits_message_deltas_without_losing_stream_prefixes() {
        let image = || crate::conversation_image::ConversationImage {
            label: "shot.png".into(),
            source: crate::conversation_image::ImageSource::Base64("iVBORw0KGgo=".into()),
        };
        let delta = |text: &str| AgentEvent::Delta {
            turn_id: "t".into(),
            item_id: "msg".into(),
            stream: DeltaStream::Message,
            text: text.into(),
        };
        let output_image = || AgentEvent::OutputImages {
            turn_id: "t".into(),
            item_id: "msg".into(),
            images: vec![image()],
            tool: false,
        };
        let final_item = |text: &str| AgentEvent::Item {
            turn_id: "t".into(),
            item_id: "msg".into(),
            phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage,
            text: text.into(),
            exit_code: None,
            outcome: None,
        };

        let split_events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, delta("前半")),
            ev(3, output_image()),
            ev(4, delta("後半")),
            ev(5, final_item("前半後半")),
            ev(6, AgentEvent::TurnCompleted { turn_id: "t".into(), outcome: TurnOutcome::Completed }),
        ];
        let split = session_from_events("h-1", None, &split_events);
        assert!(matches!(split.turns[0].items.as_slice(), [
            TurnItem::AssistantMessage { text: first },
            TurnItem::OutputImages { tool: false, .. },
            TurnItem::AssistantMessage { text: second },
        ] if first == "前半" && second == "後半"));

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        for event in &split_events {
            append(&base, event).unwrap();
        }
        let mut history = History::new(&base, "h-1");
        history.refresh().unwrap();
        assert!(history.snapshot(None).1.contains_key(&0));
        history.set_window(0..1).unwrap();
        assert_eq!(
            history.snapshot(None).0.turns[0].items,
            replay(&base, "h-1").unwrap().turns[0].items
        );

        let trailing_image_events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t".into() }),
            ev(2, delta("前半")),
            ev(3, output_image()),
            ev(4, final_item("前半")),
        ];
        let trailing = session_from_events("h-2", None, &trailing_image_events);
        assert!(matches!(trailing.turns[0].items.as_slice(), [
            TurnItem::AssistantMessage { text: first },
            TurnItem::OutputImages { tool: false, .. },
        ] if first == "前半"));
    }

    #[test]
    fn real_agy_log_replays_progress_and_preserves_reasoning_after_completion() {
        let base = tempfile::tempdir().unwrap();
        let id = "h-22f4cab700000001";
        let path = log_path(base.path(), id).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, include_str!("../tests/fixtures/agy/progress.jsonl")).unwrap();
        let records = events::load(base.path(), id).unwrap();
        let last_running = records.partition_point(|record| record.seq <= 1511);
        let session = session_from_events(id, None, &records[..last_running]);
        assert_eq!(session.turns.len(), 1);
        let turn = &session.turns[0];
        assert_eq!(turn.status, TurnStatus::Running);
        assert!(matches!(turn.items.first(), Some(TurnItem::Reasoning { .. })));
        assert!(crate::tool_view::is_tool(&turn.items[1]));
        let reasoning = turn.items.iter().filter_map(|item| match item {
            TurnItem::Reasoning { text } => Some(text.as_str()),
            _ => None,
        }).collect::<Vec<_>>();
        assert!(reasoning.len() > 10);
        let expected = records[..last_running].iter().filter_map(|record| match &record.event {
            AgentEvent::Delta { stream: DeltaStream::Reasoning, text, .. } => Some(text.as_str()),
            _ => None,
        }).collect::<String>();
        assert_eq!(reasoning.concat(), expected);
        let messages = turn.items.iter().filter_map(|item| match item {
            TurnItem::AssistantMessage { text } => Some(text.as_str()),
            _ => None,
        }).collect::<Vec<_>>();
        assert!(messages.len() > 1);
        let expected_messages = records[..last_running].iter().filter_map(|record| match &record.event {
            AgentEvent::Delta { stream: DeltaStream::Message, text, .. } => Some(text.as_str()),
            _ => None,
        }).collect::<String>();
        assert_eq!(messages.concat(), expected_messages);
        assert_eq!(crate::tool_view::activity_counts(turn), (73, 106));
        assert_eq!(crate::tool_view::current_activity(turn, 0..turn.items.len()).unwrap().text, "oauth.rs を編集中");

        let completed = replay(base.path(), id).unwrap();
        assert_eq!(completed.turns.len(), 1);
        assert!(!completed.turns[0].status.is_active());
        assert!(completed.turns[0].completed_at.is_some());
        assert_eq!(completed.turns[0].items.first(), turn.items.first());
    }

    #[test]
    fn auto_compacted_notices_appear_in_the_last_turn() {
        let events = [
            AgentEvent::TurnStarted { turn_id: "first".into() },
            AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
            AgentEvent::TurnStarted { turn_id: "second".into() },
            AgentEvent::AutoCompacted { pre_tokens: Some(367_572), post_tokens: Some(25_957) },
            AgentEvent::AutoCompacted { pre_tokens: None, post_tokens: Some(8_000) },
        ].into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect::<Vec<_>>();
        let session = session_from_events("h-1", None, &events);
        assert!(session.turns[0].items.iter().all(|item| !matches!(item, TurnItem::Notice { .. })));
        let notices: Vec<_> = session.turns[1].items.iter().filter_map(|item| match item {
            TurnItem::Notice { text } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(notices, ["自動で圧縮しました（367.6k → 26.0kトークン）", "自動で圧縮しました"]);
    }

    #[test]
    fn questions_answered_notices_appear_in_the_last_turn() {
        use crate::agent::QuestionAnswer;
        let events = [
            AgentEvent::TurnStarted { turn_id: "first".into() },
            AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Completed },
            AgentEvent::TurnStarted { turn_id: "second".into() },
            AgentEvent::QuestionsAnswered { answers: vec![QuestionAnswer {
                question: "誰に任せますか？".into(), answer: "Codex Astra で代行".into(),
            }] },
            AgentEvent::QuestionsAnswered { answers: vec![
                QuestionAnswer { question: "形式は？".into(), answer: "表".into() },
                QuestionAnswer { question: "項目は？".into(), answer: "概要, 結論".into() },
            ] },
        ].into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect::<Vec<_>>();
        let session = session_from_events("h-1", None, &events);
        assert!(session.turns[0].items.iter().all(|item| !matches!(item, TurnItem::Notice { .. })));
        let notices: Vec<_> = session.turns[1].items.iter().filter_map(|item| match item {
            TurnItem::Notice { text } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(notices, [
            "質問に回答しました\n誰に任せますか？\n→ Codex Astra で代行",
            "質問に回答しました\n形式は？\n→ 表\n項目は？\n→ 概要, 結論",
        ]);
    }

    #[test]
    fn cache_compaction_stays_running_until_its_turn_ends() {
        let hook = |phase, status| AgentEvent::Item {
            turn_id: "compact".into(), item_id: "hook".into(), phase,
            kind: ItemKind::Hook { event: "SessionStart".into(), label: "SessionStart:compact".into(), status, source: None, duration_ms: None },
            text: String::new(), exit_code: None, outcome: None,
        };
        let events = [
            AgentEvent::TurnStarted { turn_id: "before".into() },
            AgentEvent::TurnCompleted { turn_id: "before".into(), outcome: TurnOutcome::Completed },
            AgentEvent::CacheCompactionStarted,
            AgentEvent::Status { status: crate::agent::RunStatus::Running },
            hook(ItemPhase::Started, crate::agent::HookStatus::Running),
            hook(ItemPhase::Completed, crate::agent::HookStatus::Succeeded),
            AgentEvent::TurnStarted { turn_id: "compact".into() },
            AgentEvent::TurnCompleted { turn_id: "compact".into(), outcome: TurnOutcome::Completed },
        ].into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect::<Vec<_>>();
        let started = events[2].at_ms;
        for end in 3..events.len() {
            let session = session_from_events("h-1", None, &events[..end]);
            assert_eq!(session.compacting_since, Some(started), "after {end} events");
            assert_eq!(session.turns[0].status, TurnStatus::Completed);
            assert!(crate::tool_view::compaction_running(session.compacting_since, &session.turns[0], 0));
        }
        let done = session_from_events("h-1", None, &events);
        assert_eq!(done.compacting_since, None);
        assert!(!crate::tool_view::compaction_running(done.compacting_since, &done.turns[0], 0));

        let mut stopped = session_from_events("h-1", None, &events[..4]);
        finish_status(|| Ok(None), &mut stopped, None);
        assert_eq!(stopped.compacting_since, None);
        // Nothing is left for the process to settle, so the supervisor is not asked.
        finish_status(|| panic!("a settled thread asked the supervisor"), &mut stopped, None);
    }

    #[test]
    fn native_compaction_runs_until_it_ends_or_its_turn_is_interrupted() {
        let since = |events: Vec<AgentEvent>| {
            let events: Vec<_> = events.into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect();
            (session_from_events("h-1", None, &events).compacting_since, events[1].at_ms)
        };
        let start = || vec![AgentEvent::TurnStarted { turn_id: "turn".into() }, AgentEvent::Compacting { active: true }];
        let then = |event| start().into_iter().chain([event]).collect::<Vec<_>>();

        let (running, started) = since(start());
        assert_eq!(running, Some(started));
        assert_eq!(since(then(AgentEvent::Status { status: crate::agent::RunStatus::Running })).0, Some(started));
        assert_eq!(since(then(AgentEvent::Compacting { active: false })).0, None);
        assert_eq!(since(then(AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Interrupted })).0, None);

        let before_send = [AgentEvent::CacheCompactionStarted, AgentEvent::Compacting { active: true }, AgentEvent::Compacting { active: false }];
        let events: Vec<_> = before_send.into_iter().enumerate().map(|(index, event)| ev(index as u64 + 1, event)).collect();
        assert_eq!(session_from_events("h-1", None, &events).compacting_since, Some(events[0].at_ms));
    }

    #[test]
    fn acp_output_uses_the_started_turn_and_unfinished_turns_expire() {
        let native = "ses_open";
        let turn_id = "turn-1";
        let mut events = vec![
            ev(1, AgentEvent::Started { native_session_id: native.into(), model: "m".into() }),
            ev(2, AgentEvent::TurnStarted { turn_id: turn_id.into() }),
            ev(3, AgentEvent::Delta {
                turn_id: native.into(), item_id: "message".into(),
                stream: DeltaStream::Message, text: "結果".into(),
            }),
        ];
        let mut open = session_from_events("h-1", None, &events);
        let last = events[2].at_ms;
        let deadline = last + crate::scan::RUNNING_MS as u64;
        assert_eq!(refresh_running(&mut open, deadline - 1), Some(Duration::from_millis(1)));
        assert_eq!(open.turns[0].status, TurnStatus::Running);
        assert_eq!(refresh_running(&mut open, deadline), None);
        assert_eq!(open.turns[0].status, TurnStatus::Interrupted);

        events.push(ev(4, AgentEvent::TurnCompleted {
            turn_id: turn_id.into(), outcome: TurnOutcome::Completed,
        }));
        events.push(ev(5, AgentEvent::Exited { code: Some(0) }));
        let completed = session_from_events("h-1", None, &events);
        assert_eq!(completed.turns.len(), 1);
        assert_eq!(completed.turns[0].status, TurnStatus::Completed);
        assert!(matches!(&completed.turns[0].items[..], [TurnItem::AssistantMessage { text }] if text == "結果"));
    }

    #[test]
    fn process_exit_retains_partial_assistant_text_as_interrupted() {
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t1".into() }),
            ev(2, AgentEvent::Delta {
                turn_id: "t1".into(), item_id: "answer".into(),
                stream: DeltaStream::Message, text: "`".into(),
            }),
            ev(3, AgentEvent::Error { message: "process exited".into(), fatal: true }),
            ev(4, AgentEvent::Exited { code: Some(1) }),
        ];
        let session = session_from_events("h-1", None, &events);
        assert_eq!(session.turns[0].status, TurnStatus::Interrupted);
        assert!(matches!(&session.turns[0].items[0], TurnItem::AssistantMessage { text } if text == "`"));
        let without_exit = session_from_events("h-1", None, &events[..3]);
        assert!(matches!(without_exit.turns[0].status, TurnStatus::Failed(_)));
    }

    #[test]
    fn resumed_process_does_not_reopen_an_abandoned_approval() {
        let started = || AgentEvent::Started { native_session_id: "native".into(), model: "m".into() };
        let turn = || AgentEvent::TurnStarted { turn_id: "turn-1".into() };
        let session = session_from_events("h-1", None, &[
            ev(1, started()),
            ev(2, turn()),
            ev(3, AgentEvent::Approval { request: crate::agent::ApprovalRequest {
                id: "pending".into(),
                turn_id: "turn-1".into(),
                item_id: None,
                kind: AgentApprovalKind::Other { summary: "tool".into() },
                detail: None, reason: None, diff: None,
            }}),
            ev(4, started()),
            ev(5, turn()),
            ev(6, AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome: TurnOutcome::Completed }),
        ]);
        assert!(session.pending_approvals.is_empty());
        assert_eq!(session.turns[0].status, TurnStatus::Interrupted);
        assert_eq!(session.turns[1].status, TurnStatus::Completed);
    }

    #[test]
    fn dead_owned_thread_releases_approval_even_without_exit() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "turn".into() }),
            ev(2, AgentEvent::Approval {
                request: crate::agent::ApprovalRequest {
                    id: "call".into(),
                    turn_id: "turn".into(),
                    item_id: None,
                    kind: AgentApprovalKind::Other { summary: "確認".into() },
                    detail: None, reason: None, diff: None,
                },
            }),
        ];
        let id = &events[0].thread_id.0;
        append(&base, &events[0]).unwrap();
        assert_eq!(replay(&base, id).unwrap().turns[0].status, TurnStatus::Interrupted);
        append(&base, &events[1]).unwrap();
        let live = session_from_events(id, None, &events);
        assert_eq!(live.turns[0].status, TurnStatus::WaitingApproval);
        assert_eq!(live.pending_approvals.len(), 1);

        let mut unavailable = live.clone();
        unavailable.compacting_since = Some(events[0].at_ms);
        let before = unavailable.clone();
        finish_status(|| Err(crate::agent::AgentError::SupervisorUnavailable {
            message: "応答なし".into(),
        }), &mut unavailable, None);
        assert_eq!(unavailable, before);

        let dead = replay(&base, id).unwrap();
        assert!(dead.pending_approvals.is_empty());
        assert_eq!(dead.turns[0].status, TurnStatus::Interrupted);
        let mut scanned = live;
        scanned.turns.push(scanned.turns[0].clone());
        let merged = merge_sessions(vec![scanned], vec![dead]).pop().unwrap();
        assert!(merged.pending_approvals.is_empty());
        assert_eq!(merged.turns.last().unwrap().status, TurnStatus::Interrupted);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn copied_windows_claude_log_recovers_title_and_merges_legacy_deltas_then_reverts() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().to_path_buf();
        let raw = include_str!("../tests/fixtures/claude/windows-owned-stream.jsonl");
        let first: ThreadEvent = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        let AgentEvent::Started { native_session_id, .. } = &first.event else { panic!() };
        let id = &first.thread_id.0;
        fs::create_dir_all(events_dir(&home)).unwrap();
        fs::write(log_path(&home, id).unwrap(), raw).unwrap();
        save_meta(&home, &ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: id.clone(), agent: "claude".into(), cwd: Some("/tmp/hs-flow".into()),
            location: Some(Location::Native), title: None, native_session_id: Some(native_session_id.clone()),
            model: None, parent: None,
        }).unwrap();
        let native = home.join(".claude/projects/-tmp-hs-flow");
        fs::create_dir_all(&native).unwrap();
        fs::write(native.join(format!("{native_session_id}.jsonl")),
            include_str!("../tests/fixtures/claude/windows-owned-user.jsonl")).unwrap();

        let session = replay(&home, id).unwrap();
        let mut history = History::new(&home, id);
        history.refresh().unwrap();
        let hits = history.search_archived(crate::search::Query::parse("ほかには何もしないで")).unwrap();
        assert_eq!(hits.iter().map(|hit| (hit.turn, hit.item)).collect::<Vec<_>>(), [(0, 0)]);
        history.set_window(0..0).unwrap();
        assert_eq!(history.snapshot(None).0, session);
        assert_eq!(session.title.as_deref(), Some("このフォルダで echo claude-ok > claude.txt を実行して。ほかには何もしないで。"));
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        let assistant: Vec<_> = session.turns[0].items.iter().filter_map(|item| match item {
            TurnItem::AssistantMessage { text } => Some(text.as_str()), _ => None,
        }).collect();
        assert_eq!(assistant, ["`/tmp/hs-flow` で `echo claude-ok > claude.txt` を実行しました。コマンドはエラーなく終了しています。ほかの操作はしていません。"]);
        let ids = turn_ids(&home, id);
        assert_eq!(ids.len(), 1);
        let new_id = "fbd1b362-8467-4cd7-8afb-93bd6d56555f";
        persist(&home, &ThreadEvent {
            thread_id: first.thread_id.clone(), seq: 35, at_ms: first.at_ms,
            event: AgentEvent::TurnReverted { before_turn_id: ids[0].clone(), native_session_id: Some(new_id.into()) },
        }, None).unwrap();
        let rewound = replay(&home, id).unwrap();
        assert!(history.refresh().unwrap());
        assert_eq!(history.snapshot(None).0, rewound);
        assert!(rewound.turns.is_empty());
        assert_eq!(rewound.id.0, new_id);
        assert!(turn_ids(&home, id).is_empty());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn saved_location_builds_a_wsl_resume_without_spawning() {
        use crate::agent::location::{build_launch, CommandSpec, HostOs};
        use crate::session::PermissionMode;

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let id = ThreadId("h-1".into());
        let place = Location::Wsl { distro: "Ubuntu".into() };
        persist(&base, &ev(1, AgentEvent::Started {
            native_session_id: "native".into(), model: "gpt-6.2-sol".into(),
        }), Some(&MetaHint {
            side_session: true,
            agent: "codex".into(), cwd: Some("/tmp/hs-flow".into()),
            location: Some(place.clone()), ..Default::default()
        })).unwrap();
        let session = replay(&base, &id.0).unwrap();
        assert_eq!(session.location, Some(place.clone()));
        let options = crate::agent::TurnOptions {
            service_tier: Some(crate::agent::CodexSpeed::Ultrafast), ..Default::default()
        };
        let (params, seq) = owned_start_params(
            &base, &id, &session, PermissionMode::Supervised, &options, true,
        ).unwrap();
        assert_eq!(params.service_tier, options.service_tier);
        assert!(params.side_session);
        assert_eq!(seq, 1);
        assert_eq!(params.resume_native_id.as_deref(), Some("native"));
        assert_wsl_launch(&params);
        let (restart, restart_seq, previous) = owned_restart_params(
            &base, &id, &session, PermissionMode::Supervised,
        ).unwrap();
        assert_eq!(restart_seq, seq);
        assert!(restart.side_session);
        assert_eq!(previous.as_deref(), Some("native"));
        assert_eq!(restart.resume_native_id, None);
        assert_wsl_launch(&restart);

        fn assert_wsl_launch(params: &crate::agent::StartParams) {
            let spec = build_launch(&params.location, &CommandSpec {
                program: "codex".into(), args: vec!["app-server".into()],
                cwd: Some(params.cwd.to_str().unwrap().into()), env: Vec::new(),
            }, HostOs::Windows).unwrap();
            assert_eq!(spec.program, "wsl.exe");
            assert_eq!(&spec.args[..4], ["-d", "Ubuntu", "--cd", "/tmp/hs-flow"]);
            assert!(spec.cwd.is_none());
        }
    }

    #[test]
    fn codex_replay_shows_the_latest_native_model_after_a_switch() {
        use std::io::Write;

        let home = tempfile::tempdir().unwrap();
        let base = home.path();
        let id = "h-1";
        let native = "01990000-0000-7000-8000-000000000001";
        let started = ev(1, AgentEvent::Started {
            native_session_id: native.into(), model: "gpt-6.2-sol".into(),
        });
        persist(base, &started, Some(&MetaHint {
            agent: "codex".into(), location: Some(Location::Native), ..Default::default()
        })).unwrap();
        let mut history = History::new(base, id);
        history.refresh().unwrap();
        assert_eq!(history.summary(None).model.model.as_deref(), Some("gpt-6.2-sol"));

        let dir = base.join(".codex/sessions").join(crate::sys::local_date(started.at_ms).replace('-', "/"));
        fs::create_dir_all(&dir).unwrap();
        let mut rollout = fs::File::create(dir.join(format!("rollout-test-{native}.jsonl"))).unwrap();
        writeln!(rollout, r#"{{"type":"turn_context","payload":{{"model":"gpt-6.2-sol"}}}}"#).unwrap();
        writeln!(rollout, r#"{{"type":"turn_context","payload":{{"model":"gpt-6.3-astra"}}}}"#).unwrap();
        assert_eq!(history.summary(None).model.model.as_deref(), Some("gpt-6.3-astra"));

        writeln!(rollout, r#"{{"type":"token_usage_record","payload":{{"model":"gpt-6.2-sol"}}}}"#).unwrap();
        writeln!(rollout, r#"{{"type":"response_item","payload":{{"output":"{}","model":"unrelated"}}}}"#,
            "x".repeat(40_000)).unwrap();
        assert_eq!(history.summary(None).model.model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(history.snapshot(None).0.model.model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(replay(base, id).unwrap().model.model.as_deref(), Some("gpt-6.2-sol"));
    }

    #[test]
    fn legacy_codex_location_uses_native_session_id() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let id = "h-1";
        let events = [ev(1, AgentEvent::Started {
            native_session_id: "native-id".into(), model: "gpt-6.2-sol".into(),
        })];
        let meta = ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: id.into(), agent: "codex".into(), cwd: Some("/tmp/hs-flow".into()),
            location: None, title: None, native_session_id: None, model: None, parent: None,
        };
        let mut restored = session_from_events(id, Some(&meta), &events);
        assert!(needs_legacy_codex_location(&restored, id));
        let ubuntu = base.join("ubuntu");
        let debian = base.join("debian");
        for (root, name) in [(&ubuntu, "native-id"), (&debian, "other-id")] {
            let path = root.join("2026/11/28");
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join(format!("rollout-2026-11-28T18-07-53-{name}.jsonl")), "").unwrap();
        }
        restore_legacy_codex_location(&mut restored, [
            (Location::Wsl { distro: "Debian".into() }, debian),
            (Location::Wsl { distro: "Ubuntu".into() }, ubuntu),
        ]);
        assert_eq!(restored.location, Some(Location::Wsl { distro: "Ubuntu".into() }));
    }

    #[test]
    #[ignore = "requires an isolated copy of the Windows event log and its Codex session path"]
    fn replay_reported_windows_thread() {
        use crate::agent::location::{build_launch, CommandSpec, HostOs};
        let base = PathBuf::from(std::env::var_os("HISYOCODE_REPLAY_FIXTURE_HOME").unwrap());
        let codex_sessions = PathBuf::from(std::env::var_os("HISYOCODE_REPLAY_CODEX_SESSIONS").unwrap());
        let id = ThreadId("h-2169385800000001".into());
        let mut session = replay(&base, &id.0).unwrap();
        assert!(needs_legacy_codex_location(&session, &id.0));
        restore_legacy_codex_location(&mut session, [(Location::Wsl { distro: "Ubuntu".into() }, codex_sessions)]);
        assert_eq!(session.turns.last().unwrap().status, TurnStatus::Interrupted);
        assert!(session.pending_approvals.is_empty());
        let (params, seq) = owned_start_params(
            &base, &id, &session, crate::session::PermissionMode::Supervised, &Default::default(), true,
        ).unwrap();
        assert_eq!(seq, 22);
        assert!(params.resume_native_id.is_some());
        let spec = build_launch(&params.location, &CommandSpec {
            program: "codex".into(), args: vec!["app-server".into()],
            cwd: Some(params.cwd.to_str().unwrap().into()), env: Vec::new(),
        }, HostOs::Windows).unwrap();
        assert_eq!(spec.program, "wsl.exe");
        assert_eq!(&spec.args[..4], ["-d", "Ubuntu", "--cd", "/tmp/hs-flow"]);
        assert!(spec.cwd.is_none());
        println!("status=Interrupted (完了) pending=0 seq={seq} program={} argv={:?}", spec.program, &spec.args[..4]);
    }

    #[test]
    fn thread_id_is_found_from_the_provider_session_id() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let started = |thread: &str, native: &str| ThreadEvent {
            thread_id: ThreadId(thread.into()),
            seq: 1,
            at_ms: 1000,
            event: AgentEvent::Started {
                native_session_id: native.into(),
                model: "m".into(),
            },
        };
        // メタ無し: 先頭の Started で引ける。
        append(&base, &started("h-a", "native-a")).unwrap();
        // メタ有り: メタで引ける。
        append(&base, &started("h-b", "native-b")).unwrap();
        save_meta(
            &base,
            &ThreadMeta {
                side_session: false,
                account_profile: None,
                thread_id: "h-b".into(),
                agent: "codex".into(),
                cwd: None,
                location: None,
                title: Some("題".into()),
                native_session_id: Some("native-b".into()),
                model: None,
                parent: None,
            },
        )
        .unwrap();
        assert_eq!(thread_id_for(&base, "native-a").as_deref(), Some("h-a"));
        assert_eq!(thread_id_for(&base, "native-b").as_deref(), Some("h-b"));
        // hisyocode 側の id はそのまま。
        assert_eq!(thread_id_for(&base, "h-a").as_deref(), Some("h-a"));
        assert_eq!(thread_id_for(&base, "nothing"), None);
        assert_eq!(thread_id_for(&base, ""), None);
        let session = replay_any(&base, "native-b").expect("replayed");
        assert_eq!(session.id.0, "native-b");
        assert_eq!(session.title.as_deref(), Some("題"));
        assert!(replay_any(&base, "nothing").is_none());
    }

    use super::*;
    use crate::agent::{ApprovalDecision, ItemKind, ItemOutcome, ItemPhase, ThreadId};
    use std::path::{Path, PathBuf};

    #[test]
    fn goal_replay_updates_and_clears_the_session_and_header() {
        use crate::session::{GoalStatus, ThreadGoal};
        let goal = ThreadGoal {
            objective: "ship the recap".into(), status: GoalStatus::Paused,
            tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20,
        };
        let updated = ev(1, AgentEvent::GoalUpdated { goal: goal.clone() });
        let cleared = ev(2, AgentEvent::GoalCleared);
        let mut state = ReplayState::new("h-1", None);
        state.apply(&updated, None, None);
        assert_eq!(state.header().goal.as_ref(), Some(&goal));
        assert_eq!(session_from_events("h-1", None, &[updated.clone()]).goal, Some(goal));
        state.apply(&cleared, None, None);
        assert!(state.header().goal.is_none());
        assert!(session_from_events("h-1", None, &[updated, cleared]).goal.is_none());
    }

    fn ev(seq: u64, event: AgentEvent) -> ThreadEvent {
        ThreadEvent {
            thread_id: ThreadId("h-1".into()),
            seq,
            at_ms: 1000 + seq,
            event,
        }
    }

    #[test]
    fn codex_owned_images_follow_view_ids_across_windows_and_late_results() {
        use crate::conversation_image::{ConversationImage, ImageSource};
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let id = "h-1";
        let native = "01990000-0000-7000-8000-000000000001";
        persist(base, &ev(1, AgentEvent::Started {
            native_session_id: native.into(), model: "model".into(),
        }), Some(&MetaHint { agent: "codex".into(), ..Default::default() })).unwrap();
        let dir = base.join(".codex/sessions");
        fs::create_dir_all(&dir).unwrap();
        let mut log = fs::File::create(dir.join(format!("rollout-test-{native}.jsonl"))).unwrap();
        let mut seq = 1;
        let mut add = |event| {
            seq += 1;
            append_item(base, id, seq, event);
        };
        for i in 0..6 {
            let turn_id = format!("t{i}");
            add(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
            if i == 0 || i == 5 {
                add(AgentEvent::OutputImages {
                    turn_id: turn_id.clone(), item_id: format!("view-{i}"), tool: true,
                    images: vec![ConversationImage::reference("/missing/chart.png", "")],
                });
            }
            add(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
        }
        let mut record = |i, data: &str| {
            writeln!(log, r#"{{"type":"response_item","payload":{{"type":"custom_tool_call","name":"exec","call_id":"call-{i}"}}}}"#).unwrap();
            writeln!(log, r#"{{"type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"ImageView","id":"view-{i}","path":"file:///missing/chart.png"}}}}}}"#).unwrap();
            writeln!(log, r#"{{"type":"response_item","payload":{{"type":"custom_tool_call_output","call_id":"call-{i}","output":[{{"type":"input_image","image_url":"data:image/png;base64,{data}"}}]}}}}"#).unwrap();
        };
        record(0, "YWJj");
        let mut history = History::new(base, id);
        history.refresh().unwrap();
        let sources = |session: Session| session.turns.into_iter().flat_map(|turn| turn.items)
            .filter_map(|item| match item {
                TurnItem::OutputImages { images, .. } => Some(images[0].source.clone()),
                _ => None,
            }).collect::<Vec<_>>();
        let first = ImageSource::Base64("YWJj".into());
        let last = ImageSource::Base64("ZGVm".into());
        history.set_window(0..1).unwrap();
        assert_eq!(sources(history.snapshot(None).0), [first.clone(), ImageSource::Reference("/missing/chart.png".into())]);
        record(5, "ZGVm");
        history.set_window(5..6).unwrap();
        assert_eq!(sources(history.snapshot(None).0), [last.clone()]);
        assert_eq!(sources(history.snapshot_page(None, 6).unwrap().0), [first.clone(), last.clone()]);
        history.set_window(0..1).unwrap();
        assert_eq!(sources(history.snapshot(None).0), [first.clone(), last.clone()]);
        assert_eq!(sources(replay(base, id).unwrap()), [first, last]);
    }

    #[test]
    fn old_claude_open_command_is_visible_after_windowed_history_restore() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let images_dir = tempfile::tempdir().unwrap();
        let id = "h-open-images";
        let meta = ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: id.into(),
            agent: "claude".into(),
            cwd: Some("/tmp".into()),
            location: Some(Location::Native),
            title: None,
            native_session_id: Some("claude-open-images".into()),
            model: None,
            parent: None,
        };
        save_meta(&base, &meta).unwrap();
        let mut seq = 0;
        let mut add = |event| {
            seq += 1;
            append_item(&base, id, seq, event);
        };
        add(AgentEvent::Started { native_session_id: "claude-open-images".into(), model: "claude".into() });
        for turn in 0..5 {
            let turn_id = format!("claude-{turn}");
            add(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
            add(AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: format!("user-{turn}"), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: "画像を作る".into(), exit_code: None, outcome: None,
            });
            if turn == 0 {
                let command = format!(
                    "D={} && cd $D && python3 -c 'subprocess.run(...)' && open gen-C-3.png motion-C-3.gif && ls -l gen-C-3.png motion-C-3.gif",
                    images_dir.path().display(),
                );
                add(AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: "toolu-open".into(), phase: ItemPhase::Started,
                    kind: ItemKind::Command, text: command, exit_code: None, outcome: None,
                });
                add(AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: "toolu-open".into(), phase: ItemPhase::Completed,
                    kind: ItemKind::Other { name: "tool_result".into() },
                    text: "gen-C-3.png\nmotion-C-3.gif".into(), exit_code: None, outcome: None,
                });
                add(AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: "toolu-failed".into(), phase: ItemPhase::Started,
                    kind: ItemKind::Command, text: "open failed.png".into(), exit_code: None, outcome: None,
                });
                add(AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: "toolu-failed".into(), phase: ItemPhase::Completed,
                    kind: ItemKind::Other { name: "tool_result".into() }, text: "failed".into(),
                    exit_code: None, outcome: Some(ItemOutcome::Failed),
                });
            }
            add(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
        }

        let mut history = History::new(&base, id);
        history.refresh().unwrap();
        history.set_window(0..1).unwrap();
        let session = history.snapshot(None).0;
        let outputs: Vec<_> = session.turns[0].items.iter().filter_map(|item| match item {
            TurnItem::OutputImages { images, tool: true } => Some(images),
            _ => None,
        }).flatten().map(|image| image.filename()).collect();
        assert_eq!(outputs, ["gen-C-3.png", "motion-C-3.gif"]);
        let _ = fs::remove_dir_all(base);
    }

    /// Claude が作業中のターンに取り込んだ追送は、同じターンの中で返信より前に並び、
    /// 画面の送信中の表示（send id）と結び付く。
    #[test]
    fn a_follow_up_taken_into_a_running_claude_turn_stays_before_its_answer() {
        let meta = ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "h-1".into(), agent: "claude".into(), cwd: Some("/tmp/hs-follow".into()),
            location: Some(Location::Native), title: None, native_session_id: Some("s-1".into()),
            model: None, parent: None,
        };
        let item = |id: &str, kind: ItemKind, text: &str| AgentEvent::Item {
            turn_id: "claude-1".into(), item_id: id.into(), phase: ItemPhase::Completed,
            kind, text: text.into(), exit_code: None, outcome: None,
        };
        let send = "4f7c2d0e-5b8a-4c1e-9d2f-3a6b7c8d9e0f";
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "claude-1".into() }),
            ev(2, item("claude-1-user", ItemKind::UserMessage, "first")),
            ev(3, item("msg_a1", ItemKind::AgentMessage, "working")),
            ev(4, item(&format!("{}{send}", crate::agent::SEND_ITEM_PREFIX), ItemKind::UserMessage, "follow-up")),
            ev(5, item("msg_a2", ItemKind::AgentMessage, "answer")),
            ev(6, AgentEvent::TurnCompleted { turn_id: "claude-1".into(), outcome: crate::agent::TurnOutcome::Completed }),
        ];
        let session = session_from_events("h-1", Some(&meta), &events);
        assert_eq!(session.turns.len(), 1, "{:?}", session.turns);
        let texts: Vec<_> = session.turns[0].items.iter().filter_map(|item| match item {
            TurnItem::UserMessage { text } => Some(format!("user:{text}")),
            TurnItem::AssistantMessage { text } => Some(format!("agent:{text}")),
            _ => None,
        }).collect();
        assert_eq!(texts, ["user:first", "agent:working", "user:follow-up", "agent:answer"]);
        assert!(session.turns[0].user_message_sends.values().any(|id| id == send));
    }

    #[test]
    fn blocked_stop_hook_stays_between_claude_answers_in_the_same_turn() {
        let meta = ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "h-1".into(), agent: "claude".into(), cwd: Some("/tmp/hs-stop-hook".into()),
            location: Some(Location::Native), title: None, native_session_id: Some("s-1".into()),
            model: None, parent: None,
        };

        for hook_turn_id in ["", "claude-1"] {
            let item = |id: &str, kind: ItemKind, text: &str| AgentEvent::Item {
                turn_id: "claude-1".into(), item_id: id.into(), phase: ItemPhase::Completed,
                kind, text: text.into(), exit_code: None, outcome: None,
            };
            let hook = |turn_id: &str, phase, status, text: &str| AgentEvent::Item {
                turn_id: turn_id.into(), item_id: "claude-hook-1".into(), phase,
                kind: ItemKind::Hook {
                    event: "Stop".into(), label: "Stop".into(), status,
                    source: None, duration_ms: None,
                },
                text: text.into(), exit_code: Some(0), outcome: None,
            };
            let events = [
                ev(1, AgentEvent::TurnStarted { turn_id: "claude-1".into() }),
                ev(2, item("user-1", ItemKind::UserMessage, "依頼")),
                ev(3, item("answer-1", ItemKind::AgentMessage, "最初の返答")),
                ev(4, hook(hook_turn_id, ItemPhase::Started, crate::agent::HookStatus::Running, "")),
                ev(5, hook(hook_turn_id, ItemPhase::Completed, crate::agent::HookStatus::Blocked,
                    r#"{"decision":"block","reason":"続けてください"}"#)),
                ev(6, item("answer-2", ItemKind::AgentMessage, "次の返答")),
                ev(7, AgentEvent::TurnCompleted {
                    turn_id: "claude-1".into(), outcome: crate::agent::TurnOutcome::Completed,
                }),
            ];

            let session = session_from_events("h-1", Some(&meta), &events);
            assert_eq!(session.turns.len(), 1, "hook turn id: {hook_turn_id:?}");
            let turn = &session.turns[0];
            assert_eq!(turn.items.len(), 4, "hook turn id: {hook_turn_id:?}: {:?}", turn.items);
            assert!(matches!(&turn.items[1], TurnItem::AssistantMessage { text } if text == "最初の返答"));
            assert!(matches!(&turn.items[2], TurnItem::Hook(run)
                if run.status == crate::agent::HookStatus::Blocked
                    && run.output == r#"{"decision":"block","reason":"続けてください"}"#));
            assert!(matches!(&turn.items[3], TurnItem::AssistantMessage { text } if text == "次の返答"));
        }
    }

    #[test]
    fn blocked_stop_hook_separates_same_id_message_streams() {
        let meta = ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "h-1".into(), agent: "agy".into(), cwd: Some("/tmp/hs-stop-hook".into()),
            location: Some(Location::Native), title: None, native_session_id: Some("s-1".into()),
            model: None, parent: None,
        };
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "agy-1".into() }),
            ev(2, AgentEvent::Delta { turn_id: "agy-1".into(), item_id: "same-message".into(), stream: DeltaStream::Message, text: "最初".into() }),
            ev(3, AgentEvent::Item {
                turn_id: "agy-1".into(), item_id: "agy-stop-hook:step:2".into(), phase: ItemPhase::Completed,
                kind: ItemKind::Hook { event: "Stop".into(), label: "Stop".into(), status: crate::agent::HookStatus::Blocked,
                    source: None, duration_ms: None },
                text: "続けてください".into(), exit_code: None, outcome: None,
            }),
            ev(4, AgentEvent::Delta { turn_id: "agy-1".into(), item_id: "same-message".into(), stream: DeltaStream::Message, text: "次の回答".into() }),
            ev(5, AgentEvent::TurnCompleted { turn_id: "agy-1".into(), outcome: crate::agent::TurnOutcome::Completed }),
        ];
        let session = session_from_events("h-1", Some(&meta), &events);
        assert_eq!(session.turns.len(), 1);
        let items = &session.turns[0].items;
        assert_eq!(items.len(), 3, "{items:?}");
        assert!(matches!(&items[0], TurnItem::AssistantMessage { text } if text == "最初"));
        assert!(matches!(&items[1], TurnItem::Hook(run)
            if run.event == "Stop" && run.status == crate::agent::HookStatus::Blocked));
        assert!(matches!(&items[2], TurnItem::AssistantMessage { text } if text == "次の回答"));
    }

    #[test]
    fn blocked_stop_hook_stays_between_answers_in_a_claude_notification_turn() {
        let meta = ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "h-1".into(), agent: "claude".into(), cwd: Some("/tmp/hs-stop-hook".into()),
            location: Some(Location::Native), title: None, native_session_id: Some("s-1".into()),
            model: None, parent: None,
        };
        let item = |turn_id: &str, id: &str, phase, kind, text: &str| AgentEvent::Item {
            turn_id: turn_id.into(), item_id: id.into(), phase, kind, text: text.into(),
            exit_code: None, outcome: None,
        };
        let hook = |turn_id: &str, id: &str, event: &str, phase, status, text: &str| AgentEvent::Item {
            turn_id: turn_id.into(), item_id: id.into(), phase,
            kind: ItemKind::Hook {
                event: event.into(), label: event.into(), status, source: None, duration_ms: None,
            },
            text: text.into(), exit_code: Some(0), outcome: None,
        };
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "claude-prev".into() }),
            ev(2, item("claude-prev", "user-prev", ItemPhase::Completed, ItemKind::UserMessage, "前の依頼")),
            ev(3, item("claude-prev", "answer-prev", ItemPhase::Completed, ItemKind::AgentMessage, "前の返答")),
            ev(4, AgentEvent::TurnCompleted {
                turn_id: "claude-prev".into(), outcome: crate::agent::TurnOutcome::Completed,
            }),
            ev(5, AgentEvent::Subagent {
                id: "child-1".into(), title: Some("作業".into()),
                status: crate::subagents::Status::Completed, summary: "完了".into(), started: false,
            }),
            ev(6, hook("", "prompt-hook-1", "UserPromptSubmit", ItemPhase::Started,
                crate::agent::HookStatus::Running, "")),
            ev(7, hook("", "prompt-hook-1", "UserPromptSubmit", ItemPhase::Completed,
                crate::agent::HookStatus::Succeeded, "")),
            ev(8, item("s-1", "command-1", ItemPhase::Completed, ItemKind::Command, "cargo test")),
            ev(9, item("s-1", "answer-a", ItemPhase::Completed, ItemKind::AgentMessage, "通知への返答 A")),
            ev(10, hook("", "stop-hook-1", "Stop", ItemPhase::Started,
                crate::agent::HookStatus::Running, "")),
            ev(11, hook("", "stop-hook-1", "Stop", ItemPhase::Completed,
                crate::agent::HookStatus::Blocked, r#"{"decision":"block","reason":"続けてください"}"#)),
            ev(12, item("s-1", "answer-b", ItemPhase::Completed, ItemKind::AgentMessage, "通知への返答 B")),
            ev(13, AgentEvent::TurnCompleted {
                turn_id: "550e8400-e29b-41d4-a716-446655440000".into(),
                outcome: crate::agent::TurnOutcome::Completed,
            }),
        ];

        let session = session_from_events("h-1", Some(&meta), &events);
        assert_eq!(session.turns.len(), 2, "{:?}", session.turns);
        let items = &session.turns[1].items;
        let answer_a = items.iter().position(|item| matches!(item,
            TurnItem::AssistantMessage { text } if text == "通知への返答 A"));
        let blocked_stop = items.iter().position(|item| matches!(item,
            TurnItem::Hook(run) if run.event == "Stop" && run.status == crate::agent::HookStatus::Blocked));
        let answer_b = items.iter().position(|item| matches!(item,
            TurnItem::AssistantMessage { text } if text == "通知への返答 B"));
        assert!(matches!((answer_a, blocked_stop, answer_b),
            (Some(a), Some(hook), Some(b)) if a < hook && hook < b), "{:?}", items);
    }

    #[test]
    fn file_change_output_delta_preserves_the_file_change_item() {
        let file_change = |phase| AgentEvent::Item {
            turn_id: "t1".into(),
            item_id: "fc-1".into(),
            phase,
            kind: ItemKind::FileChange,
            text: "a.txt".into(),
            exit_code: None,
            outcome: None,
        };
        let events = [
            ev(1, file_change(ItemPhase::Started)),
            ev(2, AgentEvent::Delta {
                turn_id: "t1".into(),
                item_id: "fc-1".into(),
                stream: DeltaStream::CommandOutput,
                text: "applied".into(),
            }),
            ev(3, file_change(ItemPhase::Completed)),
        ];

        let session = session_from_events("h-1", None, &events);
        let turn = &session.turns[0];
        assert!(matches!(turn.items.as_slice(), [TurnItem::FileChange { path, .. }] if path == "a.txt"),
            "{:?}", turn.items);
        assert!(turn.tool_updates[&0].finished);
    }

    #[test]
    fn replays_attachment_and_each_changed_path_and_updates_the_same_subagent() {
        use crate::subagents::Status::{Completed, Running};
        use crate::thread_details::{artifacts, ArtifactSource};
        let files = AgentEvent::Item {
            turn_id: "one".into(), item_id: "patch".into(), phase: ItemPhase::Completed,
            kind: ItemKind::FileChange, text: "a.txt\nb.txt".into(), exit_code: None, outcome: None,
        };
        let subagent = |status, started: bool, summary: &str| AgentEvent::Subagent {
            id: "child".into(), title: started.then(|| "Inspect".to_owned()),
            status, summary: summary.into(), started,
        };
        let events = [
            ev(1, AgentEvent::Attachment { path: "/tmp/input.png".into() }),
            ev(2, AgentEvent::TurnStarted { turn_id: "one".into() }),
            ev(3, files),
            ev(4, subagent(Running, true, "Working")),
            ev(5, AgentEvent::TurnCompleted { turn_id: "one".into(), outcome: TurnOutcome::Completed }),
            ev(6, AgentEvent::TurnStarted { turn_id: "two".into() }),
            ev(7, subagent(Completed, false, "Review done")),
        ];
        let session = session_from_events("parent", None, &events);
        assert_eq!(artifacts(&session), BTreeMap::from([
            ("a.txt".into(), ArtifactSource::Change),
            ("b.txt".into(), ArtifactSource::Change),
            ("/tmp/input.png".into(), ArtifactSource::Attachment),
        ]));
        let reports: Vec<_> = crate::subagents::reports(&session).collect();
        assert_eq!(reports.len(), 1);
        let report = reports[0];
        assert_eq!((report.status, report.started_at, report.updated_at), (Completed, Some(1004), 1007));
        assert_eq!(report.title.as_deref(), Some("Inspect"));
        assert_eq!(report.summary, "Review done");
    }

    #[test]
    fn replays_context_and_sums_completed_turn_usage() {
        let events = vec![
            ev(1, AgentEvent::TurnStarted { turn_id: "one".into() }),
            ev(2, AgentEvent::Usage { usage: TokenUsage { input: 100, cached_input: 10, cache_write: 2, output: 5, reasoning: 1 } }),
            ev(3, AgentEvent::TurnCompleted { turn_id: "one".into(), outcome: crate::agent::TurnOutcome::Completed }),
            ev(4, AgentEvent::TurnStarted { turn_id: "two".into() }),
            ev(5, AgentEvent::Usage { usage: TokenUsage { input: 200, cached_input: 20, cache_write: 4, output: 10, reasoning: 2 } }),
            ev(6, AgentEvent::ContextWindow { context: crate::session::ContextWindow { used: 800, max: Some(1000), auto_compact_threshold: None } }),
        ];
        let session = session_from_events("h-1", None, &events);
        assert_eq!(session.usage.input, 300);
        assert_eq!(session.usage.cached_input, 30);
        assert_eq!(session.usage.output, 15);
        assert_eq!(session.context, Some(crate::session::ContextWindow { used: 800, max: Some(1000), auto_compact_threshold: None }));
    }

    #[test]
    fn compaction_replaces_stale_usage_and_keeps_a_same_time_provider_snapshot() {
        let report = |seq, used| {
            ev(seq, AgentEvent::ContextWindow {
                context: crate::session::ContextWindow {
                    used, max: Some(1000), auto_compact_threshold: None,
                },
            })
        };
        let usage = report(1, 800);
        let same_time = ev(1, AgentEvent::ContextCompacted { context: None });
        let cleared = ev(2, AgentEvent::ContextCompacted { context: None });
        let fresh = report(3, 200);
        let scanned = session_from_events("h-1", None, &[usage.clone(), same_time]);
        assert_eq!(scanned.context.as_ref().map(|context| context.used), Some(800));
        let owned = session_from_events("h-1", None, &[usage.clone(), cleared.clone()]);
        assert!(merge_sessions(vec![scanned], vec![owned])[0].context.is_none());
        let updated = session_from_events("h-1", None, &[usage, cleared, fresh]);
        assert_eq!(updated.context.unwrap().used, 200);
    }

    #[test]
    fn rebuilds_messages_tools_approvals_and_survives_restart() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let meta = ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "h-1".into(),
            agent: "codex".into(),
            cwd: Some("/tmp/proj".into()),
            location: None,
            title: Some("作業".into()),
            native_session_id: Some("h-1".into()),
            model: Some("demo".into()),
            parent: None,
        };
        save_meta(&base, &meta).unwrap();
        append(
            &base,
            &ev(
                1,
                AgentEvent::Started {
                    native_session_id: "h-1".into(),
                    model: "demo".into(),
                },
            ),
        )
        .unwrap();
        append(&base, &ev(2, AgentEvent::TurnStarted { turn_id: "t1".into() })).unwrap();
        append(
            &base,
            &ev(
                3,
                AgentEvent::Item {
                    turn_id: "t1".into(),
                    item_id: "u1".into(),
                    phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage,
                    text: "直して".into(),
                    exit_code: None,
                    outcome: None,
                },
            ),
        )
        .unwrap();
        append(
            &base,
            &ev(
                4,
                AgentEvent::Item {
                    turn_id: "t1".into(),
                    item_id: "c1".into(),
                    phase: ItemPhase::Started,
                    kind: ItemKind::Command,
                    text: "ls".into(),
                    exit_code: None,
                    outcome: None,
                },
            ),
        )
        .unwrap();
        append(
            &base,
            &ev(
                5,
                AgentEvent::Delta {
                    turn_id: "t1".into(),
                    item_id: "c1".into(),
                    stream: DeltaStream::CommandOutput,
                    text: "a.rs\n".into(),
                },
            ),
        )
        .unwrap();
        append(
            &base,
            &ev(
                6,
                AgentEvent::Approval {
                    request: crate::agent::ApprovalRequest {
                        id: "ap-1".into(),
                        turn_id: "t1".into(),
                        item_id: None,
                        kind: AgentApprovalKind::Command {
                            command: "ls".into(),
                            cwd: "/tmp/proj".into(),
                        },
                        detail: Some("ls".into()), reason: None, diff: None,
                    },
                },
            ),
        )
        .unwrap();
        append(
            &base,
            &ev(
                7,
                AgentEvent::ApprovalResolved {
                    approval_id: "ap-1".into(),
                    decision: None,
                },
            ),
        )
        .unwrap();
        append(
            &base,
            &ev(
                8,
                AgentEvent::Item {
                    turn_id: "t1".into(),
                    item_id: "a1".into(),
                    phase: ItemPhase::Completed,
                    kind: ItemKind::AgentMessage,
                    text: "終わった".into(),
                    exit_code: None,
                    outcome: None,
                },
            ),
        )
        .unwrap();
        append(
            &base,
            &ev(
                9,
                AgentEvent::TurnCompleted {
                    turn_id: "t1".into(),
                    outcome: TurnOutcome::Completed,
                },
            ),
        )
        .unwrap();

        let session = replay(&base, "h-1").unwrap();
        assert_eq!(session.agent, AgentKind::Codex);
        assert_eq!(session.title.as_deref(), Some("作業"));
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
        assert_eq!(session.turns.len(), 1);
        assert!(session.pending_approvals.is_empty());
        let items = &session.turns[0].items;
        assert!(matches!(&items[0], TurnItem::UserMessage { text } if text == "直して"));
        match &items[1] {
            TurnItem::Command { command, output, exit_code, .. } => {
                assert_eq!(command, "ls");
                assert_eq!(output.as_deref(), Some("a.rs\n"));
                assert_eq!(*exit_code, None);
            }
            other => panic!("{other:?}"),
        }
        assert!(items.iter().any(|item| matches!(item, TurnItem::OtherTool { name } if name.contains("承認"))));
        assert!(matches!(items.last(), Some(TurnItem::AssistantMessage { text }) if text == "終わった"));
        assert_eq!(list_sessions(&base).len(), 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn list_sessions_resolves_delegate_parent_thread_to_native_session() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let parent = ThreadMeta { side_session: false, account_profile: None, thread_id: "h-parent".into(), agent: "codex".into(), cwd: None, location: None, title: None, native_session_id: Some("parent-native".into()), model: None, parent: None };
        let child = ThreadMeta { side_session: false, account_profile: None, thread_id: "h-child".into(), agent: "codex".into(), cwd: None, location: None, title: None, native_session_id: Some("child-native".into()), model: None, parent: Some("h-parent".into()) };
        save_meta(&base, &parent).unwrap(); save_meta(&base, &child).unwrap();
        append_item(&base, "h-parent", 1, AgentEvent::Started { native_session_id: "parent-native".into(), model: "m".into() });
        append_item(&base, "h-child", 1, AgentEvent::Started { native_session_id: "child-native".into(), model: "m".into() });
        let sessions = list_sessions(&base);
        let child_session = sessions.iter().find(|session| session.id.0 == "child-native").unwrap();
        assert_eq!(child_session.parent.as_ref().map(|id| id.0.as_str()), Some("parent-native"));
    }

    fn command_of(session: &Session) -> &TurnItem {
        session
            .turns
            .iter()
            .flat_map(|turn| &turn.items)
            .find(|item| matches!(item, TurnItem::Command { .. }))
            .expect("command")
    }

    fn append_item(base: &Path, thread: &str, seq: u64, event: AgentEvent) {
        append(
            base,
            &ThreadEvent {
                thread_id: ThreadId(thread.into()),
                seq,
                at_ms: 1000 + seq,
                event,
            },
        )
        .unwrap();
    }

    fn started(base: &Path, thread: &str) {
        append_item(
            base,
            thread,
            1,
            AgentEvent::Started {
                native_session_id: thread.into(),
                model: "m".into(),
            },
        );
        append_item(base, thread, 2, AgentEvent::TurnStarted { turn_id: "t1".into() });
    }

    fn command_item(
        phase: ItemPhase,
        exit_code: Option<i32>,
        outcome: Option<ItemOutcome>,
    ) -> AgentEvent {
        AgentEvent::Item {
            turn_id: "t1".into(),
            item_id: "c1".into(),
            phase,
            kind: ItemKind::Command,
            text: "ls".into(),
            exit_code,
            outcome,
        }
    }

    #[test]
    fn old_completed_command_is_unknown_not_exit_zero() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        // 古い履歴と同じ形（終了コードも outcome も無い）をそのまま読む。
        let raw = r#"{"threadId":"h-old","seq":1,"atMs":1001,"event":{"type":"started","native_session_id":"h-old","model":"m"}}
{"threadId":"h-old","seq":2,"atMs":1002,"event":{"type":"turn_started","turn_id":"t1"}}
{"threadId":"h-old","seq":3,"atMs":1003,"event":{"type":"item","turn_id":"t1","item_id":"c1","phase":"completed","kind":{"type":"command"},"text":"ls"}}
"#;
        let path = log_path(&base, "h-old").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, raw).unwrap();
        let session = replay(&base, "h-old").unwrap();
        match command_of(&session) {
            TurnItem::Command { command, exit_code, end, .. } => {
                assert_eq!(command, "ls");
                assert_eq!(*exit_code, None);
                assert_eq!(*end, CommandEnd::Finished);
                let view = crate::tool_view::command_view(command, *exit_code, &None, *end, false);
                assert!(!view.live);
                assert!(!view.summary.contains("exit 0"), "{}", view.summary);
            }
            other => panic!("{other:?}"),
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn new_command_events_keep_exit_code_rejection_and_failure() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        started(&base, "h-ok");
        append_item(&base, "h-ok", 3, command_item(ItemPhase::Completed, Some(0), None));
        match command_of(&replay(&base, "h-ok").unwrap()) {
            TurnItem::Command { exit_code, end, .. } => {
                assert_eq!(*exit_code, Some(0));
                assert_eq!(*end, CommandEnd::Finished);
                let view = crate::tool_view::command_view("ls", *exit_code, &None, *end, false);
                assert!(view.summary.contains("exit 0"));
            }
            other => panic!("{other:?}"),
        }

        started(&base, "h-fail");
        append_item(
            &base,
            "h-fail",
            3,
            command_item(ItemPhase::Completed, Some(1), Some(ItemOutcome::Failed)),
        );
        match command_of(&replay(&base, "h-fail").unwrap()) {
            TurnItem::Command { exit_code, end, .. } => {
                assert_eq!(*exit_code, Some(1));
                assert_eq!(*end, CommandEnd::Failed);
                let view = crate::tool_view::command_view("ls", *exit_code, &None, *end, false);
                assert!(view.summary.contains("失敗 (1)"), "{}", view.summary);
            }
            other => panic!("{other:?}"),
        }

        started(&base, "h-deny");
        append_item(&base, "h-deny", 3, command_item(ItemPhase::Started, None, None));
        append_item(
            &base,
            "h-deny",
            4,
            AgentEvent::Approval {
                request: crate::agent::ApprovalRequest {
                    id: "ap-1".into(),
                    turn_id: "t1".into(),
                    item_id: Some("c1".into()),
                    kind: AgentApprovalKind::Command {
                        command: "ls".into(),
                        cwd: "/tmp/x".into(),
                    },
                    detail: None, reason: None, diff: None,
                },
            },
        );
        append_item(
            &base,
            "h-deny",
            5,
            AgentEvent::ApprovalResolved {
                approval_id: "ap-1".into(),
                decision: Some(ApprovalDecision::Decline),
            },
        );
        append_item(&base, "h-deny", 6, command_item(ItemPhase::Completed, None, None));
        match command_of(&replay(&base, "h-deny").unwrap()) {
            TurnItem::Command { exit_code, end, .. } => {
                assert_eq!(*exit_code, None);
                assert_eq!(*end, CommandEnd::Rejected);
                let view = crate::tool_view::command_view("ls", *exit_code, &None, *end, false);
                assert!(view.summary.contains("拒否"));
                assert!(!view.summary.contains("exit 0"));
            }
            other => panic!("{other:?}"),
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn new_item_event_omits_absent_fields_and_old_json_still_reads() {
        let event = command_item(ItemPhase::Started, None, None);
        let json = serde_json::to_value(&event).unwrap();
        assert!(json.get("exit_code").is_none(), "{json}");
        assert!(json.get("outcome").is_none(), "{json}");
        let with = command_item(ItemPhase::Completed, Some(1), Some(ItemOutcome::Failed));
        let json = serde_json::to_value(&with).unwrap();
        assert_eq!(json.get("exit_code").and_then(|v| v.as_i64()), Some(1));
        assert_eq!(json.get("outcome").and_then(|v| v.as_str()), Some("failed"));
        let old: AgentEvent = serde_json::from_str(
            r#"{"type":"item","turn_id":"t","item_id":"c","phase":"completed","kind":{"type":"command"},"text":"ls"}"#,
        )
        .unwrap();
        let AgentEvent::Item { exit_code, outcome, text, .. } = old else {
            panic!("not item");
        };
        assert_eq!(text, "ls");
        assert_eq!(exit_code, None);
        assert_eq!(outcome, None);
    }

    #[test]
    fn merge_prefers_owned_turns() {
        let scanned = vec![Session {
            id: SessionId("h-1".into()),
            agent: AgentKind::Codex,
            title: Some("作業".into()),
            title_from_provider: false,
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
                provider: None,
            },
            turns: Vec::new(),
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input: 0,
                cached_input: 0,
                cache_write: 0,
                output: 0,
                reasoning: 0,
            },
            context: None,
            goal: None,
            context_updated_at: None,
            compacting_since: None,
            started_at: None,
            updated_at: None,
        }];
        let mut owned = scanned[0].clone();
        owned.turns.push(Turn {
            index: 0,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items: vec![TurnItem::UserMessage { text: "hi".into() }],
            usage: None,
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        let merged = merge_sessions(scanned, vec![owned]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].turns[0].items.len(), 1);
    }

    #[test]
    fn truncate_before_drops_later_turns() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        append(&base, &ev(1, AgentEvent::TurnStarted { turn_id: "t1".into() })).unwrap();
        append(
            &base,
            &ev(
                2,
                AgentEvent::Item {
                    turn_id: "t1".into(),
                    item_id: "u1".into(),
                    phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage,
                    text: "one".into(),
                    exit_code: None,
                    outcome: None,
                },
            ),
        )
        .unwrap();
        append(&base, &ev(3, AgentEvent::TurnStarted { turn_id: "t2".into() })).unwrap();
        append(
            &base,
            &ev(
                4,
                AgentEvent::Item {
                    turn_id: "t2".into(),
                    item_id: "u2".into(),
                    phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage,
                    text: "two".into(),
                    exit_code: None,
                    outcome: None,
                },
            ),
        )
        .unwrap();
        assert_eq!(turn_ids(&base, "h-1"), vec!["t1".to_string(), "t2".to_string()]);
        let dropped = truncate_before(&base, "h-1", "t2").unwrap();
        assert_eq!(dropped, 2);
        let session = replay(&base, "h-1").unwrap();
        assert_eq!(session.turns.len(), 1);
        assert!(matches!(
            &session.turns[0].items[0],
            TurnItem::UserMessage { text } if text == "one"
        ));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn approval_resolved_keeps_waiting_while_another_pending_and_plan_parses() {
        let req = |id: &str| crate::agent::ApprovalRequest {
            id: id.into(),
            turn_id: "t1".into(),
            item_id: None,
            kind: AgentApprovalKind::Command {
                command: "echo hi".into(),
                cwd: ".".into(),
            },
            detail: None, reason: None, diff: None,
        };
        let events = vec![
            ev(1, AgentEvent::TurnStarted { turn_id: "t1".into() }),
            ev(2, AgentEvent::Approval { request: req("a1") }),
            ev(3, AgentEvent::Approval { request: req("a2") }),
            ev(
                4,
                AgentEvent::Item {
                    turn_id: "t1".into(),
                    item_id: "plan-1".into(),
                    phase: ItemPhase::Completed,
                    kind: ItemKind::Plan,
                    text: "[completed] step one\n- [ ] step two".into(),
                    exit_code: None,
                    outcome: None,
                },
            ),
            ev(
                5,
                AgentEvent::ApprovalResolved {
                    approval_id: "a1".into(),
                    decision: Some(ApprovalDecision::Accept),
                },
            ),
            ev(
                6,
                AgentEvent::ApprovalResolved {
                    approval_id: "a2".into(),
                    decision: Some(ApprovalDecision::Accept),
                },
            ),
        ];

        let mid = session_from_events("h-1", None, &events[..5]);
        assert_eq!(mid.turns[0].status, TurnStatus::WaitingApproval);
        assert_eq!(mid.pending_approvals.len(), 1);

        let done = session_from_events("h-1", None, &events);
        assert_eq!(done.turns[0].status, TurnStatus::Running);
        assert!(done.pending_approvals.is_empty());

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        for event in &events {
            append(&base, event).unwrap();
        }
        let replayed = replay(&base, "h-1").unwrap();
        assert!(replayed.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::Plan { steps }
                if steps.len() == 2
                    && steps[0].status == crate::session::PlanStepStatus::Completed
                    && steps[1].status == crate::session::PlanStepStatus::Pending
        )));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn attachment_before_next_turn_starts_belongs_to_the_new_turn() {
        let events = [
            ev(1, AgentEvent::TurnStarted { turn_id: "t1".into() }),
            ev(
                2,
                AgentEvent::Item {
                    turn_id: "t1".into(),
                    item_id: "u1".into(),
                    phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage,
                    text: "最初の質問".into(),
                    exit_code: None,
                    outcome: None,
                },
            ),
            ev(
                3,
                AgentEvent::TurnCompleted {
                    turn_id: "t1".into(),
                    outcome: TurnOutcome::Completed,
                },
            ),
            ev(
                4,
                AgentEvent::Started {
                    native_session_id: "native".into(),
                    model: "m".into(),
                },
            ),
            ev(
                5,
                AgentEvent::Attachment {
                    path: "/tmp/next.png".into(),
                },
            ),
            ev(6, AgentEvent::TurnStarted { turn_id: "t2".into() }),
            ev(
                7,
                AgentEvent::Item {
                    turn_id: "t2".into(),
                    item_id: "u2".into(),
                    phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage,
                    text: "見て".into(),
                    exit_code: None,
                    outcome: None,
                },
            ),
            ev(
                8,
                AgentEvent::Attachment {
                    path: "/tmp/steer.png".into(),
                },
            ),
            ev(9, AgentEvent::TurnStarted { turn_id: "t3".into() }),
            ev(10, AgentEvent::TurnCompleted { turn_id: "t3".into(), outcome: TurnOutcome::Completed }),
            ev(11, AgentEvent::TurnStarted { turn_id: "t4".into() }),
            ev(12, AgentEvent::TurnCompleted { turn_id: "t4".into(), outcome: TurnOutcome::Completed }),
            ev(13, AgentEvent::TurnStarted { turn_id: "t5".into() }),
            ev(14, AgentEvent::TurnCompleted { turn_id: "t5".into(), outcome: TurnOutcome::Completed }),
            ev(15, AgentEvent::TurnStarted { turn_id: "t6".into() }),
            ev(16, AgentEvent::TurnCompleted { turn_id: "t6".into(), outcome: TurnOutcome::Completed }),
        ];

        let session = session_from_events("h-att", None, &events);
        assert_eq!(session.turns.len(), 6);
        assert!(!session.turns[0]
            .items
            .iter()
            .any(|item| matches!(item, TurnItem::Attachment { .. })));
        assert!(matches!(
            session.turns[1].items.as_slice(),
            [
                TurnItem::Attachment { path: first },
                TurnItem::UserMessage { text },
                TurnItem::Attachment { path: second },
            ] if first == Path::new("/tmp/next.png")
                && text == "見て"
                && second == Path::new("/tmp/steer.png")
        ));

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        for event in &events { append(&base, event).unwrap(); }
        let mut history = History::new(&base, "h-1");
        history.refresh().unwrap();
        assert_eq!(history.snapshot(None).0.turns.len(), 6);
        assert!(history.snapshot(None).0.turns[1].items.is_empty());
        history.set_window(1..2).unwrap();
        let restored = history.snapshot(None).0;
        assert_eq!(restored.turns[1].items, session.turns[1].items);
        assert_eq!(restored.turns[1].item_times, session.turns[1].item_times);
    }

    #[test]
    fn owned_start_params_matches_full_replay_across_deltas_started_reverts_and_corrupt_lines() {
        let base = tempfile::tempdir().unwrap();
        let thread_id = "h-owned-fast";
        save_meta(base.path(), &ThreadMeta {
            side_session: false,
            account_profile: Some("work".into()),
            thread_id: thread_id.into(),
            agent: "agy".into(),
            cwd: Some("/repo/app".into()),
            location: None,
            title: Some("高速再開".into()),
            native_session_id: Some("native-initial".into()),
            model: Some("model-meta".into()),
            parent: None,
        }).unwrap();
        let mut seq = 1u64;
        let mut push = |event| {
            append(base.path(), &ThreadEvent {
                thread_id: ThreadId(thread_id.into()),
                seq,
                at_ms: seq * 10,
                event,
            }).unwrap();
            seq += 1;
        };
        push(AgentEvent::Started { native_session_id: "native-1".into(), model: "model-1".into() });
        push(AgentEvent::TurnStarted { turn_id: "t1".into() });
        for i in 0..50 {
            push(AgentEvent::Delta {
                turn_id: "t1".into(),
                item_id: "msg".into(),
                stream: DeltaStream::Message,
                text: format!("chunk-{i} with \"started\" and \"seq\":999999 inside text"),
            });
        }
        push(AgentEvent::TurnReverted { before_turn_id: "t1".into(), native_session_id: Some("native-rev".into()) });
        push(AgentEvent::Started { native_session_id: "".into(), model: "model-2".into() });
        push(AgentEvent::Usage { usage: TokenUsage { input: 100, ..Default::default() } });

        let path = events::log_path(base.path(), thread_id).unwrap();
        let mut raw = std::fs::read_to_string(&path).unwrap();
        raw.push_str("{corrupt json line \"seq\": 99999999\n");
        // Write a line with different field ordering and whitespace for fallback parsing.
        raw.push_str(&format!(
            "  {{ \"event\": {{\"type\":\"title\",\"title\":\"hi\"}}, \"seq\" : {seq}, \"atMs\": 1, \"threadId\": \"{thread_id}\" }}\n"
        ));
        std::fs::write(&path, raw).unwrap();

        let history = events::load(base.path(), thread_id).unwrap();
        let meta = load_meta(base.path(), thread_id);
        let replayed = session_from_events(thread_id, meta.as_ref(), &history);
        let mut session_hint = replayed.clone();
        session_hint.id = SessionId(thread_id.into());
        let expected_seq = history.iter().map(|event| event.seq).max().unwrap_or(0);

        let (params, got_seq) = owned_start_params(
            base.path(),
            &ThreadId(thread_id.into()),
            &session_hint,
            crate::session::PermissionMode::Auto,
            &crate::agent::TurnOptions::default(),
            true,
        ).unwrap();
        assert_eq!(got_seq, expected_seq);
        assert_eq!(params.resume_native_id.as_deref(), Some("native-rev"));
        assert_eq!(params.model.as_deref(), Some("model-2"));
        assert_eq!(params.cwd, PathBuf::from("/repo/app"));
        assert_eq!(params.account_profile.as_deref(), Some("work"));
    }

    #[test]
    fn next_turn_number_matches_replay_with_deltas_cache_compaction_and_legacy_delta_first() {
        let base = tempfile::tempdir().unwrap();
        let thread_id = "h-next-turn-fast";
        save_meta(base.path(), &ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: thread_id.into(),
            agent: "claude".into(),
            cwd: None,
            location: None,
            title: None,
            native_session_id: Some("native-id".into()),
            model: None,
            parent: None,
        }).unwrap();
        let events = [
            AgentEvent::Delta {
                turn_id: "native-id".into(),
                item_id: "11111111-1111-1111-1111-111111111111".into(),
                stream: DeltaStream::Message,
                text: "legacy delta starts turn".into(),
            },
            AgentEvent::Delta {
                turn_id: "native-id".into(),
                item_id: "11111111-1111-1111-1111-111111111111".into(),
                stream: DeltaStream::Message,
                text: " second chunk".into(),
            },
            AgentEvent::TurnCompleted { turn_id: "legacy-done".into(), outcome: TurnOutcome::Completed },
            AgentEvent::CacheCompactionStarted,
            AgentEvent::Item {
                turn_id: "compact".into(),
                item_id: "u-compact".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage,
                text: "/compact".into(),
                exit_code: None,
                outcome: None,
            },
            AgentEvent::Status { status: crate::agent::RunStatus::Idle },
            AgentEvent::TurnStarted { turn_id: "t2".into() },
            AgentEvent::Delta {
                turn_id: "t2".into(),
                item_id: "msg_1".into(),
                stream: DeltaStream::Message,
                text: "a".into(),
            },
            AgentEvent::Delta {
                turn_id: "t2".into(),
                item_id: "msg_1".into(),
                stream: DeltaStream::Message,
                text: "b".into(),
            },
            AgentEvent::Usage { usage: TokenUsage { input: 50, ..Default::default() } },
            AgentEvent::Approval {
                request: crate::agent::ApprovalRequest {
                    id: "ap1".into(),
                    turn_id: "t2".into(),
                    item_id: None,
                    kind: crate::agent::ApprovalKind::Other { summary: "ok".into() },
                    detail: None,
                    reason: None,
                    diff: None,
                },
            },
            AgentEvent::ApprovalResolved { approval_id: "ap1".into(), decision: Some(ApprovalDecision::Accept) },
            AgentEvent::TurnStarted { turn_id: "t3".into() },
            AgentEvent::TurnReverted { before_turn_id: "t3".into(), native_session_id: None },
        ];
        for (index, event) in events.into_iter().enumerate() {
            append(base.path(), &ThreadEvent {
                thread_id: ThreadId(thread_id.into()),
                seq: index as u64 + 1,
                at_ms: index as u64 + 1,
                event,
            }).unwrap();
            let expected = replay_with_supervisor(base.path(), thread_id, None).unwrap().turns.len() as u32 + 1;
            assert_eq!(next_turn_number(base.path(), thread_id), Ok(expected));
        }
    }
}
