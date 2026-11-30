use crate::agent::{ApprovalDecision, ApprovalKind, SessionStatus, Supervisor, ThreadInfo};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Features {
    #[serde(default = "on")]
    pub secretary: bool,
    #[serde(default = "on")]
    pub secretary_graph: bool,
    #[serde(default = "on")]
    pub secretary_memory: bool,
    #[serde(default = "on")]
    pub secretary_briefing: bool,
    #[serde(default = "on")]
    pub secretary_voice: bool,
    #[serde(default = "on")]
    pub whip: bool,
    #[serde(default = "on")]
    pub skills: bool,
    #[serde(default = "on")]
    pub phone: bool,
    #[serde(default)]
    pub sounds: bool,
    #[serde(default = "on")]
    pub kanban: bool,
    #[serde(default = "on")]
    pub search: bool,
    #[serde(default = "on")]
    pub audit: bool,
    #[serde(default = "on")]
    pub pins: bool,
    #[serde(default = "on")]
    pub palette: bool,
    #[serde(default = "on")]
    pub notify: bool,
    #[serde(default)]
    pub token_cap: u64,
    #[serde(default = "whip_cap")]
    pub whip_daily_cap: u32,
    /// 既定オフ。worktree を自動では作らない。
    #[serde(default)]
    pub auto_worktree: bool,
    /// 既定オン。タイトル自動生成。
    #[serde(default = "on")]
    pub auto_title: bool,
    /// 既定オフ。PR 自動リンク。
    #[serde(default)]
    pub auto_pr_link: bool,
    /// 既定オフ。直前の疑問から次の入力候補を出す。
    #[serde(default)]
    pub suggest_prompts: bool,
    /// 既定オン。7日などの自動完了。オフで Never。
    #[serde(default = "on")]
    pub auto_settle: bool,
    /// 既定オフ。文脈が閾値を超えたときだけ公式 compact を呼ぶ。
    #[serde(default)]
    pub auto_compact: bool,
    /// 使用量が上限の何パーセントか。既定 80。
    #[serde(default = "compact_threshold")]
    pub auto_compact_threshold: u8,
}

fn on() -> bool {
    true
}
fn whip_cap() -> u32 {
    12
}
pub fn compact_threshold() -> u8 {
    80
}

pub fn clamp_compact_threshold(value: u8) -> u8 {
    value.clamp(1, 100)
}


pub fn should_auto_compact(enabled: bool, threshold: u8, used: u64, max: Option<u64>, already: bool) -> bool {
    if !enabled || already {
        return false;
    }
    let Some(max) = max.filter(|value| *value > 0) else {
        return false;
    };
    let percent = (used.saturating_mul(100) / max) as u8;
    percent >= clamp_compact_threshold(threshold)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn features_default_on() {
        let f = Features::default();
        assert!(f.secretary);
        assert!(f.whip);
        assert_eq!(f.whip_daily_cap, 12);
        assert!(!f.auto_worktree);
        assert!(f.auto_title);
        assert!(!f.auto_pr_link);
        assert!(!f.suggest_prompts);
        assert!(f.auto_settle);
        assert!(!f.auto_compact);
        assert_eq!(f.auto_compact_threshold, 80);
    }

    #[test]
    fn auto_compact_waits_for_threshold_and_known_max() {
        assert!(!should_auto_compact(false, 80, 90, Some(100), false));
        assert!(!should_auto_compact(true, 80, 90, None, false));
        assert!(!should_auto_compact(true, 80, 79, Some(100), false));
        assert!(should_auto_compact(true, 80, 80, Some(100), false));
        assert!(!should_auto_compact(true, 80, 90, Some(100), true));
    }
}

impl Default for Features {
    fn default() -> Self {
        serde_json::from_value(serde_json::json!({})).unwrap_or(Features {
            secretary: true,
            secretary_graph: true,
            secretary_memory: true,
            secretary_briefing: true,
            secretary_voice: true,
            whip: true,
            skills: true,
            phone: true,
            sounds: false,
            kanban: true,
            search: true,
            audit: true,
            pins: true,
            palette: true,
            notify: true,
            token_cap: 0,
            whip_daily_cap: 12,
            auto_worktree: false,
            auto_title: true,
            auto_pr_link: false,
            suggest_prompts: false,
            auto_settle: true,
            auto_compact: false,
            auto_compact_threshold: 80,
        })
    }
}

