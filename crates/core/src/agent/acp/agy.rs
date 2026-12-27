use super::*;

const AGY_TRANSCRIPT_READ_MAX: u64 = 1024 * 1024;

const AGY_TRANSCRIPT_SYNC_MAX: u64 = 32 * 1024 * 1024;

const AGY_TRANSCRIPT_LINE_MAX: usize = 1024 * 1024;

#[derive(Default)]
pub(super) struct AgyStopHookWatcher {
    pub(super) native_id: Option<String>,
    pub(super) path: Option<PathBuf>,
    pub(super) offset: u64,
    pub(super) read_offset: u64,
    pub(super) pending: Vec<u8>,
    pub(super) discarding_line: bool,
    pub(super) discarded_line_bytes: u64,
    pub(super) seen: HashSet<String>,
}

pub(super) fn agy_transcript_path(location: &Location, native_id: &str) -> Option<PathBuf> {
    if native_id.is_empty() || native_id.chars().any(|character| matches!(character, '/' | '\\' | '.')) {
        return None;
    }
    let home = match location {
        Location::Native => crate::sys::home_dir(),
        Location::Wsl { distro } => {
            let home = location::wsl_home_cached(distro).ok()?;
            PathBuf::from(location::wsl_unc(&home, distro).ok()?)
        }
    };
    Some(home.join(".gemini/antigravity-cli/brain").join(native_id)
        .join(".system_generated/logs/transcript.jsonl"))
}

