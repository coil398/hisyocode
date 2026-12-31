//! スレッドごとの追記専用イベント履歴。
//!
//! 置き場は `<base>/.hisyocode/events/<thread-id>.jsonl`。`thread-id` に `/` が
//! 含まれるときはサブディレクトリにする。ツール出力は `ITEM_TEXT_MAX_BYTES`、
//! 承認詳細は `DETAIL_MAX_BYTES` で切る。既定の保持は 90 日。
//!
//! 仮置き: 追加の秘密の赤枠はしない。他ツールの認証ファイルは読まない。
//! イベント本文に利用者が貼った秘密が残る可能性はある。壊れた行は飛ばす
//! （ファイルは上書きしない）。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::agent::{
    bound, AgentEvent, ApprovalKind, ApprovalRequest, EventWindow, ItemKind, ItemPhase, ThreadEvent,
    DETAIL_MAX_BYTES, EVENT_RING, ITEM_TEXT_MAX_BYTES,
};
use crate::session::Timestamp;

const FULL: &str = "会話の履歴を保存できません: ディスクの空きが足りません";
const DENIED: &str = "会話の履歴を読み書きできません: ~/.hisyocode/events の権限がありません";
const READ_ONLY: &str = "会話の履歴を保存できません: ディスクが読み取り専用になっています";
const CORRUPT: &str = "会話の履歴を読めません: ファイルに壊れた行があります";
const NOT_DIR: &str = "会話の履歴を保存できません: ~/.hisyocode/events がフォルダではありません";
const ENCODE: &str = "会話の履歴を保存できません: イベントを書き出せません";
const OTHER: &str = "会話の履歴（~/.hisyocode/events）を読み書きできません";

/// OS のエラーを利用者が対処できる言葉にする。元のエラーはデバッグログに残す。
fn io(err: std::io::Error) -> &'static str {
    use std::io::ErrorKind;
    crate::dlog::err("events.io", &err.to_string());
    match err.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => FULL,
        ErrorKind::PermissionDenied => DENIED,
        ErrorKind::ReadOnlyFilesystem => READ_ONLY,
        ErrorKind::InvalidData => CORRUPT,
        ErrorKind::NotADirectory => NOT_DIR,
        _ => OTHER,
    }
}
const INVALID: &str = "invalid thread id";
const DAY_MS: u64 = 86_400_000;

/// 既定の保持日数。
pub const DEFAULT_RETENTION_DAYS: u32 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Retention {
    pub days: u32,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            days: DEFAULT_RETENTION_DAYS,
        }
    }
}

/// 1 行を追記する。本文は上限で切ってから書く。
pub fn append(base: &Path, event: &ThreadEvent) -> Result<(), &'static str> {
    append_with(base, event, File::sync_all)
}

fn append_with(
    base: &Path, event: &ThreadEvent, sync: impl FnOnce(&File) -> std::io::Result<()>,
) -> Result<(), &'static str> {
    let _timer = crate::dlog::slow("events.write");
    let mut capped = cap_thread_event(event);
    store_output_images(base, &mut capped.event)?;
    let path = log_path(base, &capped.thread_id.0)?;
    let dir = path.parent().ok_or(OTHER)?;
    ensure_dir_once(dir, false)?;
    let mut line = serde_json::to_vec(&capped).map_err(|_| ENCODE)?;
    line.push(b'\n');
    let lease = write_lease(base)?;
    let mut file = match open_append(&path) {
        Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            ensure_dir_once(dir, true)?;
            open_append(&path)
        }
        result => result,
    }.map_err(io)?;
    file.write_all(&line).map_err(io)?;
    // Every thread shares the lease. Syncing needs only this file.
    drop(lease);
    if should_sync_event(&capped.event) {
        sync(&file).map_err(io)?;
    }
    // Age-based pruning handles retention separately. Rewriting a full journal
    // here invalidates live readers after every appended record.
    Ok(())
}

