use super::*;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Summary {
    pub(super) key: String,
    pub(super) title: String,
    pub(super) provider: String,
    pub(super) cwd: Option<PathBuf>,
    pub(super) location: Location,
    pub(super) parent: Option<String>,
    pub(super) status: &'static str,
    pub(super) status_label: &'static str,
    pub(super) unread: bool,
    pub(super) pin: Option<u32>,
    pub(super) approval_count: usize,
    pub(super) notice: Option<String>,
    pub(super) updated_at: Option<u64>,
    pub(super) thread_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Project {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) cwd: Option<PathBuf>,
    pub(super) location: Location,
    pub(super) unread_count: usize,
    pub(super) threads: Vec<Summary>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PhoneLimit {
    pub(super) label: String,
    pub(super) remaining_percent: f32,
    pub(super) resets_at_ms: Option<u64>,
}

/// Add an identifier of the body, or replace a body the page already has with a short reply.
pub(crate) fn tag_body(body: &mut Value, known: Option<&str>) {
    use sha2::{Digest, Sha256};

    if !body.is_object() {
        return;
    }
    let mut etag = format!("{:x}", Sha256::digest(body.to_string()));
    etag.truncate(16);
    if known == Some(etag.as_str()) {
        *body = json!({ "unchanged": true, "etag": etag });
    } else {
        body["etag"] = etag.into();
    }
}

pub(super) fn phone_limits(home: &Path, supervisor: Option<&Supervisor>, row: &Summary, live: Option<&ThreadInfo>, account: Option<&str>, now: u64) -> Vec<PhoneLimit> {
    use hisyocode_core::agent::UsageState;
    let mut cache = hisyocode_core::usage::usage_history::LimitCache::load(home);
    if let Some(state) = live.and_then(|info| supervisor?.latest_thread_limit(&info.thread_id)) {
        cache.merge(None, &row.location, &row.provider, account, &state);
    }
    let windows = cache.local.into_iter().find_map(|limit| {
        if limit.provider.as_str() == row.provider && limit.account.as_deref() == account
            && match (&limit.location, &row.location) {
                (Location::Wsl { distro: left }, Location::Wsl { distro: right }) => left.eq_ignore_ascii_case(right),
                (left, right) => left == right,
            }
        {
            if let UsageState::Known { snapshot, .. } = limit.state {
                return Some(snapshot.windows);
            }
        }
        None
    }).unwrap_or_default();
    windows.into_iter().filter(|window| {
        window.used_percent.is_finite() && window.resets_at_ms.is_none_or(|reset| reset > now)
    }).map(|window| PhoneLimit {
        label: window.label,
        remaining_percent: 100.0 - window.used_percent.clamp(0.0, 100.0),
        resets_at_ms: window.resets_at_ms,
    }).collect()
}

pub(super) fn progress(session: &Session, row: &Summary, live: Option<&ThreadInfo>) -> Progress {
    let turn = session.turns.last();
    let (files, commands) = turn.map_or((0, 0), tool_view::activity_counts);
    Progress {
        phase: row.status,
        started_at_ms: turn.and_then(|turn| turn.started_at)
            .or_else(|| live.map(|info| info.started_at_ms))
            .or(session.started_at),
        approval_count: row.approval_count,
        commands,
        files,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Detail {
    pub(super) thread: Summary,
    pub(super) progress: Progress,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) sleeping: Option<String>,
    pub(super) limits: Vec<PhoneLimit>,
    pub(super) observed: Option<(u64, u64)>,
    pub(super) turns: Vec<PhoneTurn>,
    pub(super) approvals: Vec<Approval>,
    pub(super) total_turns: usize,
    pub(super) queue: Vec<QueueRow>,
    pub(super) supports_images: bool,
    pub(super) can_steer: bool,
    pub(super) can_send_now: bool,
    pub(super) can_send_during_turn: bool,
    pub(super) can_interrupt: bool,
    pub(super) can_send: bool,
    pub(super) prefer_steer: bool,
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
    pub(super) permission_mode: PermissionMode,
    pub(super) permissions: Vec<PermissionMode>,
    pub(super) permission_labels: BTreeMap<PermissionMode, &'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) archived: bool,
}

/// Items in one part of a turn.
pub(super) const PART_ITEMS: usize = 100;

/// A phone on a mobile network must receive a page well within its 3.5-second socket limit.
pub(super) const PAGE_BYTES: usize = 200_000;

/// Longer tool output keeps its beginning and end.
pub(super) const OUTPUT_BYTES: usize = 8_000;

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn clip_output(text: String) -> String {
    if text.len() <= OUTPUT_BYTES {
        return text;
    }
    let half = OUTPUT_BYTES / 2;
    let head = text.char_indices().map(|(at, _)| at).take_while(|&at| at <= half).last().unwrap_or(0);
    let tail = text.char_indices().map(|(at, _)| at).find(|&at| at >= text.len() - half).unwrap_or(text.len());
    format!("{}\n…\n{}", &text[..head], &text[tail..])
}

/// The newest parts before the cursor that fit in one page, in display order.
pub(super) fn page_turns(
    turns: &[hisyocode_core::session::Turn],
    before: Option<u64>,
    before_part: usize,
    web: bool,
    project: impl Fn(&hisyocode_core::session::Turn, usize) -> PhoneTurn,
) -> Vec<PhoneTurn> {
    let mut page: Vec<PhoneTurn> = Vec::new();
    let mut bytes = 0;
    let at_cursor = |row: &hisyocode_core::session::Turn| before_part > 0 && before == Some(u64::from(row.index));
    'turns: for row in turns.iter().rev()
        .filter(|row| before.is_none_or(|before| u64::from(row.index) < before) || at_cursor(row))
        .take(25)
    {
        let count = row.items.len().div_ceil(PART_ITEMS).max(1);
        let end = if at_cursor(row) { before_part.min(count) } else { count };
        for part in (0..end).rev() {
            let mut projected = project(row, part);
            let size = serde_json::to_vec(&projected).map_or(0, |json| json.len());
            if !page.is_empty() && bytes + size > PAGE_BYTES {
                break 'turns;
            }
            bytes += size;
            // The native apps read one entry per turn.
            match page.last_mut().filter(|last| !web && last.index == projected.index) {
                Some(last) => {
                    projected.items.append(&mut last.items);
                    projected.continues = last.continues;
                    *last = projected;
                }
                None => page.push(projected),
            }
        }
    }
    page.reverse();
    page
}

#[derive(Serialize)]
pub(super) struct PhoneTurn {
    pub(super) index: u32,
    // A long turn is sent in fixed parts so its boundaries stay put while it grows.
    #[serde(skip_serializing_if = "is_zero")]
    pub(super) part: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) continues: bool,
    pub(super) items: Vec<Item>,
    #[serde(rename = "startedAt", skip_serializing_if = "Option::is_none")]
    pub(super) started_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) activity: Option<tool_view::Activity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) elapsed: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) work_logs: BTreeMap<usize, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) work_log_times: BTreeMap<usize, WorkLogTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) commands: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkLogTime {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) elapsed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) started_at: Option<u64>,
}

