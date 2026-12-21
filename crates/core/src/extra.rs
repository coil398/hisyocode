use crate::agent::{
    ApprovalDecision, ApprovalKind, PromptPart, SessionStatus, Supervisor, ThreadId, ThreadInfo,
    TurnOptions,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default = "on")]
    pub predict_next_sentence: bool,
    /// 既定オン。7日などの自動完了。オフで Never。
    #[serde(default = "on")]
    pub auto_settle: bool,
    /// 既定オフ。文脈が閾値を超えたときだけ公式 compact を呼ぶ。
    #[serde(default)]
    pub auto_compact: bool,
    /// 使用量が上限の何パーセントか。既定 80。
    #[serde(default = "compact_threshold")]
    pub auto_compact_threshold: u8,
    /// 既定オフ。しばらく動きのないスレッドをアーカイブする。
    #[serde(default)]
    pub auto_archive: bool,
    /// 何時間動きがなければアーカイブするか。既定 14 日。
    #[serde(default = "archive_after_hours")]
    pub auto_archive_hours: u32,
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

pub fn archive_after_hours() -> u32 {
    14 * 24
}

pub const ARCHIVE_AFTER_MAX_HOURS: u32 = 365 * 24;

pub fn clamp_archive_hours(hours: u32) -> u32 {
    hours.clamp(1, ARCHIVE_AFTER_MAX_HOURS)
}

/// 1 日未満は 1 時間ずつ、それより上は 1 日ずつ動かす。
pub fn step_archive_hours(hours: u32, up: bool) -> u32 {
    let hours = clamp_archive_hours(hours);
    let next = match (up, hours) {
        (true, hours) if hours < 24 => hours + 1,
        (true, hours) => (hours / 24 + 1) * 24,
        (false, hours) if hours <= 24 => hours.saturating_sub(1),
        (false, hours) if hours % 24 != 0 => hours / 24 * 24,
        (false, hours) => hours - 24,
    };
    clamp_archive_hours(next)
}

pub fn archive_after_label(hours: u32) -> String {
    match (hours / 24, hours % 24) {
        (0, hours) => format!("{hours} 時間"),
        (days, 0) => format!("{days} 日"),
        (days, hours) => format!("{days} 日 {hours} 時間"),
    }
}