// A saved boundary also flushes the stream updates already appended to this file.
fn should_sync_event(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::Delta { .. }
        | AgentEvent::AvailableCommands { .. }
        | AgentEvent::Status { .. }
        | AgentEvent::Usage { .. }
        | AgentEvent::ReportedUsage { .. }
        | AgentEvent::ContextWindow { .. }
        | AgentEvent::RateLimits { .. } => false,
        AgentEvent::Item { phase: ItemPhase::Completed, kind: ItemKind::UserMessage, .. } => true,
        AgentEvent::Item { .. } => false,
        _ => true,
    }
}

/// Store decoded bytes alongside the journal so image output does not consume the event window.
fn store_output_images(base: &Path, event: &mut AgentEvent) -> Result<(), &'static str> {
    use crate::session::conversation_image::{decode_base64, Format, ImageSource};
    use sha2::{Digest, Sha256};

    let AgentEvent::OutputImages { images, .. } = event else { return Ok(()) };
    let dir = base.join(".hisyocode").join("event-images");
    for image in images {
        let ImageSource::Base64(data) = &image.source else { continue };
        let Some((bytes, format)) = decode_base64(data).and_then(|bytes| {
            let format = Format::detect(&bytes)?;
            Some((bytes, format))
        }) else {
            image.source = ImageSource::Base64("".into());
            continue;
        };
        ensure_dir(&dir)?;
        let name = format!("{:x}.{}", Sha256::digest(&bytes), format.extension());
        let path = dir.join(name);
        // Compression after an archive replaces the bytes under this name. An open thread gets the original.
        let same = fs::metadata(&path).is_ok_and(|meta| meta.len() == bytes.len() as u64);
        if let Some(file) = same.then(|| OpenOptions::new().write(true).open(&path).ok()).flatten() {
            file.set_modified(std::time::SystemTime::now()).map_err(io)?;
        } else {
            save_atomic(&dir, &path, &bytes)?;
        }
        image.source = ImageSource::Stored(path.to_string_lossy().as_ref().into());
    }
    Ok(())
}

/// ファイルにある全件。掃除や巻き戻し用。再生窓は掛けない。
pub fn load(base: &Path, thread_id: &str) -> Result<Vec<ThreadEvent>, &'static str> {
    let _timer = crate::dlog::slow("events.read");
    let path = log_path(base, thread_id)?;
    read_log(&path)
}

/// 記録の末尾から、`seq` より新しい行を読む。
pub(crate) fn load_after(
    base: &Path, thread_id: &str, seq: u64,
) -> Result<Vec<ThreadEvent>, &'static str> {
    let _timer = crate::dlog::slow("events.read_tail");
    let file = match File::open(log_path(base, thread_id)?) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io(err)),
    };
    let mut events = Vec::new();
    find_from_log_end(file, |line| {
        let event = serde_json::from_slice::<ThreadEvent>(line).ok()?;
        if event.seq <= seq {
            return Some(());
        }
        events.push(event);
        None
    }).map_err(io)?;
    events.reverse();
    events.sort_by_key(|event| event.seq);
    Ok(events)
}

pub(crate) fn find_from_log_end<T>(
    mut file: File, find: impl FnMut(&[u8]) -> Option<T>,
) -> std::io::Result<Option<T>> {
    let len = file.metadata()?.len();
    Ok(find_from_log_end_since(&mut file, len, 0, find)?.0)
}