pub fn get() -> Features {
    get_in(&home())
}

pub fn get_in(home: &std::path::Path) -> Features {
    crate::plugins::load_config(home).features
}

pub fn save(f: Features) -> Result<Features, String> {
    save_in(&home(), f)
}

pub fn save_in(home: &std::path::Path, f: Features) -> Result<Features, String> {
    let mut cfg = crate::plugins::load_config(home);
    cfg.features = f.clone();
    crate::plugins::save_config(home, &cfg)?;
    Ok(f)
}

pub fn pins() -> Vec<String> {
    read_json::<Vec<String>>(&home().join(".hisyocode/pins.json")).unwrap_or_default()
}

pub fn set_pin(id: String, on: bool) -> Result<Vec<String>, String> {
    let mut p = pins();
    p.retain(|x| x != &id);
    if on {
        p.insert(0, id);
    }
    write_json(&home().join(".hisyocode/pins.json"), &p)?;
    Ok(p)
}

pub fn closed() -> Vec<String> {
    read_json::<Vec<String>>(&home().join(".hisyocode/closed.json")).unwrap_or_default()
}

pub fn set_closed(id: String, on: bool) -> Result<Vec<String>, String> {
    let mut p = closed();
    p.retain(|x| x != &id);
    if on {
        p.insert(0, id);
    }
    if p.len() > 400 {
        p.truncate(400);
    }
    write_json(&home().join(".hisyocode/closed.json"), &p)?;
    Ok(p)
}

pub fn set_closed_many(ids: Vec<String>, on: bool) -> Result<Vec<String>, String> {
    let mut p = closed();
    if on {
        for id in ids.into_iter().rev() {
            p.retain(|x| x != &id);
            p.insert(0, id);
        }
        p.truncate(400);
    } else {
        let set: std::collections::HashSet<&String> = ids.iter().collect();
        p.retain(|x| !set.contains(x));
    }
    write_json(&home().join(".hisyocode/closed.json"), &p)?;
    Ok(p)
}

pub fn halt(runtime: String, session_id: String, cwd: String, action: String) -> Result<String, String> {
    let hit = crate::permit::find_proc(&runtime, &session_id, &cwd).ok_or("プロセスがない")?;
    match action.as_str() {
        "kill" => {
            let st = crate::sys::cmd("kill")
                .args(["-TERM", &hit.pid])
                .status()
                .map_err(|e| e.to_string())?;
            if !st.success() {
                return Err("kill できない".into());
            }
            audit("kill", &format!("{} {}", runtime, session_id));
            Ok("止めた".into())
        }
        _ => {
            crate::permit::write_tty_pub(&hit.tty, "\u{3}")?;
            audit("stop", &format!("{} {}", runtime, session_id));
            Ok("割り込んだ".into())
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hit {
    pub id: String,
    pub name: String,
    pub snippet: String,
}

pub fn search(q: String) -> Vec<Hit> {
    let q = q.trim().to_lowercase();
    if q.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    for s in crate::scan::last_list() {
        let blob = format!(
            "{} {} {} {} {} {}",
            s.name, s.task, s.goal, s.last_event, s.cwd, s.model
        )
        .to_lowercase();
        if blob.contains(&q) {
            out.push(Hit {
                id: s.id.clone(),
                name: s.name.clone(),
                snippet: s.task.clone(),
            });
            continue;
        }
        if let Some(d) = crate::scan::detail(&s.id) {
            if d.turns.iter().any(|t| t.text.to_lowercase().contains(&q)) {
                out.push(Hit {
                    id: s.id,
                    name: s.name,
                    snippet: "会話".into(),
                });
            }
        }
        if out.len() >= 40 {
            break;
        }
    }
    out
}

pub fn write_memory(kind: String, text: String) -> Result<(), String> {
    let root = crate::secretary::home_dir();
    let path = match kind.as_str() {
        "user" => root.join("memories/USER.md"),
        "soul" => root.join("SOUL.md"),
        _ => root.join("memories/MEMORY.md"),
    };
    fs::create_dir_all(path.parent().unwrap_or(&root)).map_err(|e| e.to_string())?;
    fs::write(&path, text).map_err(|e| e.to_string())?;
    audit("memory", &kind);
    Ok(())
}

pub fn briefing() -> Result<String, String> {
    let fleet = crate::scan::last_list();
    let n = fleet.len();
    let run = fleet.iter().filter(|s| s.status == "running").count();
    let wait = fleet.iter().filter(|s| s.status == "waiting").count();
    let text = format!("朝のブリーフィングを書いて。エージェント{n} 実行中{run} 待ち{wait}。短く。");
    let reply = crate::secretary::ask(text, serde_json::to_string(&fleet).unwrap_or_default(), false, vec![])?.text;
    let path = crate::secretary::home_dir()
        .join("memories/journal")
        .join(format!("{}-brief.md", today()));
    let _ = fs::create_dir_all(path.parent().unwrap());
    let _ = fs::write(&path, &reply);
    audit("briefing", "");
    Ok(reply)
}

pub fn import_github(url: String) -> Result<Vec<crate::skills::Skill>, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("URLがない".into());
    }
    let dest = crate::skills::root();
    fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    let name = url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("skill")
        .trim_end_matches(".git");
    let dir = dest.join(name);
    if dir.exists() {
        return Err("もうある".into());
    }
    let st = crate::sys::cmd("git")
        .args(["clone", "--depth", "1", url, &dir.to_string_lossy()])
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("clone できない".into());
    }
    audit("skill-github", url);
    crate::skills::list()
}

