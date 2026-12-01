use serde::Serialize;
use serde_json::{json, Value};
use std::backtrace::Backtrace;
use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_BYTES: u64 = 48 * 1024 * 1024;
const LINE_MAX: usize = 8_000;
const UI_SUMMARY_LIMIT: usize = 100;
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);

static WRITE: Mutex<()> = Mutex::new(());
static LAST_SWEEP: Mutex<Option<Instant>> = Mutex::new(None);
static WRITER: OnceLock<Option<mpsc::SyncSender<LogWrite>>> = OnceLock::new();
static DROPPED: AtomicUsize = AtomicUsize::new(0);

enum LogWrite {
    Entry { at: u128, kind: String, fields: Vec<(String, String)> },
    Flush(mpsc::Sender<()>),
}

/// The desktop enables this before creating any views. Short-lived CLI commands
/// continue to write immediately so they can exit without a separate flush.
pub fn start_background_writer() {
    WRITER.get_or_init(|| {
        let (sender, writes) = mpsc::sync_channel(1024);
        std::thread::Builder::new().name("dlog-writer".into()).spawn(move || {
            while let Ok(write) = writes.recv() {
                let dropped = DROPPED.swap(0, Ordering::Relaxed);
                if dropped != 0 {
                    write_entry(now_ms(), "dlog.queue_full", [("dropped", dropped.to_string().as_str())]);
                }
                match write {
                    LogWrite::Entry { at, kind, fields } => {
                        write_entry(at, &kind, fields.iter().map(|(key, value)| (key.as_str(), value.as_str())));
                    }
                    LogWrite::Flush(done) => { let _ = done.send(()); }
                }
            }
        }).ok()?;
        Some(sender)
    });
}

pub fn flush() {
    if let Some(writer) = WRITER.get().and_then(Option::as_ref) {
        let (done, wait) = mpsc::channel();
        if writer.send(LogWrite::Flush(done)).is_ok() {
            let _ = wait.recv();
        }
    }
}

pub fn install_panic_hook() {
    install_panic_hook_at(dir());
}

fn install_panic_hook_at(dir: PathBuf) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        record_panic(&dir, info);
        default_hook(info);
    }));
}

fn record_panic(dir: &Path, info: &PanicHookInfo<'_>) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let pid = std::process::id();
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("<unnamed>");
    let message = info.payload_as_str().unwrap_or("<non-string panic payload>");
    let location = info.location().map_or_else(
        || "<unknown>".into(),
        |loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()),
    );
    let backtrace = Backtrace::force_capture();
    if fs::create_dir_all(dir).is_err() {
        return;
    }

    // A panic can interrupt logging itself or abort before any buffered output is flushed.
    // Append a complete JSON line without taking the logger's locks or running log rotation.
    let mut line = json!({
        "kind": "panic", "at": now.as_millis(), "pid": pid, "thread": name,
        "message": message, "location": location, "backtrace": backtrace.to_string(),
    })
    .to_string();
    line.push('\n');
    let log_path = dir.join(format!("{}.jsonl", day(now)));
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = file.write_all(line.as_bytes());
        let _ = file.sync_all();
    }

    let crash_path = dir.join(format!("crash-{}-{pid}.txt", now.as_nanos()));
    if let Ok(mut file) = fs::OpenOptions::new().write(true).create_new(true).open(crash_path) {
        let _ = writeln!(
            file,
            "panic in {name} (pid {pid}) at {location}\n{message}\n\n{backtrace}"
        );
        let _ = file.sync_all();
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Stat {
    pub dir: String,
    pub bytes: u64,
    pub files: u32,
    pub keep_days: u32,
    pub max_mb: u32,
}

pub fn boot() {
    kv("boot", &[("v", env!("CARGO_PKG_VERSION"))]);
    sweep();
}

pub fn kv(kind: &str, fields: &[(&str, &str)]) {
    let at = now_ms();
    if let Some(writer) = WRITER.get().and_then(Option::as_ref) {
        let fields = fields.iter().map(|&(key, value)| {
            (key.into(), if skip_key(key) { "…".into() } else { clip(value, 400) })
        }).collect();
        if matches!(writer.try_send(LogWrite::Entry { at, kind: kind.into(), fields }), Err(mpsc::TrySendError::Full(_))) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        write_entry(at, kind, fields.iter().copied());
    }
}

fn write_entry<'a>(at: u128, kind: &str, fields: impl IntoIterator<Item = (&'a str, &'a str)>) {
    let mut entry = json!({ "at": at, "kind": kind });
    if let Some(map) = entry.as_object_mut() {
        for (key, value) in fields {
            let value = if skip_key(key) { "…".into() } else { clip(value, 400) };
            map.insert(key.into(), Value::String(value));
        }
    }
    write_line(&entry);
}