pub(crate) fn find_from_log_end_since<T>(
    file: &mut File, len: u64, stop: u64, mut find: impl FnMut(&[u8]) -> Option<T>,
) -> std::io::Result<(Option<T>, u64)> {
    let stop = stop.min(len);
    let mut offset = len;
    let mut cursor = len;
    let mut complete_len = None;
    let mut block = [0; 16 * 1024];
    let mut line = Vec::new();
    while offset > stop {
        let size = (offset - stop).min(block.len() as u64) as usize;
        offset -= size as u64;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut block[..size])?;
        let mut fragments = block[..size].rsplit(|byte| *byte == b'\n').peekable();
        while let Some(fragment) = fragments.next() {
            cursor -= fragment.len() as u64;
            // A line can span several blocks. Keep its fragments in reverse byte order.
            line.extend(fragment.iter().rev());
            if fragments.peek().is_some() {
                complete_len.get_or_insert(cursor);
                cursor -= 1;
            } else if offset > stop {
                break;
            }
            line.reverse();
            if let Some(result) = find(&line) {
                return Ok((Some(result), complete_len.unwrap_or(stop)));
            }
            line.clear();
        }
    }
    Ok((None, complete_len.unwrap_or(stop)))
}

/// 保存済み会話の最後のターン失敗を、イベントログ末尾だけから調べる。
pub fn last_turn_error(base: &Path, thread_id: &str) -> Option<String> {
    const TAIL_BYTES: u64 = 256 * 1024;
    let path = log_path(base, thread_id).ok()?;
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL_BYTES);
    let begins_mid_line = if start > 0 {
        file.seek(SeekFrom::Start(start - 1)).ok()?;
        let mut previous = [0];
        file.read_exact(&mut previous).ok()?;
        previous[0] != b'\n'
    } else {
        false
    };
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut bytes).ok()?;
    if begins_mid_line {
        let newline = bytes.iter().position(|byte| *byte == b'\n')?;
        bytes.drain(..=newline);
    }

    let mut outcome = None;
    for line in bytes.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()) {
        let Ok(event) = serde_json::from_slice::<ThreadEvent>(line) else { continue };
        if let AgentEvent::TurnCompleted { outcome: turn, .. } = event.event {
            outcome = Some(turn);
        }
    }
    match outcome? {
        crate::agent::TurnOutcome::Failed { message } => Some(message),
        crate::agent::TurnOutcome::Completed | crate::agent::TurnOutcome::Interrupted => None,
    }
}

pub struct ActiveThreadState {
    pub status: crate::agent::SessionStatus,
    pub pending_approvals: Vec<crate::agent::ApprovalRequest>,
    pub last_error: Option<String>,
}

/// Reads the latest turn lifecycle and unresolved approvals from the log end.
pub fn active_thread_state(base: &Path, thread_id: &str) -> Option<ActiveThreadState> {
    let file = File::open(log_path(base, thread_id).ok()?).ok()?;
    let mut tail = Vec::new();
    find_from_log_end(file, |line| {
        let record = serde_json::from_slice::<ThreadEvent>(line).ok()?;
        let boundary = matches!(&record.event,
            AgentEvent::TurnStarted { .. } | AgentEvent::TurnCompleted { .. }
                | AgentEvent::Started { .. } | AgentEvent::Exited { .. });
        if boundary || matches!(&record.event,
            AgentEvent::Status { .. } | AgentEvent::Approval { .. } | AgentEvent::ApprovalResolved { .. })
        {
            tail.push(record);
        }
        boundary.then_some(())
    }).ok()?;
    tail.reverse();

    let mut status = crate::agent::SessionStatus::Idle;
    let mut pending = std::collections::BTreeMap::new();
    let mut last_error = None;
    for record in tail {
        match record.event {
            AgentEvent::Started { .. } => {
                status = crate::agent::SessionStatus::Idle;
                pending.clear();
            }
            AgentEvent::TurnStarted { .. } => status = crate::agent::SessionStatus::Running,
            AgentEvent::TurnCompleted { outcome, .. } => {
                status = crate::agent::SessionStatus::Idle;
                pending.clear();
                last_error = match outcome {
                    crate::agent::TurnOutcome::Failed { message } => Some(message),
                    crate::agent::TurnOutcome::Completed | crate::agent::TurnOutcome::Interrupted => None,
                };
            }
            AgentEvent::Status { status: run } => status = crate::agent::SessionStatus::from_run(run),
            AgentEvent::Approval { request } => {
                pending.insert(request.id.clone(), request);
            }
            AgentEvent::ApprovalResolved { approval_id, .. } => {
                pending.remove(&approval_id);
                if pending.is_empty() && status == crate::agent::SessionStatus::WaitingApproval {
                    status = crate::agent::SessionStatus::Running;
                }
            }
            AgentEvent::Exited { .. } => {
                status = crate::agent::SessionStatus::Exited { code: None };
                pending.clear();
            }
            _ => {}
        }
    }
    if !pending.is_empty() { status = crate::agent::SessionStatus::WaitingApproval; }
    Some(ActiveThreadState { status, pending_approvals: pending.into_values().collect(), last_error })
}

