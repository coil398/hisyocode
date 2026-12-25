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
    !matches!(event,
        AgentEvent::Delta { .. }
        | AgentEvent::Item { phase: ItemPhase::Started | ItemPhase::Updated, .. }
        | AgentEvent::Item { kind: ItemKind::Hook { .. } | ItemKind::HookContext { .. }, .. }
        | AgentEvent::AvailableCommands { .. }
        | AgentEvent::Status { .. }
        | AgentEvent::Usage { .. }
        | AgentEvent::ReportedUsage { .. }
        | AgentEvent::ContextWindow { .. }
        | AgentEvent::RateLimits { .. }
    )
}

/// Store decoded bytes alongside the journal so image output does not consume the event window.
fn store_output_images(base: &Path, event: &mut AgentEvent) -> Result<(), &'static str> {
    use crate::conversation_image::{decode_base64, Format, ImageSource};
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
        if let Ok(file) = OpenOptions::new().write(true).open(&path) {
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
    mut file: File, mut find: impl FnMut(&[u8]) -> Option<T>,
) -> std::io::Result<Option<T>> {
    let mut offset = file.metadata()?.len();
    let mut block = [0; 16 * 1024];
    let mut line = Vec::new();
    while offset > 0 {
        let size = offset.min(block.len() as u64) as usize;
        offset -= size as u64;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut block[..size])?;
        let mut fragments = block[..size].rsplit(|byte| *byte == b'\n').peekable();
        while let Some(fragment) = fragments.next() {
            // A line can span several blocks. Keep its fragments in reverse byte order.
            line.extend(fragment.iter().rev());
            if offset > 0 && fragments.peek().is_none() {
                break;
            }
            line.reverse();
            if let Some(result) = find(&line) {
                return Ok(Some(result));
            }
            line.clear();
        }
    }
    Ok(None)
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
            previews.truncate(crate::conversation_preview::MAX_PREVIEWS);
            previews.retain(crate::conversation_preview::Preview::valid);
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
    out.sort_by_key(|event| event.seq);
    out.dedup_by(|a, b| a.seq == b.seq && a.event == b.event);
    Ok(out)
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
mod tests {
    use super::*;
    use crate::agent::{bound, ItemKind, ItemPhase, ThreadId, BOUND_MARKER};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "hisyocode-events-{name}-{n}-{nanos}-{}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn io_errors_name_the_cause() {
        use std::io::{Error, ErrorKind};
        #[cfg(unix)]
        assert_eq!(io(Error::from_raw_os_error(libc::ENOSPC)), FULL);
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL};

            for code in [ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL] {
                assert_eq!(io(Error::from_raw_os_error(code as i32)), FULL);
            }
        }
        assert_eq!(io(Error::from(ErrorKind::PermissionDenied)), DENIED);
        assert_eq!(io(Error::from(ErrorKind::ReadOnlyFilesystem)), READ_ONLY);
        assert_eq!(io(Error::from(ErrorKind::Other)), OTHER);
    }

    #[test]
    fn invalid_utf8_reports_a_corrupt_file() {
        let tmp = Tmp::new("utf8");
        let path = log_path(&tmp.0, "bad").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"\xff\xfe\n").unwrap();
        assert_eq!(load(&tmp.0, "bad").unwrap_err(), CORRUPT);
    }

    #[test]
    fn a_file_where_the_events_dir_should_be_is_named() {
        let tmp = Tmp::new("notdir");
        fs::create_dir_all(tmp.0.join(".hisyocode")).unwrap();
        fs::write(events_dir(&tmp.0), b"").unwrap();
        assert_eq!(append(&tmp.0, &ev("x", 1, 1, "a")).unwrap_err(), NOT_DIR);
    }

    fn ev(thread: &str, seq: u64, at: Timestamp, text: &str) -> ThreadEvent {
        ThreadEvent {
            thread_id: ThreadId(thread.to_string()),
            seq,
            at_ms: at,
            event: AgentEvent::Item {
                turn_id: "t".into(),
                item_id: "i".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::ToolCall,
                text: text.to_string(),
                    exit_code: None,
                    outcome: None,
                },
        }
    }

    fn turn_event(thread: &str, seq: u64, outcome: crate::agent::TurnOutcome) -> ThreadEvent {
        ThreadEvent {
            thread_id: ThreadId(thread.to_string()),
            seq,
            at_ms: seq,
            event: AgentEvent::TurnCompleted { turn_id: seq.to_string(), outcome },
        }
    }

    #[test]
    fn load_after_stops_at_cursor_and_joins_long_lines() {
        let tmp = Tmp::new("read-after");
        let path = log_path(&tmp.0, "tail").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = File::create(path).unwrap();
        // An older event beyond the scan boundary would otherwise be returned.
        writeln!(file, "{}", serde_json::to_string(&ev("tail", 99, 0, "old")).unwrap()).unwrap();
        file.write_all(&vec![b'x'; 4 * 1024 * 1024]).unwrap();
        writeln!(file).unwrap();
        writeln!(file, "{}", serde_json::to_string(&ev("tail", 5, 5, "cursor")).unwrap()).unwrap();
        let long = ev("tail", 6, 6, &"長い行".repeat(8000));
        writeln!(file, "{}", serde_json::to_string(&long).unwrap()).unwrap();
        let last = ev("tail", 7, 7, "end");
        write!(file, "{}", serde_json::to_string(&last).unwrap()).unwrap();
        drop(file);
        assert_eq!(load_after(&tmp.0, "tail", 5).unwrap(), vec![long, last]);
        assert!(load_after(&tmp.0, "tail", 7).unwrap().is_empty());
    }

    #[test]
    fn last_turn_error_uses_the_last_turn_outcome() {
        let tmp = Tmp::new("last-turn-error");
        append(tmp.0.as_path(), &turn_event("failed", 1, crate::agent::TurnOutcome::Failed { message: "broken".into() })).unwrap();
        assert_eq!(last_turn_error(&tmp.0, "failed").as_deref(), Some("broken"));

        append(tmp.0.as_path(), &turn_event("failed", 2, crate::agent::TurnOutcome::Completed)).unwrap();
        assert_eq!(last_turn_error(&tmp.0, "failed"), None);
    }

    #[test]
    fn last_turn_error_reads_a_long_log_tail() {
        let tmp = Tmp::new("last-turn-error-long");
        let text = "x".repeat(1024);
        for seq in 0..320 {
            append(tmp.0.as_path(), &ev("long", seq, seq, &text)).unwrap();
        }
        append(tmp.0.as_path(), &turn_event("long", 321, crate::agent::TurnOutcome::Failed { message: "tail failure".into() })).unwrap();
        let path = log_path(&tmp.0, "long").unwrap();
        assert!(fs::metadata(path).unwrap().len() > 300 * 1024);
        assert_eq!(last_turn_error(&tmp.0, "long").as_deref(), Some("tail failure"));
    }

    #[test]
    fn logged_activity_ignores_exit_and_falls_back_to_the_first_event() {
        let tmp = Tmp::new("activity");
        let notice = |thread: &str, seq, at_ms, event| ThreadEvent { thread_id: ThreadId(thread.into()), seq, at_ms, event };
        append(&tmp.0, &ev("used", 1, 10, "work")).unwrap();
        append(&tmp.0, &notice("used", 2, 90, AgentEvent::Exited { code: Some(0) })).unwrap();
        assert_eq!(logged_activity_at(&tmp.0, "used"), Some(10));

        append(&tmp.0, &notice("fresh", 1, 20, AgentEvent::Started { native_session_id: "n".into(), model: "m".into() })).unwrap();
        append(&tmp.0, &notice("fresh", 2, 80, AgentEvent::Exited { code: Some(0) })).unwrap();
        assert_eq!(logged_activity_at(&tmp.0, "fresh"), Some(20));

        // 末尾 256KB に会話がなければ、最初の行の時刻を使う。
        append(&tmp.0, &notice("long", 0, 30, AgentEvent::Started { native_session_id: "n".into(), model: "m".into() })).unwrap();
        for seq in 1..320 {
            append(&tmp.0, &notice("long", seq, 100 + seq, AgentEvent::Warning { message: "x".repeat(1024) })).unwrap();
        }
        assert!(fs::metadata(log_path(&tmp.0, "long").unwrap()).unwrap().len() > 300 * 1024);
        assert_eq!(logged_activity_at(&tmp.0, "long"), Some(30));
    }

    #[test]
    fn concurrent_appends_preserve_every_json_line() {
        let tmp = Tmp::new("concurrent");
        let base = tmp.0.as_path();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    for step in 0..16 {
                        let seq = step * 8 + worker;
                        append(base, &ev("shared", seq, seq, "message")).unwrap();
                    }
                });
            }
        });
        let ids: Vec<_> = load(base, "shared").unwrap().into_iter().map(|e| e.seq).collect();
        assert_eq!(ids, (0..128).collect::<Vec<_>>());
    }

    #[test]
    fn concurrent_prune_preserves_appended_events() {
        let tmp = Tmp::new("prune-concurrent");
        let base = tmp.0.as_path();
        let now = 2 * DAY_MS;
        let retention = Retention { days: 1 };
        let barrier = std::sync::Barrier::new(2);
        for thread in ["expired", "mixed"] {
            for seq in 0..64 {
                append(base, &ev(thread, seq, 1, "old")).unwrap();
            }
        }
        append(base, &ev("mixed", 64, now, "kept")).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                for seq in 65..129 {
                    for thread in ["expired", "mixed"] {
                        append(base, &ev(thread, seq, now, "new")).unwrap();
                    }
                }
            });
            barrier.wait();
            assert_eq!(prune(base, now, retention).unwrap(), 128);
        });
        for (thread, first) in [("expired", 65), ("mixed", 64)] {
            let ids: Vec<_> = load(base, thread).unwrap().into_iter().map(|event| event.seq).collect();
            assert_eq!(ids, (first..129).collect::<Vec<_>>());
        }
    }

    #[test]
    fn stream_updates_defer_sync_to_durability_boundaries() {
        use crate::agent::{DeltaStream, HookStatus, ItemKind, RateLimitSnapshot, RunStatus, TurnOutcome};
        use crate::session::{ContextWindow, HookContext, TokenUsage};

        let item = |phase| AgentEvent::Item {
            turn_id: "turn".into(), item_id: "item".into(), phase,
            kind: ItemKind::AgentMessage, text: "hello".into(), exit_code: None, outcome: None,
        };
        let hook = |phase, status| AgentEvent::Item {
            turn_id: "turn".into(), item_id: "hook".into(), phase,
            kind: ItemKind::Hook { event: "PreToolUse".into(), label: "hook".into(), status, source: None, duration_ms: None },
            text: String::new(), exit_code: None, outcome: None,
        };
        for event in [
            AgentEvent::Delta {
                turn_id: "turn".into(), item_id: "item".into(), stream: DeltaStream::Message, text: "hello".into(),
            },
            item(ItemPhase::Updated),
            AgentEvent::Status { status: RunStatus::Running },
            AgentEvent::Usage { usage: TokenUsage::default() },
            AgentEvent::ReportedUsage { records: Vec::new() },
            AgentEvent::ContextWindow { context: ContextWindow { used: 1, max: None, auto_compact_threshold: None } },
            AgentEvent::RateLimits { snapshot: RateLimitSnapshot { windows: Vec::new(), plan: None } },
            AgentEvent::AvailableCommands { commands: Vec::new() },
            item(ItemPhase::Started),
            hook(ItemPhase::Started, HookStatus::Running),
            hook(ItemPhase::Completed, HookStatus::Succeeded),
            HookContext { event: "SessionStart".into(), text: "context".into() }.into_event("turn", "context".into()),
        ] {
            assert!(!should_sync_event(&event), "{event:?}");
        }

        for event in [
            AgentEvent::Started { native_session_id: "native".into(), model: "model".into() },
            AgentEvent::TurnStarted { turn_id: "turn".into() },
            AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
            AgentEvent::TurnReverted { before_turn_id: "turn".into(), native_session_id: None },
            AgentEvent::ApprovalResolved { approval_id: "approval".into(), decision: None },
            AgentEvent::Title { title: "title".into() },
            AgentEvent::Error { message: "error".into(), fatal: true },
            AgentEvent::Exited { code: Some(0) },
            AgentEvent::OutputImages { turn_id: "turn".into(), item_id: "item".into(), images: Vec::new(), tool: false },
            item(ItemPhase::Completed),
        ] {
            assert!(should_sync_event(&event), "{event:?}");
        }
    }

    #[test]
    fn syncing_one_thread_does_not_hold_back_another() {
        let tmp = Tmp::new("sync-unlocked");
        let base = tmp.0.as_path();
        std::thread::scope(|scope| {
            append_with(base, &ev("slow", 1, 1, "synced"), |file| {
                let (done, wait) = std::sync::mpsc::channel();
                scope.spawn(move || done.send(append(base, &ev("other", 1, 1, "written"))).unwrap());
                wait.recv_timeout(std::time::Duration::from_secs(5))
                    .expect("another thread's append waits for the sync").unwrap();
                file.sync_all()
            }).unwrap();
        });
        assert_eq!(load(base, "slow").unwrap().len(), 1);
        assert_eq!(load(base, "other").unwrap().len(), 1);
    }

    #[test]
    fn command_lists_leave_an_empty_row_in_the_journal() {
        let tmp = Tmp::new("commands");
        let commands = (0..300).map(|index| crate::agent::SlashCommand {
            name: format!("command-{index}"), description: "説明".repeat(100),
        }).collect();
        let mut event = ev("cmds", 1, 1, "");
        event.event = AgentEvent::AvailableCommands { commands };
        append(&tmp.0, &event).unwrap();
        assert!(fs::metadata(log_path(&tmp.0, "cmds").unwrap()).unwrap().len() < 1024);
        let rows = load(&tmp.0, "cmds").unwrap();
        assert_eq!((rows[0].seq, &rows[0].event), (1, &AgentEvent::AvailableCommands { commands: Vec::new() }));
    }

    #[test]
    fn append_recovers_a_removed_directory() {
        let tmp = Tmp::new("recreate");
        let event = ev("nested/s", 1, 10, "small");
        append(&tmp.0, &event).unwrap();
        fs::remove_dir_all(events_dir(&tmp.0)).unwrap();

        append(&tmp.0, &event).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let path = log_path(&tmp.0, "nested/s").unwrap();
            assert_eq!(fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            append(&tmp.0, &event).unwrap();
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(load(&tmp.0, "nested/s").unwrap(), vec![event]);

        fs::remove_dir_all(tmp.0.join(".hisyocode")).unwrap();
        let event = ev("nested/s", 2, 20, "recreated");
        append(&tmp.0, &event).unwrap();
        assert_eq!(load(&tmp.0, "nested/s").unwrap(), vec![event]);
    }

    #[test]
    fn append_round_trip_and_caps_tool_output() {
        let tmp = Tmp::new("cap");
        let long = "a".repeat(ITEM_TEXT_MAX_BYTES + 32);
        append(tmp.0.as_path(), &ev("codex/s1", 1, 10, &long)).unwrap();
        let window = since(tmp.0.as_path(), "codex/s1", 0).unwrap();
        assert_eq!(window.events.len(), 1);
        assert!(!window.truncated);
        let AgentEvent::Item { text, .. } = &window.events[0].event else {
            panic!("item");
        };
        assert_eq!(*text, bound(&long, ITEM_TEXT_MAX_BYTES));
        assert!(text.ends_with(BOUND_MARKER));
        assert!(text.len() <= ITEM_TEXT_MAX_BYTES);
        let path = log_path(tmp.0.as_path(), "codex/s1").unwrap();
        assert!(path.ends_with("events/codex/s1.jsonl"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn since_marks_truncation_when_the_window_is_exceeded() {
        let tmp = Tmp::new("window");
        let total = EVENT_RING + 3;
        for seq in 1..=total as u64 {
            append(tmp.0.as_path(), &ev("h-1", seq, seq, "ok")).unwrap();
        }
        let window = since(tmp.0.as_path(), "h-1", 0).unwrap();
        assert!(window.truncated);
        assert_eq!(window.events.len(), EVENT_RING);
        assert_eq!(window.events[0].seq, (total as u64) - EVENT_RING as u64 + 1);
        let tail = since(tmp.0.as_path(), "h-1", total as u64 - 2).unwrap();
        assert!(!tail.truncated);
        assert_eq!(tail.events.len(), 2);
    }

    #[test]
    fn prune_drops_rows_older_than_retention() {
        let tmp = Tmp::new("prune");
        let now = 100 * DAY_MS;
        append(tmp.0.as_path(), &ev("s", 1, now - 91 * DAY_MS, "old")).unwrap();
        append(tmp.0.as_path(), &ev("s", 2, now - 10 * DAY_MS, "new")).unwrap();
        let dropped = prune(tmp.0.as_path(), now, Retention::default()).unwrap();
        assert_eq!(dropped, 1);
        let window = since(tmp.0.as_path(), "s", 0).unwrap();
        assert_eq!(window.events.len(), 1);
        assert_eq!(window.events[0].seq, 2);
    }

    #[test]
    fn prune_leaves_recent_journals_without_waiting_for_writers() {
        let tmp = Tmp::new("prune-recent");
        let now = 100 * DAY_MS;
        append(&tmp.0, &ev("s", 1, now - 10 * DAY_MS, "new")).unwrap();
        let _writer = write_lease(&tmp.0).unwrap();
        let base = tmp.0.clone();
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || { let _ = done.send(prune(&base, now, Retention::default())); });
        assert_eq!(wait.recv_timeout(std::time::Duration::from_secs(5)), Ok(Ok(0)));
    }

    #[test]
    fn rejects_escaping_thread_ids_and_skips_corrupt_lines() {
        assert_eq!(log_path(Path::new("/tmp"), "../x"), Err(INVALID));
        assert_eq!(log_path(Path::new("/tmp"), "a/../b"), Err(INVALID));
        let tmp = Tmp::new("corrupt");
        append(tmp.0.as_path(), &ev("ok", 1, 1, "one")).unwrap();
        let path = log_path(tmp.0.as_path(), "ok").unwrap();
        let mut raw = fs::read_to_string(&path).unwrap();
        raw.push_str("{not json}\n");
        fs::write(&path, raw).unwrap();
        append(tmp.0.as_path(), &ev("ok", 2, 2, "two")).unwrap();
        let window = since(tmp.0.as_path(), "ok", 0).unwrap();
        assert_eq!(
            window.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }
}