#[derive(Serialize)]
pub(super) struct Item {
    pub(super) kind: &'static str,
    pub(super) text: String,
    pub(super) detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool: Option<tool_view::Activity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) arguments: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) images: Vec<PhoneImage>,
}

#[derive(Serialize)]
pub(super) struct PhoneImage {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) name: String,
}

#[derive(Serialize)]
pub(super) struct Approval {
    pub(super) id: String,
    pub(super) kind: String,
    pub(super) detail: String,
    pub(super) buttons: bool,
    pub(super) questions: Vec<hisyocode_core::agent::InputQuestion>,
}

#[derive(Serialize)]
pub(super) struct QueueRow {
    pub(super) id: String,
    pub(super) text: String,
    pub(super) images: usize,
    pub(super) error: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) sending: bool,
}

#[derive(Serialize)]
pub(super) struct DiffFile {
    pub(super) path: String,
    pub(super) untracked: bool,
    pub(super) added: usize,
    pub(super) removed: usize,
    pub(super) patch: String,
}

#[derive(Serialize)]
pub(super) struct TurnDiffFile {
    pub(super) path: String,
    pub(super) added: Option<usize>,
    pub(super) removed: Option<usize>,
    pub(super) patch: Option<String>,
}

pub(crate) struct ArchiveInspection {
    pub(super) paths: std::collections::BTreeSet<PathBuf>,
    pub(super) warnings: Vec<String>,
}

impl ArchiveInspection {
    pub(crate) fn inspect(mut self) -> Value {
        let _span = hisyocode_core::dlog::slow("phone.archiveStatus");
        if !self.paths.is_empty() {
            use hisyocode_core::git::checkpoint::ArchiveGitStatus;
            let warnings = ArchiveGitStatus::warnings(self.paths.iter().map(|path| ArchiveGitStatus::inspect(path)));
            if warnings.is_empty() {
                self.warnings.push("未コミットの変更と未プッシュのコミットはありません".into());
            } else {
                self.warnings.extend(warnings);
            }
        }
        json!({ "warnings": self.warnings })
    }
}