fn is_activity(event: &AgentEvent) -> bool {
    matches!(event,
        AgentEvent::Item { .. } | AgentEvent::Delta { .. } | AgentEvent::TurnStarted { .. }
        | AgentEvent::TurnCompleted { .. } | AgentEvent::Approval { .. } | AgentEvent::ApprovalResolved { .. })
}

/// 最後に会話が動いた時刻。起動・終了・休止・使用量の通知は数えない。
pub fn last_conversation_at(records: &[ThreadEvent]) -> Option<crate::session::Timestamp> {
    records.iter().rev().find(|record| is_activity(&record.event)).map(|record| record.at_ms)
}

/// `last_conversation_at`。会話がまだなければ最初のイベントの時刻。
fn last_activity_at(records: &[ThreadEvent]) -> Option<crate::session::Timestamp> {
    last_conversation_at(records).or_else(|| records.first().map(|record| record.at_ms))
}

/// ログから `last_activity_at` を求める。読むのは末尾だけで、末尾に会話がなければ最初の行の時刻。
pub fn logged_activity_at(base: &Path, thread_id: &str) -> Option<crate::session::Timestamp> {
    const TAIL_BYTES: u64 = 256 * 1024;
    let path = log_path(base, thread_id).ok()?;
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut bytes).ok()?;
    let tail: Vec<ThreadEvent> = bytes.split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    if start == 0 || tail.iter().any(|record| is_activity(&record.event)) {
        return last_activity_at(&tail);
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut first = String::new();
    BufReader::new(file).read_line(&mut first).ok()?;
    serde_json::from_str::<ThreadEvent>(&first).ok().map(|record| record.at_ms)
}

/// `seq` より新しいイベント。窓を超えた分は切り、`truncated` を立てる。
pub fn since(base: &Path, thread_id: &str, seq: u64) -> Result<EventWindow, &'static str> {
    Ok(window(load(base, thread_id)?, seq))
}

/// `seq` より新しいイベントを有界の再生窓に収める。
pub fn window(records: Vec<ThreadEvent>, seq: u64) -> EventWindow {
    let newer: Vec<ThreadEvent> = records.into_iter().filter(|event| event.seq > seq).collect();
    let oldest_needed = seq.saturating_add(1);
    let mut truncated = newer
        .first()
        .map(|event| event.seq > oldest_needed)
        .unwrap_or(false);
    let events = if newer.len() > EVENT_RING {
        truncated = true;
        newer[newer.len() - EVENT_RING..].to_vec()
    } else {
        newer
    };
    EventWindow { events, truncated }
}

