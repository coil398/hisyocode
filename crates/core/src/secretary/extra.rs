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
mod tests;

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
            auto_archive: false,
            auto_archive_hours: archive_after_hours(),
        })
    }
}

pub fn get() -> Features {
    get_in(&home())
}

pub fn get_in(home: &std::path::Path) -> Features {
    crate::settings::plugins::load_config(home).features
}

pub fn save_in(home: &std::path::Path, f: Features) -> Result<Features, String> {
    let mut cfg = crate::settings::plugins::load_config(home);
    cfg.features = f.clone();
    crate::settings::plugins::save_config(home, &cfg)?;
    Ok(f)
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

fn ensure_op_id(op: &mut Value) -> bool {
    if op["op_id"].as_str().is_some_and(|id| !id.is_empty()) {
        return false;
    }
    op["op_id"] = json!(uuid::Uuid::new_v4().to_string());
    true
}

pub(crate) fn drain_secretary_queue(supervisor: &Supervisor) {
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
    supervisor: &Supervisor,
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
    supervisor: &Supervisor,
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
    let threads = supervisor.list();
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
            .and_then(|thread| supervisor.status(thread));
        if let Some(thread) = &owned {
            let busy = matches!(
                status,
                Some(SessionStatus::Running | SessionStatus::WaitingApproval)
            );
            if matches!(op, "send" | "assign") && (busy || sent.contains(&thread.0)) {
                pending += 1;
                log_secretary_op(op, target, op_id, "waiting", tries);
                continue;
            }
        }

        let needs_terminal = owned.is_none() && !target.is_empty();
        let terminal = if needs_terminal {
            let agents = scanned.get_or_insert_with(crate::scan::collect);
            agents.iter().find(|agent| {
                agent.id == target || agent.name == target || agent.session_id == target
            })
        } else {
            None
        };
        let missing = needs_terminal && terminal.is_none();
        let resume = match &owned {
            Some(thread)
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
        let result = match (op, &owned, terminal) {
            ("send" | "permit" | "whip" | "assign", Some(thread), _) => {
                let result = run_owned_op(supervisor, thread, status, request);
                if matches!(op, "send" | "assign" | "whip") && result.is_ok() {
                    sent.insert(thread.0.clone());
                }
                result
            }
            ("send" | "permit" | "whip" | "assign", _, Some(agent)) => {
                run_terminal_op(agent, op, id, text, action)
            }
            ("send" | "permit" | "whip" | "assign", _, _) => Err("エージェントがありません".into()),
            ("note", _, _) => crate::secretary::note(id.into(), text.into()).map(|()| "ok".into()),
            ("job-add", _, _) => {
                crate::secretary::work::add(if id.is_empty() { text } else { id }, text);
                Ok("ok".into())
            }
            ("job-done", _, _) => crate::secretary::work::done(id).map(|_| "ok".into()),
            ("issue", _, _) => {
                let title = if id.is_empty() { text } else { id };
                let result = crate::secretary::feedback::create(title.into(), text.into(), vec![]);
                audit("issue", title);
                result.map(|_| "ok".into())
            }
            ("bug", _, _) => {
                let title = if id.is_empty() { text } else { id };
                let result = crate::secretary::feedback::report_bug(title.into(), text.into(), vec![]);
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
            let job = crate::secretary::work::find(id)?;
            send(&crate::secretary::work::prompt(&job))?;
            crate::secretary::work::mark_assigned(&job.id, text)?;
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
    let declared = crate::providers::mode_filter::declared_for(provider);
    let current = supervisor.start_meta_current(thread).map_err(|error| error.to_string())?;
    let permission = owned_meta
        .and_then(|meta| meta.permission_mode.clone())
        .or_else(|| resume_meta.and_then(|meta| meta.permission_mode.clone()))
        .or_else(|| {
            current.map(|(_, params, _)| params.permission_mode)
        })
        .filter(|mode| crate::providers::mode_filter::allowed(declared.as_deref()).contains(mode))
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
        "assign" => crate::secretary::work::assign(id, text).map(|_| "ok".into()),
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

fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

#[cfg(test)]
mod secretary_queue_tests;
