use serde::Serialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_BYTES: u64 = 48 * 1024 * 1024;
const LINE_MAX: usize = 8_000;
const UI_SUMMARY_LIMIT: usize = 100;
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);

static WRITE: Mutex<()> = Mutex::new(());
static LAST_SWEEP: Mutex<Option<Instant>> = Mutex::new(None);
static WRITER: OnceLock<Option<mpsc::Sender<LogWrite>>> = OnceLock::new();

enum LogWrite {
    Entry { at: u128, kind: String, fields: Vec<(String, String)> },
    Flush(mpsc::Sender<()>),
}

/// The desktop enables this before creating any views. Short-lived CLI commands
/// continue to write immediately so they can exit without a separate flush.
pub fn start_background_writer() {
    WRITER.get_or_init(|| {
        let (sender, writes) = mpsc::channel();
        std::thread::Builder::new().name("dlog-writer".into()).spawn(move || {
            while let Ok(write) = writes.recv() {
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
            (key.into(), if skip_key(key) { "…".into() } else { value.into() })
        }).collect();
        let _ = writer.send(LogWrite::Entry { at, kind: kind.into(), fields });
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
    files.sort();
    let Some(last) = files.last() else {
        return String::new();
    };
    let raw = fs::read_to_string(last).unwrap_or_default();
    let lines: Vec<&str> = raw.lines().rev().take(n).collect();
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
    let _g = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let dir = dir();
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let now = SystemTime::now();
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = fs::metadata(&p) else {
            continue;
        };
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        if now.duration_since(modified).unwrap_or_default() > KEEP {
            let _ = fs::remove_file(&p);
            continue;
        }
        files.push((modified, meta.len(), p));
    }
    files.sort_by_key(|(t, _, _)| *t);
    let mut total: u64 = files.iter().map(|(_, n, _)| *n).sum();
    let mut i = 0;
    while total > MAX_BYTES && i < files.len() {
        let (_, n, p) = &files[i];
        let _ = fs::remove_file(p);
        total = total.saturating_sub(*n);
        i += 1;
    }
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
    let path = dir.join(format!("{}.jsonl", day()));
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{s}");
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

#[cfg(windows)]
fn day() -> String {
    "log".into()
}

#[cfg(not(windows))]
fn day() -> String {
    static DAY: Mutex<Option<(u128, String)>> = Mutex::new(None);
    let utc_day = now_ms() / 86_400_000;
    let mut cached = DAY.lock().unwrap_or_else(|err| err.into_inner());
    if let Some((_, name)) = cached.as_ref().filter(|(day, _)| *day == utc_day) {
        return name.clone();
    }
    let name = crate::sys::cmd("date").arg("-u").arg("+%Y-%m-%d").output().ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|date| date.len() == 10)
        .unwrap_or_else(|| "log".into());
    *cached = Some((utc_day, name.clone()));
    name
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
    fn redacts_secrets() {
        assert!(skip_key("access_token"));
        assert!(skip_key("clientSecret"));
        assert!(!skip_key("kind"));
        assert!(!skip_key("ms"));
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