/// `now` から見て保持期間より古い行を落とす。消した行数を返す。
pub fn prune(base: &Path, now: Timestamp, retention: Retention) -> Result<u32, &'static str> {
    let cutoff = now.saturating_sub(u64::from(retention.days) * DAY_MS);
    if let Ok(entries) = fs::read_dir(base.join(".hisyocode").join("event-images")) {
        for entry in entries.flatten() {
            let modified = entry.metadata().ok().and_then(|metadata| metadata.modified().ok())
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
            if modified.is_some_and(|time| time.as_millis() < u128::from(cutoff)) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let root = events_dir(base);
    if !root.exists() {
        return Ok(0);
    }
    let mut dropped = 0u32;
    for path in list_logs(&root)? {
        // Journals are append-only, so the first record is the oldest one.
        let oldest = log_records(&path)?.next().transpose()?;
        if oldest.is_none_or(|event| event.at_ms >= cutoff) {
            continue;
        }
        let _lease = write_lease(base)?;
        dropped += prune_file(&path, cutoff)?;
    }
    Ok(dropped)
}

// Keep the lock on a separate file: pruning can replace or remove the journal.
fn write_lease(base: &Path) -> Result<File, &'static str> {
    let dir = base.join(".hisyocode");
    let path = dir.join("events.lease");
    let open = || OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path);
    let lease = match open() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure_dir(&dir)?;
            open()
        }
        result => result,
    }.map_err(io)?;
    lease.lock().map_err(io)?;
    Ok(lease)
}

pub fn events_dir(base: &Path) -> PathBuf {
    base.join(".hisyocode").join("events")
}

pub fn log_path(base: &Path, thread_id: &str) -> Result<PathBuf, &'static str> {
    Ok(base.join(".hisyocode").join(relative_log(thread_id)?))
}

fn relative_log(thread_id: &str) -> Result<PathBuf, &'static str> {
    let mut path = PathBuf::from("events");
    let mut added = 0usize;
    for part in thread_id.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." || part.contains('\0') {
            return Err(INVALID);
        }
        path.push(part);
        added += 1;
    }
    if added == 0 {
        return Err(INVALID);
    }
    path.set_extension("jsonl");
    Ok(path)
}

pub(crate) fn cap_thread_event(event: &ThreadEvent) -> ThreadEvent {
    ThreadEvent {
        thread_id: event.thread_id.clone(),
        seq: event.seq,
        at_ms: event.at_ms,
        event: cap_event(&event.event),
    }
}

fn cap_event(event: &AgentEvent) -> AgentEvent {
    match event.clone() {
        AgentEvent::Item {
            turn_id,
            item_id,
            phase,
            kind,
            text,
            exit_code,
            outcome,
        } => AgentEvent::Item {
            turn_id,
            item_id,
            phase,
            kind,
            text: bound(&text, ITEM_TEXT_MAX_BYTES),
            exit_code,
            outcome,
        },
        AgentEvent::Delta {
            turn_id,
            item_id,
            stream,
            text,
        } => AgentEvent::Delta {
            turn_id,
            item_id,
            stream,
            text: bound(&text, ITEM_TEXT_MAX_BYTES),
        },
        AgentEvent::OutputPreviews { turn_id, item_id, mut previews } => {
            previews.truncate(crate::session::conversation_preview::MAX_PREVIEWS);
            previews.retain(crate::session::conversation_preview::Preview::valid);
            AgentEvent::OutputPreviews { turn_id, item_id, previews }
        }
        AgentEvent::Title { title } => AgentEvent::Title {
            title: bound(&title, ITEM_TEXT_MAX_BYTES),
        },
        AgentEvent::Warning { message } => AgentEvent::Warning {
            message: bound(&message, ITEM_TEXT_MAX_BYTES),
        },
        AgentEvent::Error { message, fatal } => AgentEvent::Error {
            message: bound(&message, ITEM_TEXT_MAX_BYTES),
            fatal,
        },
        AgentEvent::Approval { request } => AgentEvent::Approval {
            request: cap_approval(request),
        },
        // Replay ignores the list, and its descriptions reach 100 KB per launch.
        AgentEvent::AvailableCommands { .. } => AgentEvent::AvailableCommands { commands: Vec::new() },
        other => other,
    }
}