impl Drop for TurnSnapshot {
    fn drop(&mut self) {
        if checkpoint::delete(&self.repo, &self.baseline.git_ref).is_err() {
            hisyocode_core::dlog::err("phone.turnDiff", "could not remove temporary checkpoint");
        }
    }
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|_| "invalid request".into())
}

pub(super) fn ok() -> Value {
    json!({ "ok": true })
}

pub(super) fn hidden(meta: &MetaStore, key: &ThreadKey) -> bool {
    meta.threads.get(key).is_some_and(|meta| {
        matches!(
            meta.placement,
            Placement::Archived { .. } | Placement::Deleted { .. }
        )
    })
}

pub(super) fn owned<'a>(session: &Session, live: &'a [ThreadInfo]) -> Option<&'a ThreadInfo> {
    live.iter()
        .rev()
        .filter(|row| {
            row.thread_id.0 == session.id.0
                || (row.native_session_id.as_deref() == Some(session.id.0.as_str())
                    && row.provider.0 == provider(session))
        })
        .min_by_key(|row| row.status.is_exited())
}

pub(super) fn find<'a>(sessions: &'a [Session], target: &Target, live: &[ThreadInfo]) -> Option<&'a Session> {
    if let Some(id) = &target.thread_id {
        if let Some(session) = sessions.iter().find(|session| {
            session.id.0 == *id || owned(session, live).is_some_and(|row| row.thread_id.0 == *id)
        }) {
            return Some(session);
        }
    }
    sessions
        .iter()
        .find(|session| ThreadKey::of(session).0 == target.key)
}

pub(super) fn provider(session: &Session) -> String {
    let label = crate::agent_label(session);
    label
        .strip_prefix("other:")
        .map_or(label.clone(), str::to_owned)
}

pub(super) fn busy(status: SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Running | SessionStatus::WaitingApproval
    )
}

pub(super) fn current_status(session: &Session, live: Option<&ThreadInfo>) -> &'static str {
    match live.map(|info| info.status) {
        Some(SessionStatus::WaitingApproval) => "waitingApproval",
        Some(SessionStatus::Running) => "running",
        Some(SessionStatus::Idle)
            if session
                .turns
                .last()
                .is_some_and(|turn| turn.status.is_active()) =>
        {
            "none"
        }
        Some(SessionStatus::Exited { code: Some(code) }) if code != 0 => "failed",
        _ if !session.pending_approvals.is_empty() => "waitingApproval",
        _ => crate::last_status(session),
    }
}

pub(super) fn summary(
    session: &Session,
    key: ThreadKey,
    meta: &MetaStore,
    reads: &ThreadReads,
    titles: &GeneratedTitles,
    live: Option<&ThreadInfo>,
    now: u64,
) -> Summary {
    let status = current_status(session, live);
    let turn = session.turns.last();
    let notice = match status {
        "waitingApproval" => Some(format!(
            "approval:{}:{}",
            turn.map_or(0, |turn| turn.index),
            session
                .pending_approvals
                .iter()
                .map(|approval| approval.call_id.as_str())
                .collect::<Vec<_>>()
                .join(",")
        )),
        "completed" | "failed" => Some(format!(
            "{status}:{}:{}",
            turn.map_or(0, |turn| turn.index),
            turn.and_then(|turn| turn.completed_at.or(turn.started_at))
                .or(session.updated_at)
                .unwrap_or_default()
        )),
        _ => None,
    };
    Summary {
        title: meta
            .threads
            .get(&key)
            .and_then(|meta| meta.title.clone())
            .or_else(|| titles.get(&key).map(str::to_owned))
            .or_else(|| session.title.clone())
            .or_else(|| live.and_then(|info| info.prompt_title.clone()))
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| "新しいスレッド".into()),
        unread: reads.0.get(&key).is_some_and(|read| read.unread()),
        pin: hisyocode_core::threads::active_pin(Some(session), meta.threads.get(&key), now),
        key: key.0,
        provider: provider(session),
        cwd: session.cwd.clone(),
        location: session.location.clone().unwrap_or_default(),
        parent: session.parent.as_ref().map(|parent| parent.0.clone()),
        status,
        status_label: hisyocode_core::session::thread_status_label(status),
        approval_count: live.map_or(session.pending_approvals.len(), |info| {
            info.pending_approvals_count
        }),
        notice,
        updated_at: session.updated_at,
        thread_id: live.map(|info| info.thread_id.0.clone()),
    }
}