pub fn export_settings() -> Result<String, String> {
    let path = home().join(".hisyocode/config.json");
    fs::read_to_string(path).map_err(|e| e.to_string())
}

pub fn inbox_image(name: String, b64: String) -> Result<String, String> {
    let dir = home().join(".hisyocode/inbox");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let safe: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
        .collect();
    let safe = if safe.is_empty() { format!("img-{}.png", now()) } else { safe };
    let path = dir.join(&safe);
    let bytes = b64_decode(&b64)?;
    fs::write(&path, bytes).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into())
}

pub fn audit(kind: &str, text: &str) {
    if !get().audit {
        return;
    }
    let path = home().join(".hisyocode/audit.jsonl");
    let _ = fs::create_dir_all(home().join(".hisyocode"));
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(
            f,
            r#"{{"at":{},"kind":{},"text":{}}}"#,
            now(),
            json_str(kind),
            json_str(text)
        );
    }
}

pub fn audit_read() -> Vec<serde_json::Value> {
    let raw = fs::read_to_string(home().join(".hisyocode/audit.jsonl")).unwrap_or_default();
    raw.lines()
        .rev()
        .filter_map(|l| serde_json::from_str(l).ok())
        .take(80)
        .collect()
}

pub fn whip_today() -> u32 {
    let day = today();
    let raw = fs::read_to_string(home().join(".hisyocode/whip-day.json")).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::json!({}));
    if v.get("day").and_then(|x| x.as_str()) == Some(day.as_str()) {
        v.get("n").and_then(|x| x.as_u64()).unwrap_or(0) as u32
    } else {
        0
    }
}