fn cap_approval(mut request: ApprovalRequest) -> ApprovalRequest {
    if let Some(detail) = request.detail {
        request.detail = Some(bound(&detail, DETAIL_MAX_BYTES));
    }
    request.reason = request.reason.map(|text| bound(&text, DETAIL_MAX_BYTES));
    request.diff = request.diff.map(|text| bound(&text, ITEM_TEXT_MAX_BYTES));
    request.kind = match request.kind {
        ApprovalKind::Command { command, cwd } => ApprovalKind::Command {
            command: bound(&command, DETAIL_MAX_BYTES),
            cwd: bound(&cwd, DETAIL_MAX_BYTES),
        },
        ApprovalKind::FileChange { summary, paths } => ApprovalKind::FileChange {
            summary: bound(&summary, DETAIL_MAX_BYTES),
            paths: paths
                .into_iter()
                .map(|path| bound(&path, DETAIL_MAX_BYTES))
                .collect(),
        },
        ApprovalKind::Permissions { summary } => ApprovalKind::Permissions {
            summary: bound(&summary, DETAIL_MAX_BYTES),
        },
        ApprovalKind::UserInput { prompt, questions } => ApprovalKind::UserInput {
            prompt: bound(&prompt, DETAIL_MAX_BYTES),
            questions: questions
                .into_iter()
                .map(|q| crate::agent::InputQuestion {
                    id: bound(&q.id, DETAIL_MAX_BYTES),
                    header: bound(&q.header, DETAIL_MAX_BYTES),
                    question: bound(&q.question, ITEM_TEXT_MAX_BYTES),
                    options: q
                        .options
                        .into_iter()
                        .map(|opt| crate::agent::InputOption {
                            label: bound(&opt.label, DETAIL_MAX_BYTES),
                            description: bound(&opt.description, DETAIL_MAX_BYTES),
                        })
                        .collect(),
                    is_secret: q.is_secret,
                    is_other: q.is_other,
                    multi_select: q.multi_select,
                })
                .collect(),
        },
        ApprovalKind::Other { summary } => ApprovalKind::Other {
            summary: bound(&summary, DETAIL_MAX_BYTES),
        },
    };
    request
}

fn log_records(path: &Path) -> Result<impl Iterator<Item = Result<ThreadEvent, &'static str>>, &'static str> {
    let file = match File::open(path) {
        Ok(file) => Some(file),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(io(err)),
    };
    Ok(file.into_iter().flat_map(|file| BufReader::new(file).lines()).filter_map(|line| {
        match line {
            Ok(line) => serde_json::from_str(&line).ok().map(Ok),
            Err(error) => Some(Err(io(error))),
        }
    }))
}

pub(crate) fn has_records(base: &Path, thread_id: &str) -> Result<bool, &'static str> {
    Ok(log_records(&log_path(base, thread_id)?)?.next().transpose()?.is_some())
}

fn read_log(path: &Path) -> Result<Vec<ThreadEvent>, &'static str> {
    let mut out = log_records(path)?.collect::<Result<Vec<_>, _>>()?;
    order_generations(&mut out, |event| event);
    out.dedup_by(|a, b| a.seq == b.seq && a.event == b.event);
    Ok(out)
}

/// Sort each process generation independently, preserving append order across a
/// definite Exited -> Started boundary with a rolled back or repeated sequence.
#[derive(Default)]
pub(crate) struct ProcessGeneration {
    generation: usize,
    max_seq: u64,
    previous_exited: bool,
}

impl ProcessGeneration {
    pub(crate) fn observe(&mut self, event: &ThreadEvent) -> bool {
        self.observe_kind(
            event.seq,
            matches!(&event.event, AgentEvent::Exited { .. }),
            matches!(&event.event, AgentEvent::Started { .. }),
            matches!(&event.event, AgentEvent::Title { .. }),
        )
    }

    pub(crate) fn observe_other(&mut self, seq: u64) {
        self.observe_kind(seq, false, false, false);
    }