pub(super) fn before_part(body: &Value) -> usize {
    body.get("beforePart").and_then(Value::as_u64).map_or(0, |part| usize::try_from(part).unwrap_or(usize::MAX))
}

pub(super) fn turn(
    turn: &hisyocode_core::session::Turn,
    part: usize,
    compacting_since: Option<hisyocode_core::session::Timestamp>,
    web: bool,
    thread: &str,
    context: &hisyocode_core::session::conversation_image::ImageContext,
    registry: &crate::phone::phone_images::PhoneImages,
) -> PhoneTurn {
    let register = |image: hisyocode_core::session::conversation_image::ConversationImage| {
        let label = image.label.clone();
        let name = image.filename();
        PhoneImage { id: registry.register(thread, context, image), label, name }
    };
    let mut raw_indices = Vec::new();
    let mut items = Vec::new();
    let part_end = turn.items.len().min((part + 1) * PART_ITEMS);
    let continues = part_end < turn.items.len();
    for (index, item) in turn.items.iter().enumerate().take(part_end).skip(part * PART_ITEMS) {
        let mut images = Vec::new();
        let (kind, text, detail) = match item {
            TurnItem::UserMessage { text } => ("user", text.clone(), None),
            TurnItem::AssistantMessage { text } => {
                let text = if web {
                    hisyocode_core::text::markdown::replace_images(text, |image| {
                        let image = register(image);
                        let marker = format!("![](/phone/image/{})", image.id);
                        images.push(image);
                        marker
                    })
                } else {
                    text.clone()
                };
                ("assistant", text, None)
            }
            TurnItem::OutputPreviews { .. } => continue,
            TurnItem::OutputImages { images: output, tool } => {
                if !web { continue; }
                images = output.iter().cloned().map(&register).collect();
                (if *tool { "toolImages" } else { "images" }, String::new(), None)
            }
            TurnItem::Notice { text } if web && text == "送信前に圧縮" => {
                let label = if tool_view::compaction_running(compacting_since, turn, index) { "" } else { "圧縮しました" };
                ("notice", label.into(), None)
            }
            TurnItem::Notice { text } => ("notice", text.clone(), None),
            TurnItem::ApprovalReview(review) => (
                "notice",
                format!("{}\n{}", review.decision.label(), review.action_text()),
                review.reason.clone(),
            ),
            TurnItem::Error { message, .. } => ("error", message.clone(), None),
            TurnItem::Reasoning { text }
            | TurnItem::HookContext(hisyocode_core::session::HookContext {
                text, ..
            }) => ("work", text.clone(), None),
            TurnItem::Command {
                command, output, ..
            } => ("command", command.clone(), output.clone()),
            TurnItem::FileChange {
                path,
                additions,
                deletions,
            } => (
                "file",
                path.display().to_string(),
                additions
                    .zip(*deletions)
                    .map(|(added, removed)| format!("+{added} −{removed}")),
            ),
            TurnItem::Attachment { path } => (
                "attachment",
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                None,
            ),
            TurnItem::McpCall { server, tool } => {
                ("work", format!("{server} · {tool}"), None)
            }
            TurnItem::OtherTool { name } => ("work", name.clone(), None),
            TurnItem::Hook(hook) => ("work", hook.heading(), Some(hook.output.clone())),
            TurnItem::Subagent { child } => ("work", child.0.clone(), None),
            TurnItem::ProviderSubagent(report) => (
                "work",
                report.title.clone().unwrap_or_else(|| report.id.clone()),
                Some(report.summary.clone()),
            ),
            TurnItem::Plan { steps } => (
                "work",
                steps
                    .iter()
                    .map(|step| step.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                None,
            ),
        };
        let tool = web.then(|| tool_view::tool_activity(turn, index)).flatten();
        let (text, arguments) = if tool.is_some() {
            (String::new(), tool_view::tool_arguments(turn, index))
        } else {
            (text, None)
        };
        raw_indices.push(index);
        let (detail, arguments) = (detail.map(clip_output), arguments.map(clip_output));
        items.push(Item { kind, text, detail, tool, arguments, images });
    }
    let mut work_logs = BTreeMap::new();
    let mut work_log_times = BTreeMap::new();
    if web {
        let boundaries = items.iter().enumerate().filter_map(|(index, item)| {
            matches!(item.kind, "user" | "assistant" | "notice" | "error" | "images").then_some(index)
        });
        let mut start = 0;
        for end in boundaries.chain(std::iter::once(items.len())) {
            let group = &items[start..end];
            let tools = group.iter().filter(|item| item.tool.is_some()).count();
            let thoughts = group.iter().filter(|item| item.kind == "work" && !item.text.trim().is_empty()).count();
            if tools > 0 || thoughts > 0 || group.iter().any(|item| !item.text.is_empty() || item.detail.is_some()) {
                work_logs.insert(start, tool_view::work_log_label(tools, thoughts));
                let work_indices = raw_indices[start..end].iter().copied()
                    .filter(|&raw| tool_view::is_work_item(&turn.items[raw]));
                if let (Some(work_start), Some(work_end)) = (work_indices.clone().next(), work_indices.last()) {
                    let (elapsed, started_at) = match tool_view::work_log_timing(turn, work_start..work_end + 1) {
                        tool_view::WorkLogTiming::None => (None, None),
                        tool_view::WorkLogTiming::Elapsed(text) => (Some(text), None),
                        tool_view::WorkLogTiming::RunningSince(at) => match tool_view::sleeping_since(turn) {
                            Some(since) => (Some(tool_view::elapsed_text(at, since)), None),
                            None => (None, Some(at)),
                        },
                    };
                    if elapsed.is_some() || started_at.is_some() {
                        work_log_times.insert(start, WorkLogTime { elapsed, started_at });
                    }
                }
            }
            start = end + 1;
        }
    }
    let active = web && !continues && turn.status.is_active();
    PhoneTurn {
        index: turn.index,
        part,
        continues,
        started_at: turn.started_at.filter(|_| web),
        activity: active.then(|| tool_view::turn_activity(turn)),
        elapsed: turn.started_at.zip(turn.completed_at).filter(|_| web)
            .map(|(start, end)| tool_view::elapsed_text(start, end)),
        work_logs,
        work_log_times,
        commands: active.then(|| tool_view::activity_counts(turn).1).filter(|&count| count > 0),
        items,
    }
}

pub(super) fn approvals(
    session: &Session,
    supervisor: Option<&Supervisor>,
    live: Option<&ThreadInfo>,
) -> Vec<Approval> {
    if let (Some(supervisor), Some(info)) = (supervisor, live) {
        if !info.status.is_exited() {
            return supervisor
                .pending_requests(&info.thread_id)
                .into_iter()
                .map(|request| {
                    let (kind, fallback, questions) = match request.kind {
                        ApprovalKind::Command { command, cwd } => {
                            ("command", format!("{cwd}\n{command}"), Vec::new())
                        }
                        ApprovalKind::FileChange { summary, paths } => (
                            "files",
                            format!("{summary}\n{}", paths.join("\n")),
                            Vec::new(),
                        ),
                        ApprovalKind::Permissions { summary } | ApprovalKind::Other { summary } => {
                            ("permission", summary, Vec::new())
                        }
                        ApprovalKind::UserInput { prompt, questions } => {
                            ("input", prompt, questions)
                        }
                    };
                    let detail = request
                        .detail
                        .filter(|detail| !detail.is_empty() && !fallback.contains(detail))
                        .map_or(fallback.clone(), |detail| format!("{fallback}\n{detail}"));
                    Approval {
                        id: request.id,
                        kind: kind.into(),
                        detail,
                        buttons: kind != "input",
                        questions,
                    }
                })
                .collect();
        }
    }
    session
        .pending_approvals
        .iter()
        .map(|request| {
            let kind = match request.kind {
                hisyocode_core::session::ApprovalKind::Command => "command",
                hisyocode_core::session::ApprovalKind::FilePatch => "files",
                hisyocode_core::session::ApprovalKind::Permissions => "permission",
                hisyocode_core::session::ApprovalKind::UserInput => "input",
            };
            Approval {
                id: request.call_id.clone(),
                kind: kind.into(),
                detail: request.detail.clone(),
                buttons: kind != "input"
                    && !request.call_id.is_empty()
                    && matches!(provider(session).as_str(), "codex" | "claude" | "opencode"),
                questions: Vec::new(),
            }
        })
        .collect()
}

pub(super) fn queue_row(item: &Queued) -> QueueRow {
    QueueRow {
        id: item.id.clone(),
        text: item
            .parts
            .iter()
            .filter_map(|part| match part {
                AgentPromptPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        images: item
            .parts
            .iter()
            .filter(|part| matches!(part, AgentPromptPart::Image { .. }))
            .count(),
        error: item.error.clone(),
        sending: false,
    }
}
