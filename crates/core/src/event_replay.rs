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

mod items;
mod meta;
mod resume;
mod state;

use items::{
    apply_approval_review, apply_delta_content, apply_item_content, claude_provider_item,
    conflicts_with_text_kind, delta_matches_item, is_claude_note, item_parts, item_slot, map_approval,
    mark_command_rejected, push_event_item, pushed_item, reasoning_item_key, record_work_item_id,
    replayed_claude_item, separates_stream, shown_kind, shown_stream, strip_stream_prefix, update_hook, update_subagent,
};
pub(crate) use items::agent_kind;
#[cfg(test)]
use meta::META_READS;
pub use meta::{
    MetaHint, ThreadMeta, current_model, hide_if_no_prompt, live_meta, load_meta, meta_path,
    persist, save_meta, touch_meta,
};
use resume::{VisibleTurnIds, output_turn_id};
pub use resume::{
    fork_history_fallback, owned_restart_params, owned_start_params, trim_after_turn,
    truncate_before, turn_ids, visible_turn_ids,
};
pub(crate) use resume::fork_history;
use state::ReplayState;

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
    finish_live(base, supervisor, thread_id, &mut session, process_started_seq);
    session
}

fn replay_raw(base: &Path, thread_id: &str, events: &[ThreadEvent]) -> (Session, Option<u64>) {
    let meta = load_meta(base, thread_id);
    let mut session = session_from_events(thread_id, meta.as_ref(), events);
    let legacy_end = session.turns.iter().position(has_user_message).unwrap_or(session.turns.len());
    let process_started_seq = events.iter().rfind(|event| matches!(event.event, AgentEvent::Started { .. }))
        .map(|event| event.seq);
    if let Some(path) = finish_replay(base, thread_id, meta.as_ref(), &mut session, legacy_end, |_| true) {
        restore_codex_images(&mut session, &path, &mut Default::default());
    }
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
        if let Some(title) = crate::providers::provider_titles::owned_title(base, session) {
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
    // 手動のタイトルが最優先。プロバイダーの履歴を開く必要はない。
    if let Some(title) = meta.and_then(|meta| meta.title.as_ref()) {
        return (!title.trim().is_empty()).then(|| title.clone());
    }
    if session.id.0 == thread_id {
        if let Some(native_id) = native_session_id(base, thread_id) {
            session.id = SessionId(native_id);
        }
    }
    apply_native_title(base, thread_id, session);
    crate::session::titles::preferred(session, meta)
        .filter(|title| !title.trim().is_empty())
        .map(str::to_owned)
}

pub fn finish_summary(
    base: &Path, thread_id: &str, meta: Option<&ThreadMeta>, supervisor: Option<&crate::agent::Supervisor>,
    session: &mut Session, process_started_seq: Option<u64>,
) {
    let _ = finish_replay(base, thread_id, meta, session, 0, |_| false);
    finish_live(base, supervisor, thread_id, session, process_started_seq);
    apply_native_title(base, thread_id, session);
}

/// Restore provider-side title and fields for a bounded list summary without settling live turns.
pub fn finish_provider_summary(base: &Path, thread_id: &str, session: &mut Session) {
    let meta = load_meta(base, thread_id);
    let local_id = session.id.clone();
    if session.id.0 == thread_id {
        if let Some(native) = meta.as_ref().and_then(meta_native_session_id)
            .or_else(|| started_native(base, thread_id))
        {
            session.id = SessionId(native);
        }
    }
    let _ = finish_replay(base, thread_id, meta.as_ref(), session, 0, |_| false);
    apply_native_title(base, thread_id, session);
    session.id = local_id;
}

pub fn finish_summary_pending(
    base: &Path, thread_id: &str, meta: Option<&ThreadMeta>,
    pending: &Result<Option<std::collections::BTreeSet<String>>, crate::agent::AgentError>,
    session: &mut Session,
) {
    let _ = finish_replay(base, thread_id, meta, session, 0, |_| false);
    finish_status(|| pending.clone().map(|ids| ids.map(|ids| (ids, None))), session, None, Some((base, thread_id)));
    apply_native_title(base, thread_id, session);
}

/// Complete a bounded initial summary without scanning native provider history.
pub fn finish_initial_summary(
    base: &Path, thread_id: &str, supervisor: Option<&crate::agent::Supervisor>,
    session: &mut Session, process_started_seq: Option<u64>,
) {
    #[cfg(windows)]
    restore_legacy_codex_location_from_roots(base, thread_id, session);
    // The first list skips resident calls for unknown threads, including external writers.
    let Some(supervisor) = supervisor else {
        return finish_status(|| Ok(None), session, process_started_seq, Some((base, thread_id)));
    };
    if session.agent == AgentKind::Claude && process_started_seq.is_none() {
        finish_status(|| {
            let live = supervisor.history_state(&crate::agent::ThreadId(thread_id.into()));
            if let Ok(Some((pending, Some(resumed_after)))) = &live {
                if latest_started_after(base, thread_id, *resumed_after).is_some() {
                    return Ok(Some((pending.clone(), None)));
                }
            }
            live
        }, session, process_started_seq, Some((base, thread_id)));
    } else {
        finish_live(base, Some(supervisor), thread_id, session, process_started_seq);
    }
}

/// Settle open turns and approvals against the running process. This can wait for the resident supervisor.
pub fn finish_live(
    base: &Path, supervisor: Option<&crate::agent::Supervisor>, thread_id: &str,
    session: &mut Session, process_started_seq: Option<u64>,
) {
    let is_claude = session.agent == AgentKind::Claude;
    finish_status(|| supervisor.map_or(Ok(None), |supervisor| {
        let thread = crate::agent::ThreadId(thread_id.into());
        if is_claude {
            supervisor.history_state(&thread)
        } else {
            supervisor.pending_ids(&thread).map(|pending| pending.map(|pending| (pending, None)))
        }
    }), session, process_started_seq, supervisor.map(|_| (base, thread_id)));
}

fn history_writer_active(base: &Path, thread_id: &str, session: &Session) -> bool {
    crate::agent::history_writer_active(
        base, thread_id, session.agent.runtime_name(),
        &session.location.clone().unwrap_or_default(), &session.id.0,
    )
}

fn latest_started_after(base: &Path, thread_id: &str, resumed_after: u64) -> Option<u64> {
    let file = fs::File::open(log_path(base, thread_id).ok()?).ok()?;
    events::find_from_log_end(file, |line| {
        let event = serde_json::from_slice::<ThreadEvent>(line).ok()?;
        if event.seq <= resumed_after { return Some(None); }
        matches!(event.event, AgentEvent::Started { .. }).then_some(Some(event.seq))
    }).ok().flatten().flatten()
}

fn finish_replay(
    base: &Path, thread_id: &str, meta: Option<&ThreadMeta>, session: &mut Session,
    legacy_end: usize, materialized: impl Fn(usize) -> bool,
) -> Option<std::path::PathBuf> {
    if session.agent == AgentKind::Claude && session.id.0 != thread_id
        && (session.title.is_none() || (0..legacy_end).any(&materialized))
    {
        if let Some(cwd) = session.cwd.as_ref() {
            if let Ok(native) = crate::agent::claude::native_turns(
                base, &session.location.clone().unwrap_or_default(), cwd, &session.id.0,
                meta.and_then(|m| m.account_profile.as_deref()),
            ) {
                if session.title.is_none() {
                    session.title = native.iter().find(|turn| crate::scan::injected_user_turn(&turn.prompt).is_none())
                        .and_then(|turn| crate::session::titles::from_prompt(&turn.prompt));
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
    restore_legacy_codex_location_from_roots(base, thread_id, session);
    if session.agent == AgentKind::Codex && session.id.0 != thread_id {
        let profile = meta.and_then(|meta| meta.account_profile.as_deref());
        if let Some(path) = crate::agent::codex::native_transcript(
            base, session.location.as_ref().unwrap_or(&Location::Native), &session.id.0,
            profile, session.started_at,
        ) {
            if let Some(model) = crate::agent::codex::native_model(&path) {
                session.model.model = Some(model);
            }
            return Some(path);
        }
    }
    None
}

#[cfg(windows)]
fn restore_legacy_codex_location_from_roots(base: &Path, thread_id: &str, session: &mut Session) {
    if !needs_legacy_codex_location(session, thread_id) { return; }
    let roots = crate::scan::roots(base).into_iter().filter_map(|root| {
        if root.runtime != "codex" { return None; }
        let (distro, _) = location::unc_linux(&root.path.to_string_lossy())?;
        Some((Location::Wsl { distro }, root.path))
    });
    restore_legacy_codex_location(session, roots);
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
    session: &mut Session, process_started_seq: Option<u64>, external: Option<(&Path, &str)>,
) {
    if session.pending_approvals.is_empty() && session.compacting_since.is_none()
        && !session.turns.iter().any(|turn| matches!(turn.status, TurnStatus::Running | TurnStatus::WaitingApproval))
    {
        return;
    }
    let Ok(live) = live() else { return };
    if live.is_none()
        && external.is_some_and(|(base, thread_id)| history_writer_active(base, thread_id, session))
        && (!session.pending_approvals.is_empty()
            || session.turns.last().is_some_and(|turn| matches!(turn.status, TurnStatus::Running | TurnStatus::WaitingApproval)))
    {
        return;
    }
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
    load_meta(base, thread_id).as_ref().and_then(meta_native_session_id)
        .or_else(|| started_native(base, thread_id))
}

fn meta_native_session_id(meta: &ThreadMeta) -> Option<String> {
    meta.native_session_id.clone().filter(|id| !id.is_empty())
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
    pub requests: Vec<(Timestamp, usize)>,
}

/// 使用量だけを取り出す再生。長い会話を続きから集計できるよう、本文を持たずに状態を残す。
pub(crate) struct UsageReplay {
    state: ReplayState,
    pub stamps: Vec<Option<UsageStamp>>,
    pub limits: Option<crate::agent::UsageState>,
}

impl UsageReplay {
    pub fn new(thread_id: &str, meta: &ThreadMeta) -> Self {
        Self { state: ReplayState::new(thread_id, Some(meta)), stamps: Vec::new(), limits: None }
    }

    pub fn apply(&mut self, event: &ThreadEvent) {
        self.state.apply(event, Some(&mut self.stamps), None);
        crate::usage::usage_history::observe_limits(&mut self.limits, event);
    }

    pub fn forget_items(&mut self) {
        self.state.forget_items();
    }

    pub fn turns(&self) -> &[Turn] {
        &self.state.session.turns
    }

    pub fn header(&self) -> Session {
        self.state.header()
    }
}

struct CachedTurnUsage {
    event_index: usize,
    records: Vec<crate::usage::usage_history::UsageRecord>,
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
            crate::usage::usage_history::observe_limits(&mut self.limits, event);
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

    pub fn usage(&mut self) -> crate::usage::usage_history::ThreadUsage {
        let mut usage = crate::usage::usage_history::ThreadUsage {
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

mod body;
mod history;
use body::{Change, Index as BodyIndex, Record};
pub(crate) use history::file_identity;
pub use history::{unread_events, ArchivedHooks, CodexImageScan, History, TurnStub, RECENT_TURNS};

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

#[cfg(test)]
mod tests;