    pub(crate) fn interrupt(&mut self) {
        self.previous_exited = false;
    }

    pub(crate) fn generation(&self) -> usize {
        self.generation
    }

    fn observe_kind(&mut self, seq: u64, exited: bool, started: bool, title: bool) -> bool {
        let boundary = self.previous_exited && started && seq <= self.max_seq;
        if boundary {
            self.generation += 1;
            self.max_seq = seq;
        } else {
            self.max_seq = self.max_seq.max(seq);
        }
        if !title {
            self.previous_exited = exited;
        }
        boundary
    }
}

pub(crate) fn order_generations<T>(
    events: &mut [T],
    event: impl for<'a> Fn(&'a T) -> &'a ThreadEvent,
) {
    let mut start = 0;
    let mut process = ProcessGeneration::default();
    for index in 0..events.len() {
        let boundary = process.observe(event(&events[index]));
        if boundary {
            events[start..index].sort_by_key(|item| event(item).seq);
            start = index;
        }
    }
    events[start..].sort_by_key(|item| event(item).seq);
}

fn prune_file(path: &Path, cutoff: Timestamp) -> Result<u32, &'static str> {
    let records = read_log(path)?;
    if records.is_empty() {
        return Ok(0);
    }
    let keep: Vec<_> = records
        .iter()
        .filter(|event| event.at_ms >= cutoff)
        .cloned()
        .collect();
    let dropped = u32::try_from(records.len().saturating_sub(keep.len())).unwrap_or(u32::MAX);
    if dropped == 0 {
        return Ok(0);
    }
    if keep.is_empty() {
        fs::remove_file(path).map_err(io)?;
        return Ok(dropped);
    }
    let mut bytes = Vec::new();
    for event in &keep {
        let line = serde_json::to_string(event).map_err(|_| ENCODE)?;
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
    }
    let dir = path.parent().ok_or(OTHER)?;
    save_atomic(dir, path, &bytes)?;
    Ok(dropped)
}

fn list_logs(root: &Path) -> Result<Vec<PathBuf>, &'static str> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io(err)),
        };
        for entry in entries {
            let entry = entry.map_err(io)?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
                out.push(path);
            }
        }
    }
    Ok(out)
}

pub fn ensure_dir(dir: &Path) -> Result<(), &'static str> {
    if dir.exists() && !dir.is_dir() {
        return Err(NOT_DIR);
    }
    fs::create_dir_all(dir).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(io)?;
    }
    Ok(())
}

fn ensure_dir_once(dir: &Path, refresh: bool) -> Result<(), &'static str> {
    static READY: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
    {
        let mut ready = READY.lock().unwrap_or_else(|err| err.into_inner());
        if refresh {
            ready.remove(dir);
        } else if ready.contains(dir) {
            return Ok(());
        }
    }
    ensure_dir(dir)?;
    READY.lock().unwrap_or_else(|err| err.into_inner()).insert(dir.to_path_buf());
    Ok(())
}

fn open_append(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(file)
}

fn open_private(path: &Path) -> Result<File, &'static str> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path).map_err(io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(io)?;
    }
    Ok(file)
}

#[cfg(unix)]
fn publish(tmp: &Path, dest: &Path) -> Result<(), &'static str> {
    fs::rename(tmp, dest).map_err(io)
}

#[cfg(not(unix))]
fn publish(tmp: &Path, dest: &Path) -> Result<(), &'static str> {
    fs::rename(tmp, dest).map_err(io)
}

pub fn save_atomic(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), &'static str> {
    let tmp = dir.join(tmp_name());
    let result = (|| {
        let mut file = open_private(&tmp)?;
        file.write_all(bytes).map_err(io)?;
        file.sync_all().map_err(io)?;
        drop(file);
        publish(&tmp, dest)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn tmp_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(".events.{}.{n}.tmp", std::process::id())
}

#[cfg(test)]
mod tests;