pub struct SlowOperation {
    span: &'static str,
    start: Instant,
}

pub fn slow(span: &'static str) -> SlowOperation {
    SlowOperation { span, start: Instant::now() }
}

impl Drop for SlowOperation {
    fn drop(&mut self) {
        let elapsed = self.start.elapsed();
        if elapsed > Duration::from_millis(50) {
            kv("operation.slow", &[("span", self.span), ("ms", &elapsed.as_millis().to_string())]);
        }
    }
}

pub fn err(where_: &str, msg: &str) {
    kv("err", &[("where", where_), ("msg", msg)]);
}

pub fn ok_err(kind: &str, r: &Result<impl Sized, String>) {
    match r {
        Ok(_) => kv(kind, &[("ok", "1")]),
        Err(e) => kv(kind, &[("ok", "0"), ("err", e)]),
    }
}

pub fn agents(n: usize, running: usize, waiting: usize, remote: usize, ms: u128) {
    kv(
        "scan",
        &[
            ("n", &n.to_string()),
            ("running", &running.to_string()),
            ("waiting", &waiting.to_string()),
            ("remote", &remote.to_string()),
            ("ms", &ms.to_string()),
        ],
    );
}

pub fn stat() -> Stat {
    flush();
    maybe_sweep();
    let dir = dir();
    let mut bytes = 0u64;
    let mut files = 0u32;
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                continue;
            }
            files += 1;
            bytes += fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        }
    }
    let audit = home().join(".hisyocode/audit.jsonl");
    if let Ok(m) = fs::metadata(&audit) {
        bytes += m.len();
        if m.len() > 0 {
            files += 1;
        }
    }
    Stat {
        dir: dir.to_string_lossy().into(),
        bytes,
        files,
        keep_days: 7,
        max_mb: (MAX_BYTES / (1024 * 1024)) as u32,
    }
}

pub fn clear() -> Stat {
    flush();
    let _g = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(rd) = fs::read_dir(dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                let _ = fs::remove_file(p);
            }
        }
    }
    let _ = fs::write(home().join(".hisyocode/audit.jsonl"), "");
    drop(_g);
    stat()
}

pub fn open() -> Result<(), String> {
    let d = dir();
    let _ = fs::create_dir_all(&d);
    crate::sys::open_path(&d)
}

pub fn tail(n: usize) -> String {
    tail_where(n, |_| true)
}

pub(crate) fn feedback_tail(n: usize) -> String {
    tail_where(n, feedback_log_line)
}

fn feedback_log_line(line: &str) -> bool {
    serde_json::from_str::<Value>(line).is_ok_and(|entry| {
        entry["kind"].as_str().is_some_and(|kind| {
            !matches!(kind, "panic" | "webview.error") && !kind.starts_with("ime.")
        })
    })
}

fn tail_where(n: usize, include: impl Fn(&str) -> bool) -> String {
    flush();
    let d = dir();
    let mut files: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = fs::read_dir(&d) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                files.push(p);
            }
        }
    }
    let last = files.iter()
        .filter(|path| path.file_name().is_some_and(|name| name != "log.jsonl"))
        .max()
        .or_else(|| files.last());
    let Some(last) = last else {
        return String::new();
    };
    let raw = fs::read_to_string(last).unwrap_or_default();
    let lines: Vec<&str> = raw.lines().rev().filter(|line| include(line)).take(n).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// 診断ログだけを `dest` にコピーする。テレメトリは送らない。他ツールのファイルは含めない。