pub fn whip_bump() -> u32 {
    let n = whip_today() + 1;
    let _ = fs::write(
        home().join(".hisyocode/whip-day.json"),
        format!(r#"{{"day":"{}","n":{}}}"#, today(), n),
    );
    n
}

pub(crate) fn enqueue_secretary_op(op: Value) -> Result<(), String> {
    append_to_inbox(
        &crate::secretary::home_dir().join("inbox.jsonl"),
        &op.to_string(),
    )
    .map_err(|error| error.to_string())
}

fn append_to_inbox(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(format!("{body}\n").as_bytes())
}

pub fn drain_inbox() {
    if get().secretary {
        drain_secretary_queue(None);
    }
}

pub(crate) fn drain_secretary_queue(supervisor: Option<&Supervisor>) {
    let home = crate::secretary::home_dir();
    let path = home.join("inbox.jsonl");
    let drain = home.join("inbox.draining.jsonl");
    let result = drain_secretary_batch(supervisor, &path, &drain);
    if let Err(error) = result {
        crate::dlog::err("secretary.queue", &error.to_string());
    }
}

fn drain_secretary_batch(
    supervisor: Option<&Supervisor>,
    path: &std::path::Path,
    drain: &std::path::Path,
) -> std::io::Result<()> {
    if !drain.try_exists()? {
        match fs::rename(path, drain) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    let raw = fs::read_to_string(drain)?;
    let started = std::time::Instant::now();
    let threads = supervisor.map_or_else(Vec::new, Supervisor::list);
    let mut scanned = None;
    let mut sent = BTreeSet::new();
    let mut keep = Vec::new();
    for line in raw.lines() {
        let mut value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => {
                crate::dlog::kv("secretary.op", &[("status", "invalid_json")]);
                continue;
            }
        };
        let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
        let op = field("op");
        let id = field("id");
        let text = field("text");
        let action = value
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("allow");
        let mut retry = false;
        let result = match op {
            "assign" if supervisor.is_none() => crate::work::assign(id, text).map(|_| "ok".into()),
            "send" | "permit" | "whip" | "assign" => {
                let target = if op == "assign" { text } else { id };
                if target.is_empty() {
                    Err("エージェントがない".into())
                } else if let Some((supervisor, thread)) =
                    supervisor.zip(find_owned_thread(&threads, target))
                {
                    let ordinary_send = matches!(op, "send" | "assign");
                    let busy = matches!(
                        thread.status,
                        SessionStatus::Running | SessionStatus::WaitingApproval
                    );
                    if ordinary_send && (busy || sent.contains(&thread.thread_id.0)) {
                        keep.push(value.to_string());
                        log_secretary_op(op, target, "waiting");
                        continue;
                    }
                    let result = run_owned_op(supervisor, thread, op, id, text, action);
                    if matches!(op, "send" | "assign" | "whip") && result.is_ok() {
                        sent.insert(&thread.thread_id.0);
                    }
                    result
                } else {
                    let agents = scanned.get_or_insert_with(|| {
                        if supervisor.is_some() {
                            crate::scan::collect()
                        } else {
                            crate::scan::last_list()
                        }
                    });
                    if let Some(agent) = agents.iter().find(|agent| {
                        agent.id == target || agent.name == target || agent.session_id == target
                    }) {
                        run_terminal_op(agent, op, id, text, action)
                    } else {
                        retry = true;
                        Err("エージェントがない".into())
                    }
                }
            }
            "note" => crate::secretary::note(id.into(), text.into()).map(|()| "ok".into()),
            "job-add" => {
                crate::work::add(if id.is_empty() { text } else { id }, text);
                Ok("ok".into())
            }
            "job-done" => crate::work::done(id).map(|_| "ok".into()),
            "issue" => {
                let title = if id.is_empty() { text } else { id };
                let result = crate::feedback::create(title.into(), text.into(), vec![]);
                audit("issue", title);
                result.map(|_| "ok".into())
            }
            "bug" => {
                let title = if id.is_empty() { text } else { id };
                let result = crate::feedback::report_bug(title.into(), text.into(), vec![]);
                audit("bug", result.as_deref().unwrap_or(title));
                result.map(|_| "ok".into())
            }
            _ => {
                crate::dlog::kv("secretary.op", &[("status", "unknown_op")]);
                continue;
            }
        };
        let target = match op {
            "send" | "permit" | "whip" => id,
            "assign" => text,
            _ => "",
        };
        let tries = value.get("tries").and_then(Value::as_u64).unwrap_or(0);
        if retry && tries < 30 {
            log_secretary_op(op, target, "retry");
            value["tries"] = json!(tries + 1);
            keep.push(value.to_string());
        } else {
            log_secretary_op(
                op,
                target,
                result
                    .as_deref()
                    .unwrap_or(if retry { "target_missing" } else { "error" }),
            );
        }
    }
    if !keep.is_empty() {
        append_to_inbox(path, &keep.join("\n"))?;
    }
    fs::remove_file(drain)?;
    crate::dlog::kv(
        "secretary.queue",
        &[
            ("read", &raw.lines().count().to_string()),
            ("pending", &keep.len().to_string()),
            ("ms", &started.elapsed().as_millis().to_string()),
        ],
    );
    Ok(())
}

const WHIP_TEXT: &str = "やれ。止まらず続けて。";

fn find_owned_thread<'a>(threads: &'a [ThreadInfo], id: &str) -> Option<&'a ThreadInfo> {
    if let Some(thread) = threads.iter().find(|thread| thread.thread_id.0 == id) {
        return Some(thread);
    }
    let mut matching = threads
        .iter()
        .filter(|thread| thread.native_session_id.as_deref() == Some(id));
    let thread = matching.next()?;
    matching.next().is_none().then_some(thread)
}