pub(super) fn agy_stop_hook_file_len(location: &Location, native_id: &str) -> Option<u64> {
    match std::fs::metadata(agy_transcript_path(location, native_id)?) {
        Ok(metadata) => Some(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(_) => None,
    }
}

pub(super) fn extract_agy_stop_hook_reason(content: &str) -> Option<String> {
    let content = if let Some(start) = content.rfind("<SYSTEM_MESSAGE>") {
        let inner = &content[start + "<SYSTEM_MESSAGE>".len()..];
        inner.find("</SYSTEM_MESSAGE>").map_or(inner, |end| &inner[..end])
    } else {
        content
    };
    let content = content.trim();
    let reason = content.strip_prefix("Stop hook blocked termination:")?.trim();
    Some(bound(reason, ITEM_TEXT_MAX_BYTES))
}

pub(super) fn sync_agy_stop_hook(
    watcher: &mut AgyStopHookWatcher,
    location: &Location,
    state: &Arc<Mutex<LiveState>>,
    events: &Sender<AgentEvent>,
) {
    let (native_id, baseline) = {
        let state = lock(state);
        (state.native_id.clone(), state.agy_stop_baseline.clone())
    };
    let Some(native_id) = native_id else { return };
    let native_id_changed = watcher.native_id.as_deref() != Some(&native_id);
    if native_id_changed || watcher.path.is_none() {
        let Some(path) = agy_transcript_path(location, &native_id) else { return };
        watcher.path = Some(path);
    }
    if native_id_changed {
        let path = watcher.path.as_ref().expect("transcript path was resolved");
        watcher.offset = baseline.as_ref().filter(|(id, _)| id == &native_id).map_or_else(
            || std::fs::metadata(&path).map_or(0, |metadata| metadata.len()),
            |(_, offset)| *offset,
        );
        watcher.read_offset = watcher.offset;
        watcher.native_id = Some(native_id);
        watcher.pending.clear();
        watcher.discarding_line = false;
        watcher.discarded_line_bytes = 0;
        watcher.seen.clear();
    }
    let Some(path) = watcher.path.as_ref() else { return };
    let Ok(metadata) = std::fs::metadata(path) else { return };
    let len = metadata.len();
    if len == watcher.read_offset { return; }
    if len < watcher.read_offset {
        watcher.offset = 0;
        watcher.read_offset = 0;
        watcher.pending.clear();
        watcher.discarding_line = false;
        watcher.discarded_line_bytes = 0;
    }
    let Ok(mut file) = std::fs::File::open(path) else { return };
    if file.seek(SeekFrom::Start(watcher.read_offset)).is_err() { return; }
    let mut records = Vec::new();
    let mut synced_bytes = 0;
    while watcher.read_offset < len && synced_bytes < AGY_TRANSCRIPT_SYNC_MAX {
        let chunk_len = AGY_TRANSCRIPT_READ_MAX.min(AGY_TRANSCRIPT_SYNC_MAX - synced_bytes);
        let mut bytes = Vec::with_capacity(chunk_len as usize);
        if (&mut file).take(chunk_len).read_to_end(&mut bytes).is_err() { break; }
        if bytes.is_empty() { break; }
        let bytes_read = bytes.len() as u64;
        watcher.read_offset = watcher.read_offset.saturating_add(bytes_read);
        synced_bytes = synced_bytes.saturating_add(bytes_read);
        watcher.pending.extend_from_slice(&bytes);
        loop {
            if watcher.discarding_line {
                let Some(end) = watcher.pending.iter().position(|byte| *byte == b'\n') else {
                    watcher.discarded_line_bytes = watcher.discarded_line_bytes.saturating_add(watcher.pending.len() as u64);
                    watcher.pending.clear();
                    break;
                };
                watcher.pending.drain(..=end);
                watcher.offset = watcher.offset.saturating_add(watcher.discarded_line_bytes).saturating_add(end as u64 + 1);
                watcher.discarded_line_bytes = 0;
                watcher.discarding_line = false;
                continue;
            }
            let Some(end) = watcher.pending.iter().position(|byte| *byte == b'\n') else {
                if watcher.pending.len() > AGY_TRANSCRIPT_LINE_MAX {
                    watcher.discarded_line_bytes = watcher.pending.len() as u64;
                    watcher.pending.clear();
                    watcher.discarding_line = true;
                }
                break;
            };
            let line: Vec<_> = watcher.pending.drain(..=end).collect();
            let line_start = watcher.offset;
            watcher.offset = watcher.offset.saturating_add(line.len() as u64);
            if line.len() > AGY_TRANSCRIPT_LINE_MAX { continue; }
            if let Ok(record) = serde_json::from_slice::<Value>(&line[..line.len().saturating_sub(1)]) {
                if record.get("type").and_then(Value::as_str) == Some("SYSTEM_MESSAGE") {
                    if let Some(reason) = record.get("content").and_then(Value::as_str).and_then(extract_agy_stop_hook_reason) {
                        let key = record.get("step_index").and_then(Value::as_u64)
                            .map(|step| format!("step:{step}"))
                            .unwrap_or_else(|| format!("offset:{line_start}"));
                        if watcher.seen.insert(key.clone()) {
                            records.push((key, reason));
                        }
                    }
                }
            }
        }
    }
    for (key, reason) in records {
        dlog::kv("agy.stop-hook.continuation", &[
            ("session", watcher.native_id.as_deref().unwrap_or("")),
            ("key", &key),
            ("reason_bytes", &reason.len().to_string()),
        ]);
        let turn_id = {
            let state = lock(state);
            state.turn.as_ref().map(|turn| turn.id.clone())
                .or_else(|| state.native_id.clone()).unwrap_or_default()
        };
        let _ = events.send(AgentEvent::Item {
            turn_id,
            item_id: format!("agy-stop-hook:{key}"),
            phase: ItemPhase::Completed,
            kind: ItemKind::Hook {
                event: "Stop".into(),
                label: "Stop".into(),
                status: super::super::HookStatus::Blocked,
                source: None,
                duration_ms: None,
            },
            text: reason,
            exit_code: None,
            outcome: None,
        });
    }
}

pub(super) fn agy_exit_reason(pid: u32, location: &location::Location) -> Option<String> {
    let home = crate::sys::home_dir();
    let log_dir = home.join(".gemini/antigravity-cli/log");
    match location {
        location::Location::Wsl { distro } if cfg!(windows) => {
            let command = format!(
                "cat ~/.gemini/antigravity-cli/log/acp-server-*-{pid}.log 2>/dev/null | tail -c 65536"
            );
            let output = crate::sys::cmd("wsl.exe")
                .args(["-d", distro, "--exec", "sh", "-lc", &command])
                .output()
                .ok()?;
            output.status.success()
                .then(|| agy_reason_from_log(&String::from_utf8_lossy(&output.stdout)))
                .flatten()
        }
        _ => agy_log_reason(&log_dir, pid),
    }
}

fn latest_agy_log(dir: &Path, pid: u32) -> Option<PathBuf> {
    let suffix = format!("-{pid}.log");
    std::fs::read_dir(dir).ok()?.filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("acp-server-") && entry.file_name().to_string_lossy().ends_with(&suffix))
        .max_by_key(|entry| entry.metadata().and_then(|meta| meta.modified()).ok())
        .map(|entry| entry.path())
}

pub(super) fn agy_log_reason(dir: &Path, pid: u32) -> Option<String> {
    let path = latest_agy_log(dir, pid)?;
    let mut file = std::fs::File::open(path).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(65_536);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.take(65_536).read_to_end(&mut tail).ok()?;
    agy_reason_from_log(&String::from_utf8_lossy(&tail))
}

fn agy_reason_from_log(log: &str) -> Option<String> {
    let mut errors: Vec<_> = log.lines().rev().filter_map(|line| {
        let line = line.trim_start();
        let (prefix, message) = line.split_once("] ")?;
        let stamp = prefix.split_whitespace().next()?.as_bytes();
        (stamp.len() == 5 && matches!(stamp[0], b'E' | b'F')
            && stamp[1..].iter().all(u8::is_ascii_digit))
            .then_some(message.trim())
            .filter(|message| !message.is_empty())
    }).take(5).collect();
    errors.reverse();
    (!errors.is_empty()).then(|| errors.join("\n"))
}