pub fn export(dest: &std::path::Path) -> Result<Stat, String> {
    flush();
    maybe_sweep();
    if dest.exists() && !dest.is_dir() {
        return Err("エクスポート先はフォルダ".into());
    }
    fs::create_dir_all(dest).map_err(|err| err.to_string())?;
    let mut copied = 0u32;
    let mut logs = Vec::new();
    if let Ok(rd) = fs::read_dir(dir()) {
        for entry in rd.flatten() {
            let src = entry.path();
            if src.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(name) = src.file_name() else { continue };
            let copy = dest.join(name);
            fs::copy(&src, &copy).map_err(|err| err.to_string())?;
            logs.push(copy);
            copied += 1;
        }
    }
    let audit = home().join(".hisyocode/audit.jsonl");
    if audit.is_file() {
        fs::copy(&audit, dest.join("audit.jsonl")).map_err(|err| err.to_string())?;
        copied += 1;
    }
    if copied == 0 {
        fs::write(dest.join("empty.txt"), b"").map_err(|err| err.to_string())?;
    }
    logs.sort();
    let summary = ui_timing_summary(&logs).map_err(|err| err.to_string())?;
    fs::write(dest.join("ui-timing-summary.json"), summary).map_err(|err| err.to_string())?;
    Ok(stat())
}

fn ui_timing_summary(logs: &[PathBuf]) -> std::io::Result<Vec<u8>> {
    let mut stalls = VecDeque::new();
    let mut spans = VecDeque::new();
    for path in logs {
        for line in BufReader::new(fs::File::open(path)?).lines() {
            let line = line?;
            let Ok(entry) = serde_json::from_str::<Value>(&line) else { continue };
            let kind = entry["kind"].as_str().unwrap_or_default();
            let rows = match kind {
                "ui.stall" | "ui.stall.end" => &mut stalls,
                "ui.span" => &mut spans,
                _ => continue,
            };
            let Some(ms) = entry["ms"].as_str().and_then(|ms| ms.parse::<u64>().ok()) else { continue };
            if rows.len() == UI_SUMMARY_LIMIT {
                rows.pop_front();
            }
            rows.push_back(json!({
                "kind": kind, "at": entry["at"], "pid": entry["pid"],
                "span": entry["span"], "ms": ms,
            }));
        }
    }
    let worst = |rows: &VecDeque<Value>| rows.iter().filter_map(|row| row["ms"].as_u64()).max();
    Ok(serde_json::to_vec_pretty(&json!({
        "limitPerCategory": UI_SUMMARY_LIMIT,
        "stallCount": stalls.iter().filter(|entry| entry["kind"] == "ui.stall").count(),
        "worstStallMs": worst(&stalls),
        "worstSpanMs": worst(&spans),
        "stalls": stalls,
        "spans": spans,
    }))?)
}

pub fn maybe_sweep() {

    let mut g = LAST_SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(at) = *g {
        if at.elapsed() < SWEEP_EVERY {
            return;
        }
    }
    *g = Some(Instant::now());
    drop(g);
    sweep();
}

pub fn sweep() {
    let home = home();
    sweep_at(&home);
}

fn sweep_at(home: &Path) {
    let base = home.join(".hisyocode");
    let dir = base.join("debug");
    if [&base, &dir].into_iter().any(|path| {
        !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !crate::storage::is_redirect(&meta))
    }) {
        return;
    }
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let now = SystemTime::now();
    let current = format!("{}.jsonl", day(now.duration_since(UNIX_EPOCH).unwrap_or_default()));
    let mut total = 0u64;
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if !name.to_str().is_some_and(is_debug_log_name) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if !meta.is_file() || crate::storage::is_redirect(&meta) {
            continue;
        }
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        if name == current.as_str() {
            total = total.saturating_add(meta.len());
        } else if now.duration_since(modified).unwrap_or_default() > KEEP {
            remove_old_log(home, &base, &path, meta.len(), "debug_log_age");
        } else {
            total = total.saturating_add(meta.len());
            files.push((modified, meta.len(), path));
        }
    }
    files.sort_by_key(|(t, _, _)| *t);
    for (_, bytes, path) in files {
        if total <= MAX_BYTES {
            break;
        }
        if remove_old_log(home, &base, &path, bytes, "debug_log_size_limit") {
            total = total.saturating_sub(bytes);
        }
    }
}

pub(crate) fn is_old_log_name(name: &str) -> bool {
    let current = day(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default());
    is_debug_log_name(name) && name.strip_suffix(".jsonl") != Some(current.as_str())
}

fn is_debug_log_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jsonl") else { return false };
    if stem == "log" {
        return true;
    }
    let date = stem.as_bytes();
    date.len() == 10 && date.iter().enumerate().all(|(index, byte)| {
        if matches!(index, 4 | 7) { *byte == b'-' } else { byte.is_ascii_digit() }
    })
}