/// 「3」「3日」「3d」は日、「12時間」「12h」は時間。
pub fn parse_archive_after(raw: &str) -> Option<u32> {
    let text = raw.trim().to_lowercase().replace(' ', "");
    let (number, per) = if let Some(number) = text.strip_suffix("時間").or_else(|| text.strip_suffix('h')) {
        (number, 1)
    } else if let Some(number) = text.strip_suffix('日').or_else(|| text.strip_suffix('d')) {
        (number, 24)
    } else {
        (text.as_str(), 24)
    };
    let hours = number.parse::<u32>().ok()?.checked_mul(per)?;
    (1..=ARCHIVE_AFTER_MAX_HOURS).contains(&hours).then_some(hours)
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
        assert!(f.predict_next_sentence);
        assert!(f.auto_settle);
        assert!(!f.auto_compact);
        assert_eq!(f.auto_compact_threshold, 80);
        assert!(!f.auto_archive);
        assert_eq!(f.auto_archive_hours, 14 * 24);
    }

    #[test]
    fn archive_after_reads_days_and_hours() {
        assert_eq!(parse_archive_after("3"), Some(72));
        assert_eq!(parse_archive_after("3日"), Some(72));
        assert_eq!(parse_archive_after(" 2 d "), Some(48));
        assert_eq!(parse_archive_after("12時間"), Some(12));
        assert_eq!(parse_archive_after("36h"), Some(36));
        assert_eq!(parse_archive_after("0"), None);
        assert_eq!(parse_archive_after("abc"), None);
        assert_eq!(parse_archive_after("1000日"), None);
        assert_eq!(archive_after_label(12), "12 時間");
        assert_eq!(archive_after_label(72), "3 日");
        assert_eq!(archive_after_label(36), "1 日 12 時間");
    }

    #[test]
    fn archive_after_steps_by_hour_then_day() {
        assert_eq!(step_archive_hours(23, true), 24);
        assert_eq!(step_archive_hours(24, true), 48);
        assert_eq!(step_archive_hours(24, false), 23);
        assert_eq!(step_archive_hours(1, false), 1);
        assert_eq!(step_archive_hours(36, false), 24);
        assert_eq!(step_archive_hours(36, true), 48);
        assert_eq!(step_archive_hours(48, false), 24);
    }

    #[test]
    fn undelivered_assignments_leave_the_job_open() {
        let job = crate::work::add("引き継ぎの確認", "依頼の本文");
        let target = "missing-assignment-target";
        assert_eq!(
            crate::work::assign(&job.title, target).err().as_deref(),
            Some("エージェントがありません")
        );
        let saved = crate::work::find(&job.id).unwrap();
        assert_eq!(saved.status, "open");
        assert!(saved.agent_id.is_empty());

        let supervisor = Supervisor::new(vec![]);
        let result = run_owned_op(
            &supervisor,
            &ThreadId(target.into()),
            None,
            SecretaryOp {
                op: "assign",
                id: &job.id,
                text: target,
                action: "",
                op_id: "assign-test",
            },
        );
        assert!(result.is_err());
        let saved = crate::work::find(&job.id).unwrap();
        assert_eq!(saved.status, "open");
        assert!(saved.agent_id.is_empty());
    }

    #[test]
    fn halt_reports_that_an_external_turn_cannot_be_interrupted() {
        let result = halt("claude".into(), "external".into(), String::new(), "stop".into());
        assert_eq!(result.unwrap_err(), "外の端末には割り込みを送れません");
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
            predict_next_sentence: true,
            auto_settle: true,
            auto_compact: false,
            auto_compact_threshold: 80,
            auto_archive: false,
            auto_archive_hours: archive_after_hours(),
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
    if action != "kill" {
        return Err("外の端末には割り込みを送れません".into());
    }
    let hit = crate::permit::find_proc(&runtime, &session_id, &cwd).ok_or("プロセスがありません")?;
    let st = crate::sys::cmd("kill")
        .args(["-TERM", &hit.pid])
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("kill できません".into());
    }
    audit("kill", &format!("{} {}", runtime, session_id));
    Ok("止めました".into())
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
    let text = format!("朝のブリーフィングを書いて。エージェント{n} 実行中{run} 要対応{wait}。短く。");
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
        return Err("URLがありません".into());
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
        return Err("すでにあります".into());
    }
    let st = crate::sys::cmd("git")
        .args(["clone", "--depth", "1", url, &dir.to_string_lossy()])
        .status()
        .map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("clone できません".into());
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
    const AUDIT_MAX_BYTES: u64 = 4 * 1024 * 1024;
    let mut line = format!(r#"{{"at":{},"kind":{},"text":{}}}"#, now(), json_str(kind), json_str(&text.chars().take(2_000).collect::<String>()));
    line.push('\n');
    if fs::metadata(&path).is_ok_and(|meta| meta.len().saturating_add(line.len() as u64) > AUDIT_MAX_BYTES) {
        let rotated = path.with_file_name("audit.previous.jsonl");
        let _ = fs::remove_file(&rotated);
        let _ = fs::rename(&path, rotated);
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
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

pub(crate) fn enqueue_secretary_op(mut op: Value) -> Result<(), String> {
    ensure_op_id(&mut op);
    let path = crate::secretary::home_dir().join("inbox.jsonl");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| error.to_string())?;
    file.write_all(format!("{op}\n").as_bytes())
        .map_err(|error| error.to_string())
}

fn ensure_op_id(op: &mut Value) -> bool {
    if op["op_id"].as_str().is_some_and(|id| !id.is_empty()) {
        return false;
    }
    op["op_id"] = json!(uuid::Uuid::new_v4().to_string());
    true
}

pub fn drain_inbox() {
    if get().secretary {
        drain_secretary_queue(None);
    }
}

pub(crate) fn drain_secretary_queue(supervisor: Option<&Supervisor>) {
    if let Err(error) = drain_secretary_batch(supervisor, &home(), &crate::secretary::home_dir()) {
        crate::dlog::err("secretary.queue", &error.to_string());
    }
}

struct SecretaryQueueLease(fs::File);

impl Drop for SecretaryQueueLease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_secretary_queue_lease(
    queue_home: &Path,
) -> Result<Option<SecretaryQueueLease>, std::io::Error> {
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(queue_home.join("inbox.lease"))?;
    match lease.try_lock() {
        Ok(()) => Ok(Some(SecretaryQueueLease(lease))),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

fn drain_secretary_batch(
    supervisor: Option<&Supervisor>,
    base: &Path,
    queue_home: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = queue_home.join("inbox.jsonl");
    let drain = queue_home.join("inbox.draining.jsonl");
    let state = queue_home.join("inbox.sqlite");
    if !path.try_exists()? && !drain.try_exists()? && !state.try_exists()? {
        return Ok(());
    }
    let Some(_lease) = acquire_secretary_queue_lease(queue_home)? else {
        return Ok(());
    };

    let mut db = rusqlite::Connection::open(state)?;
    db.execute_batch(
        "PRAGMA secure_delete = ON;
         CREATE TABLE IF NOT EXISTS ops (
             seq INTEGER PRIMARY KEY, op_id TEXT NOT NULL UNIQUE, body TEXT
         );
         CREATE INDEX IF NOT EXISTS pending_ops ON ops (seq) WHERE body IS NOT NULL;",
    )?;
    // Recover a staged batch before taking new input. A committed import can be replayed
    // with the same IDs if the process exited before removing the staging file.
    if drain.try_exists()? {
        import_secretary_batch(&mut db, &drain)?;
    }
    match fs::rename(&path, &drain) {
        Ok(()) => import_secretary_batch(&mut db, &drain)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    drain_secretary_ops(supervisor, base, &db)
}

fn import_secretary_batch(
    db: &mut rusqlite::Connection,
    drain: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let raw = fs::read_to_string(drain)?;
    let mut assigned_id = false;
    let mut rows = Vec::new();
    for line in raw.lines() {
        match serde_json::from_str::<Value>(line) {
            Ok(mut op) if op.is_object() => {
                assigned_id |= ensure_op_id(&mut op);
                rows.push(op);
            }
            _ => crate::dlog::kv("secretary.op", &[("status", "invalid_json")]),
        }
    }
    if assigned_id {
        let mut normalized = tempfile::NamedTempFile::new_in(drain.parent().unwrap())?;
        for op in &rows {
            writeln!(normalized, "{op}")?;
        }
        normalized.as_file().sync_all()?;
        normalized.persist(drain)?;
    }
    let tx = db.transaction()?;
    {
        let mut insert = tx.prepare("INSERT OR IGNORE INTO ops (op_id, body) VALUES (?1, ?2)")?;
        for op in rows {
            insert.execute(rusqlite::params![op["op_id"].as_str(), op.to_string()])?;
        }
    }
    tx.commit()?;
    fs::remove_file(drain)?;
    Ok(())
}

fn drain_secretary_ops(
    supervisor: Option<&Supervisor>,
    base: &Path,
    db: &rusqlite::Connection,
) -> Result<(), Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    let rows = db
        .prepare("SELECT op_id, body FROM ops WHERE body IS NOT NULL ORDER BY seq")?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut sent = BTreeSet::new();
    let threads = supervisor.map_or_else(Vec::new, Supervisor::list);
    let mut scanned = None;
    let mut pending = 0;
    for (op_id, body) in &rows {
        let mut value: Value = serde_json::from_str(body)?;
        let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
        let op = field("op");
        let id = field("id");
        let text = field("text");
        let action = value["action"].as_str().unwrap_or("allow");
        let request = SecretaryOp {
            op,
            id,
            text,
            action,
            op_id,
        };
        let tries = value["tries"].as_u64().unwrap_or(0);
        let target = match op {
            "send" | "permit" | "whip" => id,
            "assign" => text,
            _ => "",
        };
        let owned = if target.is_empty() {
            None
        } else {
            find_owned_thread(base, &threads, target)
        };
        let status = owned
            .as_ref()
            .and_then(|thread| supervisor.and_then(|supervisor| supervisor.status(thread)));
        if let Some(thread) = &owned {
            let busy = matches!(
                status,
                Some(SessionStatus::Running | SessionStatus::WaitingApproval)
            );
            if supervisor.is_none()
                || (matches!(op, "send" | "assign") && (busy || sent.contains(&thread.0)))
            {
                pending += 1;
                log_secretary_op(op, target, op_id, "waiting", tries);
                continue;
            }
        }

        let assign_without_supervisor = op == "assign" && supervisor.is_none();
        let needs_terminal = owned.is_none() && !target.is_empty() && !assign_without_supervisor;
        let terminal = if needs_terminal {
            let agents = scanned.get_or_insert_with(|| {
                if supervisor.is_some() {
                    crate::scan::collect()
                } else {
                    crate::scan::last_list()
                }
            });
            agents.iter().find(|agent| {
                agent.id == target || agent.name == target || agent.session_id == target
            })
        } else {
            None
        };
        let missing = needs_terminal && terminal.is_none();
        let owned = supervisor.zip(owned.as_ref());
        let resume = match owned {
            Some((supervisor, thread))
                if status.is_none_or(SessionStatus::is_exited)
                    && (matches!(op, "assign" | "whip")
                        || (op == "send" && !text.trim().is_empty())) =>
            {
                resume_secretary_thread(supervisor, base, thread)
            }
            _ => Ok(()),
        };
        let retry = match (missing, resume.is_err()) {
            (true, _) => Some(("retry", "target_missing")),
            (_, true) => Some(("resume_retry", "resume_failed")),
            _ => None,
        };
        if let Some((retry_status, final_status)) = retry {
            if tries < 30 {
                log_secretary_op(op, target, op_id, retry_status, tries + 1);
                value["tries"] = json!(tries + 1);
                db.execute(
                    "UPDATE ops SET body = ?1 WHERE op_id = ?2",
                    (value.to_string(), op_id),
                )?;
                pending += 1;
            } else {
                db.execute("UPDATE ops SET body = NULL WHERE op_id = ?1", [op_id])?;
                log_secretary_op(op, target, op_id, final_status, tries);
            }
            continue;
        }

        // Dispatch cannot share a transaction with the provider. Record the claim
        // first so a process exit during delivery cannot cause a second attempt.
        db.execute("UPDATE ops SET body = NULL WHERE op_id = ?1", [op_id])?;
        log_secretary_op(op, target, op_id, "dispatching", tries);
        let result = match (op, owned, terminal) {
            ("send" | "permit" | "whip" | "assign", Some((supervisor, thread)), _) => {
                let result = run_owned_op(supervisor, thread, status, request);
                if matches!(op, "send" | "assign" | "whip") && result.is_ok() {
                    sent.insert(thread.0.clone());
                }
                result
            }
            ("assign", _, _) if assign_without_supervisor => {
                crate::work::assign(id, text).map(|_| "ok".into())
            }
            ("send" | "permit" | "whip" | "assign", _, Some(agent)) => {
                run_terminal_op(agent, op, id, text, action)
            }
            ("send" | "permit" | "whip" | "assign", _, _) => Err("エージェントがありません".into()),
            ("note", _, _) => crate::secretary::note(id.into(), text.into()).map(|()| "ok".into()),
            ("job-add", _, _) => {
                crate::work::add(if id.is_empty() { text } else { id }, text);
                Ok("ok".into())
            }
            ("job-done", _, _) => crate::work::done(id).map(|_| "ok".into()),
            ("issue", _, _) => {
                let title = if id.is_empty() { text } else { id };
                let result = crate::feedback::create(title.into(), text.into(), vec![]);
                audit("issue", title);
                result.map(|_| "ok".into())
            }
            ("bug", _, _) => {
                let title = if id.is_empty() { text } else { id };
                let result = crate::feedback::report_bug(title.into(), text.into(), vec![]);
                audit("bug", result.as_deref().unwrap_or(title));
                result.map(|_| "ok".into())
            }
            _ => Ok("unknown_op".into()),
        };
        log_secretary_op(
            op,
            target,
            op_id,
            result.as_deref().unwrap_or("error"),
            tries,
        );
    }
    if !rows.is_empty() {
        crate::dlog::kv(
            "secretary.queue",
            &[
                ("read", &rows.len().to_string()),
                ("pending", &pending.to_string()),
                ("ms", &started.elapsed().as_millis().to_string()),
            ],
        );
    }
    Ok(())
}

const WHIP_TEXT: &str = "やれ。止まらず続けて。";

fn find_owned_thread(base: &Path, threads: &[ThreadInfo], id: &str) -> Option<ThreadId> {
    if threads.iter().any(|thread| thread.thread_id.0 == id)
        || crate::events::log_path(base, id).is_ok_and(|path| path.is_file())
        || crate::event_replay::load_meta(base, id).is_some()
    {
        return Some(ThreadId(id.to_owned()));
    }
    let mut matches: BTreeSet<String> = threads
        .iter()
        .filter(|thread| thread.native_session_id.as_deref() == Some(id))
        .map(|thread| thread.thread_id.0.clone())
        .collect();
    matches.extend(
        crate::event_replay::list_thread_ids(base)
            .into_iter()
            .filter(|thread| {
                crate::event_replay::native_session_id(base, thread).as_deref() == Some(id)
            }),
    );
    if matches.len() == 1 {
        matches.into_iter().next().map(ThreadId)
    } else {
        None
    }
}

struct SecretaryOp<'a> {
    op: &'a str,
    id: &'a str,
    text: &'a str,
    action: &'a str,
    op_id: &'a str,
}

fn run_owned_op(
    supervisor: &Supervisor,
    thread_id: &ThreadId,
    status: Option<SessionStatus>,
    SecretaryOp {
        op,
        id,
        text,
        action,
        op_id,
    }: SecretaryOp<'_>,
) -> Result<String, String> {
    let send = |body: &str| {
        if body.is_empty() {
            return Err("空".into());
        }
        supervisor
            .send_prompt_with_options(
                thread_id,
                &[PromptPart::Text(body.to_owned())],
                &TurnOptions {
                    send_id: Some(op_id.to_owned()),
                    ..Default::default()
                },
            )
            .map_err(|error| error.to_string())
    };
    match op {
        "permit" => {
            let pending = supervisor.pending_requests(thread_id);
            let [request] = pending.as_slice() else {
                return Err("承認の対象が一つに決まりません".into());
            };
            if matches!(request.kind, ApprovalKind::UserInput { .. }) {
                return Err("入力の要求には許可できません".into());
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
        }
        "assign" => {
            let job = crate::work::find(id)?;
            send(&crate::work::prompt(&job))?;
            crate::work::mark_assigned(&job.id, text)?;
        }
        "whip" if status == Some(SessionStatus::Running) => {
            supervisor
                .steer(thread_id, WHIP_TEXT)
                .map_err(|error| error.to_string())?;
        }
        "whip" => send(WHIP_TEXT)?,
        _ => send(text.trim())?,
    }
    Ok("sent".into())
}

fn resume_secretary_thread(
    supervisor: &Supervisor,
    base: &Path,
    thread: &ThreadId,
) -> Result<(), String> {
    use crate::session::PermissionMode;
    use crate::threads::{MetaStore, ThreadKey};

    let session = crate::event_replay::replay(base, &thread.0)?;
    let store = MetaStore::load(base)?;
    let owned_meta = store.threads.get(&ThreadKey::with_id(&session, &thread.0));
    let resume_meta = store.threads.get(&ThreadKey::of(&session));
    if crate::threads::is_deleted(owned_meta) || crate::threads::is_deleted(resume_meta) {
        return Err("このスレッドは削除されています".into());
    }
    let provider = session.agent.runtime_name();
    let declared = crate::mode_filter::declared_for(provider);
    let current = supervisor.start_meta_current(thread).map_err(|error| error.to_string())?;
    let permission = owned_meta
        .and_then(|meta| meta.permission_mode.clone())
        .or_else(|| resume_meta.and_then(|meta| meta.permission_mode.clone()))
        .or_else(|| {
            current.map(|(_, params, _)| params.permission_mode)
        })
        .filter(|mode| crate::mode_filter::allowed(declared.as_deref()).contains(mode))
        .unwrap_or(PermissionMode::Supervised);
    supervisor.resume_saved(
        base,
        thread.clone(),
        &session,
        permission,
        &Default::default(),
    ).map_err(|error| error.to_string())?;
    Ok(())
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

fn log_secretary_op(op: &str, agent: &str, op_id: &str, status: &str, tries: u64) {
    crate::dlog::kv(
        "secretary.op",
        &[
            ("op", op),
            ("agent", agent),
            ("op_id", op_id),
            ("status", status),
            ("tries", &tries.to_string()),
        ],
    );
}

fn home() -> PathBuf {
    crate::sys::home_dir()
}

fn today() -> String {
    crate::sys::local_date(now() as u64)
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
        return Err("base64 ではありません".into());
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

#[cfg(test)]
mod secretary_queue_tests {
    use super::*;
    use crate::agent::{AgentEvent, FakeAdapter, FakeOp, FakeScript, ThreadEvent};
    use crate::event_replay::{self, MetaHint};
    use std::sync::{Arc, Barrier};

    const THREAD: &str = "h-2a970a3d00000001";
    const NATIVE: &str = "secretary-native";

    fn interrupted_thread(base: &Path) -> (Arc<FakeAdapter>, Supervisor) {
        let thread_id = ThreadId(THREAD.into());
        let hint = MetaHint {
            agent: "fake".into(),
            cwd: Some(base.to_string_lossy().into_owned()),
            ..Default::default()
        };
        for (seq, event) in [
            AgentEvent::Started {
                native_session_id: NATIVE.into(),
                model: "fake-model".into(),
            },
            AgentEvent::TurnStarted {
                turn_id: "interrupted".into(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            event_replay::persist(
                base,
                &ThreadEvent {
                    thread_id: thread_id.clone(),
                    seq: seq as u64 + 1,
                    at_ms: 1,
                    event,
                },
                Some(&hint),
            )
            .unwrap();
        }
        let adapter = Arc::new(FakeAdapter::new(FakeScript::new(NATIVE)));
        let supervisor = Supervisor::new(vec![adapter.clone()]);
        (adapter, supervisor)
    }

    fn write_inbox(home: &Path, op: &Value) {
        fs::write(home.join("inbox.jsonl"), format!("{op}\n")).unwrap();
    }

    fn pending_op(home: &Path) -> Value {
        let db = rusqlite::Connection::open(home.join("inbox.sqlite")).unwrap();
        let body: String = db
            .query_row("SELECT body FROM ops WHERE body IS NOT NULL", [], |row| {
                row.get(0)
            })
            .unwrap();
        serde_json::from_str(&body).unwrap()
    }

    fn restart_and_send(target: &str) {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (adapter, supervisor) = interrupted_thread(home);
        assert!(supervisor.list().is_empty());
        let op =
            json!({"op": "send", "id": target, "text": "再開後の送信", "op_id": "restart-send"});
        write_inbox(home, &op);
        drain_secretary_batch(Some(&supervisor), home, home).unwrap();
        let thread = ThreadId(THREAD.into());
        let (_, params, _) = supervisor.start_meta(&thread).unwrap();
        assert_eq!(params.resume_native_id.as_deref(), Some(NATIVE));
        assert_eq!(params.initial_prompt, None);
        let calls = adapter.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1],
            FakeOp::SendPrompt(vec![PromptPart::Text("再開後の送信".into())])
        );

        // Simulate a staged copy surviving a crash and a producer retrying the same ID.
        fs::write(home.join("inbox.draining.jsonl"), format!("{op}\n")).unwrap();
        write_inbox(home, &op);
        drain_secretary_batch(Some(&supervisor), home, home).unwrap();
        assert_eq!(adapter.calls(), calls);
    }

    #[test]
    fn secretary_send_resumes_a_persisted_interrupted_thread_once() {
        restart_and_send(THREAD);
    }

    #[test]
    fn secretary_send_resume_uses_permission_saved_by_owned_thread_id() {
        use crate::session::PermissionMode;
        use crate::threads::{MetaStore, ThreadKey, ThreadMeta};

        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let thread_id = ThreadId(THREAD.into());
        let hint = MetaHint {
            agent: "claude".into(),
            cwd: Some(home.to_string_lossy().into_owned()),
            ..Default::default()
        };
        for (seq, event) in [
            AgentEvent::Started {
                native_session_id: NATIVE.into(),
                model: "claude-model".into(),
            },
            AgentEvent::TurnStarted {
                turn_id: "interrupted".into(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            event_replay::persist(
                home,
                &ThreadEvent {
                    thread_id: thread_id.clone(),
                    seq: seq as u64 + 1,
                    at_ms: 1,
                    event,
                },
                Some(&hint),
            )
            .unwrap();
        }
        let mut script = FakeScript::new(NATIVE);
        script.provider_id = Some("claude".into());
        let adapter = Arc::new(FakeAdapter::new(script));
        let supervisor = Supervisor::new(vec![adapter]);

        let session = event_replay::replay(home, THREAD).unwrap();
        assert_ne!(session.id.0, THREAD);
        let mut store = MetaStore::load(home).unwrap();
        store.threads.insert(
            ThreadKey::with_id(&session, THREAD),
            ThreadMeta {
                permission_mode: Some(PermissionMode::FullAccess),
                ..Default::default()
            },
        );
        store.save(home).unwrap();

        write_inbox(home, &json!({"op": "send", "id": THREAD, "text": "再開"}));
        drain_secretary_batch(Some(&supervisor), home, home).unwrap();
        assert_eq!(
            supervisor.start_meta(&thread_id).unwrap().1.permission_mode,
            PermissionMode::FullAccess
        );
    }

    #[test]
    fn secretary_send_resumes_by_native_session_id() {
        restart_and_send(NATIVE);
    }

    #[test]
    fn secretary_drain_without_supervisor_leaves_owned_op_pending() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (adapter, supervisor) = interrupted_thread(home);
        write_inbox(
            home,
            &json!({"op": "send", "id": NATIVE, "text": "待機", "tries": 5}),
        );
        drain_secretary_batch(None, home, home).unwrap();
        let saved = pending_op(home);
        assert_eq!(saved["tries"], 5);
        assert!(uuid::Uuid::parse_str(saved["op_id"].as_str().unwrap()).is_ok());
        drain_secretary_batch(None, home, home).unwrap();
        assert_eq!(pending_op(home), saved);
        assert!(adapter.calls().is_empty());
        drain_secretary_batch(Some(&supervisor), home, home).unwrap();
        assert_eq!(adapter.calls().len(), 2);
    }

    #[test]
    fn secretary_send_survives_a_failed_resume_attempt() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (adapter, supervisor) = interrupted_thread(home);
        write_inbox(home, &json!({"op": "send", "id": THREAD, "text": "再開"}));
        drain_secretary_batch(Some(&Supervisor::new(vec![])), home, home).unwrap();
        assert_eq!(pending_op(home)["tries"], 1);
        drain_secretary_batch(Some(&supervisor), home, home).unwrap();
        let calls = adapter.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1],
            FakeOp::SendPrompt(vec![PromptPart::Text("再開".into())])
        );
    }

    #[test]
    fn concurrent_secretary_drains_keep_a_single_waiting_op() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (adapter, supervisor) = interrupted_thread(home);
        let mut script = FakeScript::new(NATIVE);
        script.after_start.push(AgentEvent::TurnStarted {
            turn_id: "busy".into(),
        });
        let busy = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let thread = ThreadId(THREAD.into());
        let session = event_replay::replay(home, THREAD).unwrap();
        busy.resume_saved(
            home,
            thread,
            &session,
            crate::session::PermissionMode::Supervised,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(busy.list()[0].status, SessionStatus::Running);
        write_inbox(home, &json!({"op": "send", "id": THREAD, "text": "待機"}));

        let lease = acquire_secretary_queue_lease(home).unwrap().unwrap();
        drain_secretary_batch(None, home, home).unwrap();
        drain_secretary_batch(Some(&busy), home, home).unwrap();
        assert!(home.join("inbox.jsonl").exists());
        assert!(!home.join("inbox.sqlite").exists());
        drop(lease);

        let start = Barrier::new(3);
        std::thread::scope(|scope| {
            for supervisor in [None, Some(&busy)] {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    drain_secretary_batch(supervisor, home, home).unwrap();
                });
            }
            start.wait();
        });
        let db = rusqlite::Connection::open(home.join("inbox.sqlite")).unwrap();
        let count: u32 = db
            .query_row(
                "SELECT count(*) FROM ops WHERE body IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert!(pending_op(home)["tries"].is_null());
        drop(busy);
        drain_secretary_batch(Some(&supervisor), home, home).unwrap();
        assert_eq!(adapter.calls().len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn secretary_queue_releases_lease_while_a_cloned_descriptor_is_alive() {
        let home_dir = tempfile::tempdir().unwrap();
        let home = home_dir.path();
        let (adapter, supervisor) = interrupted_thread(home);
        write_inbox(home, &json!({"op": "send", "id": THREAD, "text": "fork"}));
        let lease = acquire_secretary_queue_lease(home).unwrap().unwrap();
        let inherited = lease.0.try_clone().unwrap();
        drop(lease);

        drain_secretary_batch(Some(&supervisor), home, home).unwrap();
        assert_eq!(adapter.calls().len(), 2);
        drop(inherited);
    }
}