fn run_owned_op(
    supervisor: &Supervisor,
    thread: &ThreadInfo,
    op: &str,
    id: &str,
    text: &str,
    action: &str,
) -> Result<String, String> {
    let thread_id = &thread.thread_id;
    let job_prompt;
    let body = match op {
        "permit" => {
            let pending = supervisor.pending_requests(thread_id);
            let [request] = pending.as_slice() else {
                return Err("承認の対象が一つに決まらない".into());
            };
            if matches!(request.kind, ApprovalKind::UserInput { .. }) {
                return Err("入力待ち".into());
            }
            let decision = match action {
                "allow" | "once" => ApprovalDecision::Accept,
                "always" => ApprovalDecision::AcceptForSession,
                "deny" => ApprovalDecision::Decline,
                _ => return Err("この操作は未対応".into()),
            };
            supervisor
                .approve(thread_id, &request.id, decision)
                .map_err(|error| error.to_string())?;
            return Ok("sent".into());
        }
        "assign" => {
            let job = crate::work::mark_assigned(id, text)?;
            job_prompt = crate::work::prompt(&job);
            &job_prompt
        }
        "whip" if thread.status == SessionStatus::Running => {
            supervisor
                .steer(thread_id, WHIP_TEXT)
                .map_err(|error| error.to_string())?;
            return Ok("sent".into());
        }
        "whip" => WHIP_TEXT,
        _ => text.trim(),
    };
    if body.is_empty() {
        return Err("空".into());
    }
    supervisor
        .send(thread_id, body)
        .map_err(|error| error.to_string())?;
    Ok("sent".into())
}

fn run_terminal_op(
    agent: &crate::scan::Agent,
    op: &str,
    id: &str,
    text: &str,
    action: &str,
) -> Result<String, String> {
    match op {
        "permit" => {
            let result = crate::permit::decide(crate::permit::DecideReq {
                runtime: agent.runtime.clone(),
                session_id: agent.session_id.clone(),
                cwd: agent.cwd.clone(),
                action: action.into(),
                call_id: agent.permit.call_id.clone(),
            });
            audit(op, id);
            result.map(|_| "sent".into())
        }
        "assign" => crate::work::assign(id, text).map(|_| "ok".into()),
        _ => {
            let whip = op == "whip";
            let result = crate::send::send(crate::send::SendReq {
                runtime: agent.runtime.clone(),
                session_id: agent.session_id.clone(),
                cwd: agent.cwd.clone(),
                text: if whip { WHIP_TEXT } else { text }.into(),
                mode: if whip { "now".into() } else { String::new() },
                client_id: String::new(),
            });
            audit(op, id);
            result
        }
    }
}

fn log_secretary_op(op: &str, agent: &str, status: &str) {
    crate::dlog::kv(
        "secretary.op",
        &[("op", op), ("agent", agent), ("status", status)],
    );
}

fn home() -> PathBuf {
    crate::sys::home_dir()
}

fn today() -> String {
    if let Ok(o) = crate::sys::cmd("date").arg("+%Y-%m-%d").output() {
        let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    "1970-01-01".into()
}

fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn write_json<T: Serialize>(path: &PathBuf, v: &T) -> Result<(), String> {
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    fs::write(path, serde_json::to_string_pretty(v).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &PathBuf) -> Option<T> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

pub(crate) fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let table = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut map = [0u8; 256];
    for (i, b) in table.iter().enumerate() {
        map[*b as usize] = i as u8;
    }
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    if !bytes
        .iter()
        .all(|&c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/' || c == b'=')
    {
        return Err("base64 でない".into());
    }
    let mut i = 0;
    while i + 3 < bytes.len() + 1 && i < bytes.len() {
        let chunk: Vec<u8> = bytes[i..bytes.len().min(i + 4)]
            .iter()
            .cloned()
            .filter(|&c| c != b'=')
            .collect();
        if chunk.len() < 2 {
            break;
        }
        let a = map[chunk[0] as usize] as u32;
        let b = map[chunk[1] as usize] as u32;
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk.len() > 2 {
            let c = map[chunk[2] as usize] as u32;
            out.push((((b & 0xf) << 4) | (c >> 2)) as u8);
            if chunk.len() > 3 {
                let d = map[chunk[3] as usize] as u32;
                out.push((((c & 0x3) << 6) | d) as u8);
            }
        }
        i += 4;
    }
    Ok(out)
}