fn remove_old_log(home: &Path, base: &Path, path: &Path, bytes: u64, reason: &str) -> bool {
    let relative = path.strip_prefix(base).expect("log file under storage root");
    match remove_storage_file(home, path, relative, bytes, "この PC", reason) {
        Ok(removed) => removed,
        Err(err) => {
            eprintln!("storage.remove_log_error path={relative:?} error={err}");
            false
        }
    }
}

pub(crate) fn remove_storage_file(
    home: &Path,
    path: &Path,
    relative: &Path,
    bytes: u64,
    location: &str,
    reason: &str,
) -> io::Result<bool> {
    let _guard = WRITE.lock().unwrap_or_else(|err| err.into_inner());
    let base = home.join(".hisyocode");
    let dir = base.join("debug");
    for directory in [&base, &dir] {
        match fs::symlink_metadata(directory) {
            Ok(meta) if meta.is_dir() && !crate::storage::is_redirect(&meta) => {}
            Ok(_) => return Err(io::Error::other("debug log directory is redirected or not a directory")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => fs::create_dir_all(directory)?,
            Err(err) => return Err(err),
        }
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let log_path = dir.join(format!("{}.jsonl", day(now)));
    if fs::symlink_metadata(&log_path).is_ok_and(|meta| crate::storage::is_redirect(&meta)) {
        return Err(io::Error::other("debug log file is redirected"));
    }
    let mut log = fs::OpenOptions::new().create(true).append(true).open(log_path)?;
    let mut entry = json!({
        "at": now.as_millis(), "kind": "storage.remove_attempt",
        "location": location, "path": relative.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"),
        "bytes": bytes, "reason": reason,
    });
    // Record the path before removing it. If the log cannot be written, leave the file in place.
    writeln!(log, "{entry}")?;
    let removed = fs::remove_file(path);
    entry["kind"] = json!(if removed.is_ok() { "storage.removed" } else { "storage.remove_failed" });
    if let Err(err) = &removed {
        entry["error"] = json!(err.to_string());
    }
    writeln!(log, "{entry}")?;
    Ok(removed.is_ok())
}

fn write_line(v: &Value) {
    maybe_sweep();
    let mut s = v.to_string();
    if s.len() > LINE_MAX {
        let n = s.floor_char_boundary(LINE_MAX);
        s.truncate(n);
    }
    let _g = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let dir = dir();
    let _ = fs::create_dir_all(&dir);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let path = dir.join(format!("{}.jsonl", day(now)));
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        s.push('\n');
        let _ = f.write_all(s.as_bytes());
    }
}

pub fn dir() -> PathBuf {
    home().join(".hisyocode/debug")
}

fn home() -> PathBuf {
    crate::sys::home_dir()
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn day(now: Duration) -> String {
    crate::sys::utc_timestamp(now.as_millis() as u64)[..10].to_owned()
}

fn clip(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= n {
        return t.into();
    }
    t.chars().take(n).collect::<String>() + "…"
}

fn skip_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    k.contains("token")
        || k.contains("secret")
        || k.contains("password")
        || k.contains("refresh")
        || k == "key"
        || k.ends_with("_key")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_logs_deletions_and_keeps_the_active_and_audit_logs() {
        let home = tempfile::tempdir().unwrap();
        let base = home.path().join(".hisyocode");
        let debug = base.join("debug");
        fs::create_dir_all(&debug).unwrap();
        let old_time = SystemTime::now() - KEEP - Duration::from_secs(600);
        let active = debug.join(format!("{}.jsonl", day(SystemTime::now().duration_since(UNIX_EPOCH).unwrap())));
        let stale = debug.join("2020-01-01.jsonl");
        let audit = base.join("audit.jsonl");
        for path in [&active, &stale, &audit] {
            let mut file = fs::File::create(path).unwrap();
            writeln!(file, "{{}}").unwrap();
            file.set_times(fs::FileTimes::new().set_modified(old_time)).unwrap();
        }
        sweep_at(home.path());
        assert!(!stale.exists());
        assert_eq!(fs::read_to_string(audit).unwrap(), "{}\n");
        let log = fs::read_to_string(active).unwrap();
        assert!(log.starts_with("{}\n"));
        let record: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(record["kind"], "storage.removed");
        assert_eq!(record["path"], "debug/2020-01-01.jsonl");
        assert_eq!(record["bytes"], 3);
        assert_eq!(record["reason"], "debug_log_age");
    }

    #[test]
    fn redacts_secrets() {
        assert!(skip_key("access_token"));
        assert!(skip_key("clientSecret"));
        assert!(!skip_key("kind"));
        assert!(!skip_key("ms"));
    }

    #[test]
    fn feedback_excludes_local_ime_diagnostics() {
        assert!(feedback_log_line(r#"{"kind":"boot"}"#));
        assert!(!feedback_log_line(r#"{"kind":"ime.input","symbols":"！？"}"#));
        assert!(!feedback_log_line(r#"{"kind":"ime.key","event":"enter"}"#));
        assert!(!feedback_log_line(r#"{"kind":"ime.input","symbols":""#));
        assert!(!feedback_log_line(r#"{"kind":"webview.error","error":"/private/test"}"#));
    }

    #[test]
    fn panic_hook_records_abort() {
        const CHILD_LOG_DIR: &str = "HISYOCODE_TEST_PANIC_LOG_DIR";
        const MESSAGE: &str = "panic from callback in /private/test\nsecond line";
        if let Some(dir) = std::env::var_os(CHILD_LOG_DIR) {
            install_panic_hook_at(dir.into());
            let _logging = WRITE.lock().unwrap();
            extern "C" fn callback() {
                panic!("{MESSAGE}");
            }
            callback();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "dlog::tests::panic_hook_records_abort", "--test-threads=1", "--nocapture"])
            .env(CHILD_LOG_DIR, dir.path())
            .env("RUST_BACKTRACE", "0")
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(!child.status.success());
        assert!(String::from_utf8_lossy(&child.stderr).contains(MESSAGE));

        let files: Vec<_> = fs::read_dir(dir.path()).unwrap()
            .map(|entry| entry.unwrap().path()).collect();
        let log = files.iter().find(|path| path.extension().is_some_and(|ext| ext == "jsonl")).unwrap();
        let content = fs::read_to_string(log).unwrap();
        let line = content.lines().next().unwrap();
        let record: Value = serde_json::from_str(line).unwrap();
        assert_eq!(record["kind"], "panic");
        assert_eq!(record["message"], MESSAGE);
        assert_eq!(record["thread"], "dlog::tests::panic_hook_records_abort");
        let location = record["location"].as_str().unwrap();
        assert!(location.contains("dlog.rs:"));
        let backtrace = record["backtrace"].as_str().unwrap();
        assert!(backtrace.contains("callback"), "{backtrace}");
        assert!(!feedback_log_line(line));

        let crash = files.iter().filter(|path| {
            path.file_name().unwrap().to_string_lossy().starts_with("crash-")
        }).any(|path| {
            let report = fs::read_to_string(path).unwrap();
            report.contains(MESSAGE) && report.contains(location) && report.contains(backtrace)
        });
        assert!(crash, "missing matching crash report");
    }

    #[test]
    fn summary_limits_records_and_keeps_recovery_duration() {
        let input = tempfile::NamedTempFile::new().unwrap();
        let mut log = input.reopen().unwrap();
        for ms in 1..=102 {
            writeln!(log, "{}", json!({"kind":"ui.span","span":"render.root","ms":ms.to_string()})).unwrap();
        }
        writeln!(log, "{}", json!({"kind":"ui.stall","span":"event_loop","ms":"501","body":"private"})).unwrap();
        writeln!(log, "{}", json!({"kind":"ui.stall.end","span":"event_loop","ms":"817"})).unwrap();
        writeln!(log, "incomplete").unwrap();
        let result: Value = serde_json::from_slice(&ui_timing_summary(&[input.path().to_owned()]).unwrap()).unwrap();
        assert_eq!(result["stallCount"], 1);
        assert_eq!(result["worstStallMs"], 817);
        assert_eq!(result["worstSpanMs"], 102);
        assert_eq!(result["spans"].as_array().unwrap().len(), 100);
        assert_eq!(result["spans"][0]["ms"], 3);
        assert!(result["stalls"][0].get("body").is_none());
    }

    #[test]
    fn export_copies_debug_logs_only() {
        kv("export-test", &[("ok", "1")]);
        let dest = std::env::temp_dir().join(format!(
            "hisyocode-dlog-export-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dest);
        export(&dest).unwrap();
        let mut names: Vec<_> = std::fs::read_dir(&dest)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert!(
            names.iter().any(|name| name.ends_with(".jsonl") || name == "empty.txt" || name == "audit.jsonl"),
            "{names:?}"
        );
        let _ = std::fs::remove_dir_all(&dest);
    }
}
