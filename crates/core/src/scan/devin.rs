use super::*;

// Devin CLI は ~/.local/share/devin/cli/sessions.db に全セッションを持つ。
// ファイルを歩かず固定の1本だけ読む。
pub(super) fn scan_devin(root: PathBuf, now: u128, seen: &mut HashSet<String>) -> Vec<Agent> {
    let db = root.join("sessions.db");
    let Ok(meta) = fs::metadata(&db) else {
        return vec![];
    };
    // sessions.db は message_nodes に全文が入って数GBになりうるが、
    // 読むのは sessions テーブルとインデックス済みの直近メッセージだけなのでサイズは見ない
    // WAL モードでは書き込みは -wal に行き本体は checkpoint まで変わらない。
    // 本体が止まっていても -wal が動いていれば再スキャンするよう、mtime は大きい方を取る
    let wal_mtime = fs::metadata(db.with_extension("db-wal"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(now)
        .max(wal_mtime);
    let key = db.to_string_lossy().into_owned();
    seen.insert(key.clone());
    if let Ok(cache) = cache().lock() {
        if let Some(hit) = cache.dbs.get(&key) {
            if hit.mtime == mtime && hit.len == meta.len() {
                let mut out = hit.agents.clone();
                for s in &mut out {
                    touch_status(s, now);
                }
                return out;
            }
        }
    }
    // WSL の db は UNC 越しに開けない(WAL ロック)ので wsl.exe でクエリする
    #[cfg(windows)]
    let via_wsl = wsl_linux_path(&db).and_then(|(d, p)| scan_devin_wsl(&d, &p, &db, now));
    #[cfg(not(windows))]
    let via_wsl: Option<Vec<Agent>> = None;
    let mut agents = match via_wsl {
        Some(s) => s,
        None => match scan_devin_db(&db, now) {
            Ok(s) => s,
            Err(e) => {
                crate::dlog::kv("scan.devin", &[("err", &e.to_string())]);
                vec![]
            }
        },
    };
    for s in &mut agents {
        s.logs.clear();
        s.turns.clear();
    }
    if let Ok(mut cache) = cache().lock() {
        cache.dbs.insert(
            key,
            CachedDb {
                mtime,
                len: meta.len(),
                agents: agents.clone(),
            },
        );
    }
    agents
}

pub(super) struct DevinRow {
    pub(super) id: String,
    pub(super) cwd: String,
    pub(super) model: String,
    pub(super) created: u64,
    pub(super) beat: u64,
    pub(super) title: String,
    pub(super) hidden: bool,
    // wsl.exe sqlite3 経路ではクエリで一括取得済み
    pub(super) tokens: Option<(u64, u64, u64)>,
    pub(super) last_msg: Option<String>,
}

pub(super) fn pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        return Path::new(&format!("/proc/{pid}")).exists();
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        return crate::sys::cmd("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    #[cfg(windows)]
    {
        return crate::sys::cmd("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&format!(",\"{pid}\"")))
            .unwrap_or(false);
    }
    #[allow(unreachable_code)]
    false
}

// Windows: \\wsl.localhost\<distro>\home\... → (distro, /home/...)
#[cfg(windows)]
pub(crate) fn wsl_linux_path(p: &Path) -> Option<(String, String)> {
    crate::agent::location::unc_linux(&p.to_string_lossy())
}

// WSL 内の pid 群の生存を wsl.exe 1回で判定(Windows の tasklist には Linux pid は出ない)。
// wsl.exe は引数中の $VAR を Windows 環境変数として展開してしまうので、
// シェルスクリプトは渡さず /proc 列挙で済ませる
#[cfg(windows)]
fn pids_alive_wsl(distro: &str, pids: &[u32]) -> HashSet<u32> {
    if pids.is_empty() {
        return HashSet::new();
    }
    let Ok(out) = crate::sys::cmd("wsl.exe")
        .args(["-d", distro, "--", "ls", "/proc"])
        .output()
    else {
        return HashSet::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let existing: HashSet<u32> = text
        .split_whitespace()
        .filter_map(|t| t.parse::<u32>().ok())
        .collect();
    pids.iter().copied().filter(|p| existing.contains(p)).collect()
}

// devin の lock(<sid>.lock に acp backend の pid)とログ/transcript の mtime で生存と活動時刻を拾う。
// last_activity_at はメッセージ確定時しか動かないので、長いターン中は lock/log が命綱。
// relevant には結果に出しうる sid だけ渡す(9P 越しでも読むのは対象の lock だけ)
fn devin_liveness(
    root: &Path,
    relevant: &HashSet<String>,
    alive: impl Fn(&[u32]) -> HashSet<u32>,
) -> (HashSet<String>, HashMap<String, u64>) {
    let mut live = HashSet::new();
    let mut beats: HashMap<String, u64> = HashMap::new();
    let mut lock_pid: Vec<(String, u32)> = Vec::new();
    if let Ok(rd) = fs::read_dir(root.join("session_locks")) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("lock") {
                continue;
            }
            let sid = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !relevant.contains(&sid) {
                continue;
            }
            if let Some(pid) = fs::read_to_string(&p)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                lock_pid.push((sid, pid));
            }
        }
    }
    let pids: Vec<u32> = lock_pid.iter().map(|(_, p)| *p).collect();
    let alive_pids = alive(&pids);
    crate::dlog::kv(
        "devin.liveness",
        &[
            ("locks", &lock_pid.len().to_string()),
            ("alive", &alive_pids.len().to_string()),
        ],
    );
    let mut log_beat: HashMap<u32, u64> = HashMap::new();
    if !alive_pids.is_empty() {
        if let Ok(rd) = fs::read_dir(root.join("logs")) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !(name.starts_with("devin_") && name.ends_with(".log")) {
                    continue;
                }
                let Some(pid) = name
                    .trim_end_matches(".log")
                    .rsplit('_')
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                if !alive_pids.contains(&pid) {
                    continue;
                }
                let mt = fs::metadata(e.path())
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let cur = log_beat.entry(pid).or_insert(0);
                if mt > *cur {
                    *cur = mt;
                }
            }
        }
    }
    for (sid, pid) in lock_pid {
        if !alive_pids.contains(&pid) {
            continue;
        }
        let mut b = log_beat.get(&pid).copied().unwrap_or(0);
        let tp = root.join("transcripts").join(format!("{sid}.json"));
        if let Ok(t) = fs::metadata(&tp).and_then(|m| m.modified()) {
            if let Ok(d) = t.duration_since(UNIX_EPOCH) {
                b = b.max(d.as_millis() as u64);
            }
        }
        live.insert(sid.clone());
        beats.insert(sid, b);
    }
    (live, beats)
}

pub(super) fn scan_devin_db(path: &Path, now: u128) -> Result<Vec<Agent>, rusqlite::Error> {
    let conn = open_scan_db(path)?;
    let root_dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let has_sessions = match conn
        .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='sessions'")
        .and_then(|mut s| s.exists([]))
    {
        Ok(v) => v,
        Err(e) => {
            crate::dlog::kv("scan.devin", &[("stage", "has_sessions"), ("err", &e.to_string())]);
            return Ok(vec![]);
        }
    };
    if !has_sessions {
        crate::dlog::kv("scan.devin", &[("stage", "no_table"), ("p", &path.to_string_lossy())]);
        return Ok(vec![]);
    }
    let mut stmt = conn.prepare(
        "SELECT id, working_directory, model, created_at, last_activity_at, title, hidden FROM sessions",
    )?;
    let mut rows = stmt.query([])?;
    let mut list = Vec::new();
    while let Some(row) = rows.next()? {
        let sec = |i: usize| -> u64 {
            let n = row.get::<_, i64>(i).unwrap_or(0).max(0) as u64;
            if n < 1_000_000_000_000 {
                n * 1000
            } else {
                n
            }
        };
        list.push(DevinRow {
            id: row.get::<_, String>(0).unwrap_or_default(),
            cwd: row.get::<_, String>(1).unwrap_or_default(),
            model: row.get::<_, String>(2).unwrap_or_default(),
            created: sec(3),
            beat: sec(4),
            title: row.get::<_, Option<String>>(5).ok().flatten().unwrap_or_default(),
            hidden: row.get::<_, i64>(6).unwrap_or(0) != 0,
            tokens: None,
            last_msg: None,
        });
    }
    drop(rows);
    drop(stmt);
    let relevant: HashSet<String> = list
        .iter()
        .filter(|r| !r.hidden && !r.id.is_empty())
        .map(|r| r.id.clone())
        .collect();
    let (live, live_beats) = devin_liveness(&root_dir, &relevant, |pids| {
        pids.iter().copied().filter(|p| pid_alive(*p)).collect()
    });
    let detail = |sid: &str| (devin_tokens(&conn, sid), devin_last_event(&conn, sid));
    devin_build_agents(list, now, &live, &live_beats, path, detail)
}

// DevinRow → Agent 変換の共通部。detail は (tokens, 最終イベント文字列) を返す
pub(super) fn devin_build_agents(
    list: Vec<DevinRow>,
    now: u128,
    live: &HashSet<String>,
    live_beats: &HashMap<String, u64>,
    path: &Path,
    detail: impl Fn(&str) -> ((u64, u64, u64), String),
) -> Result<Vec<Agent>, rusqlite::Error> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let rows_n = list.len();
    for r in list {
        if r.hidden || r.id.is_empty() {
            continue;
        }
        let beat = r
            .beat
            .max(live_beats.get(&r.id).copied().unwrap_or(0));
        if now.saturating_sub(beat as u128) > walk_ms() && !live.contains(&r.id) {
            skipped += 1;
            continue;
        }
        let ((tokens_in, tokens_out, cached), ev_raw) = if let Some(t) = r.tokens {
            (t, r.last_msg.as_deref().map(devin_event_text).unwrap_or_default())
        } else {
            detail(&r.id)
        };
        let ev = {
            let s = strip_wrapper(&ev_raw);
            if s.is_empty() {
                "—".into()
            } else {
                s
            }
        };
        let slug = Path::new(&r.cwd)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| r.id.clone());
        // Devin のサブエージェントは /tmp 配下の一時 cwd で <role-instructions> 始まり。
        // 名前はタグの中のロール名(タグでない末尾の単語)。title は途中で切れていることがある
        let (agent_kind, name) = if r.title.starts_with("<role-instructions") {
            let role = r
                .title
                .split("</role-instructions>")
                .next()
                .and_then(|s| s.split('>').nth(1))
                .and_then(|s| s.split_whitespace().filter(|w| !w.contains('<')).last())
                .unwrap_or("サブ");
            ("サブ", role.to_string())
        } else if r.title.is_empty() {
            ("", slug.clone())
        } else {
            let title = strip_wrapper(&r.title);
            if title.is_empty() {
                ("", slug.clone())
            } else {
                ("", title)
            }
        };
        let age = now.saturating_sub(beat as u128);
        // プロセスが生きていれば open 中。活動が新しければ実行中、古ければ入力待ち
        let status = if age < RUNNING_MS {
            "running"
        } else if live.contains(&r.id) && age < WAITING_MS {
            "waiting"
        } else {
            "idle"
        };
        let mut token_stats = TokenUse {
            input: tokens_in,
            cached,
            output: tokens_out,
            ..TokenUse::default()
        };
        token_stats.fill();
        out.push(Agent {
            id: format!("devin:{}", r.id),
            title_from_provider: agent_kind.is_empty() && crate::providers::provider_titles::usable(&r.title).is_some(),
            name,
            slug,
            status: status.into(),
            runtime: "devin".into(),
            model: r.model,
            provider: String::new(),
            task: clip(&ev, 80),
            last_event: clip(&ev, 100),
            started_at: r.created,
            last_beat_at: beat,
            tokens_in,
            tokens_out,
            token_stats,
            files: vec![],
            logs: vec![],
            heartbeat: heartbeat_from(&[r.created, beat], now),
            waiting_notified: false,
            session_id: r.id.clone(),
            cwd: r.cwd,
            path: path.to_string_lossy().into(),
            turns: vec![],
            goal: String::new(),
            thread_goal: None,
            permit: Permit::default(),
            parent_id: String::new(),
            agent_kind: agent_kind.into(),
            touching: String::new(),
            host: String::new(),
            host_ip: String::new(),
            host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
        });
    }
    crate::dlog::kv(
        "scan.devin",
        &[
            ("rows", &rows_n.to_string()),
            ("kept", &out.len().to_string()),
            ("skipped", &skipped.to_string()),
            ("live", &live.len().to_string()),
        ],
    );
    Ok(out)
}

// WSL 側の sessions.db を wsl.exe 経由で読む。
// UNC 越しの rusqlite は WAL の共有ロックが取れず database is locked になるため、
// クエリは WSL 内で実行して JSON だけ受け取る。要 WSL 側の sqlite3
#[cfg(windows)]
const DEVIN_WSL_SQL: &str = "SELECT s.id, s.working_directory AS cwd, s.model, \
 s.created_at, s.last_activity_at, s.title, s.hidden, \
 (SELECT COALESCE(SUM(json_extract(m.chat_message,'$.metadata.metrics.input_tokens')),0) FROM message_nodes m WHERE m.session_id=s.id AND json_extract(m.chat_message,'$.role')='assistant') AS tin, \
 (SELECT COALESCE(SUM(json_extract(m.chat_message,'$.metadata.metrics.output_tokens')),0) FROM message_nodes m WHERE m.session_id=s.id AND json_extract(m.chat_message,'$.role')='assistant') AS tout, \
 (SELECT COALESCE(SUM(json_extract(m.chat_message,'$.metadata.metrics.cache_read_tokens')),0) FROM message_nodes m WHERE m.session_id=s.id AND json_extract(m.chat_message,'$.role')='assistant') AS tcache, \
 (SELECT m.chat_message FROM message_nodes m WHERE m.session_id=s.id AND json_extract(m.chat_message,'$.role') IN ('user','assistant') ORDER BY m.row_id DESC LIMIT 1) AS lastmsg \
 FROM sessions s";

#[cfg(windows)]
fn scan_devin_wsl(distro: &str, linux_db: &str, db_path: &Path, now: u128) -> Option<Vec<Agent>> {
    let out = crate::sys::cmd("wsl.exe")
        .args([
            "-d",
            distro,
            "--exec",
            "sqlite3",
            "-readonly",
            "-json",
            linux_db,
            DEVIN_WSL_SQL,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        crate::dlog::kv(
            "scan.devin",
            &[("stage", "wsl"), ("err", &String::from_utf8_lossy(&out.stderr))],
        );
        return None;
    }
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).ok()?;
    let sec = |v: Option<&Value>| -> u64 {
        let n = v.and_then(|x| x.as_i64()).unwrap_or(0).max(0) as u64;
        if n < 1_000_000_000_000 {
            n * 1000
        } else {
            n
        }
    };
    let mut list = Vec::new();
    for r in rows {
        let g = |k: &str| r.get(k);
        let f64u = |k: &str| g(k).and_then(|x| x.as_f64()).unwrap_or(0.0) as u64;
        list.push(DevinRow {
            id: g("id").and_then(|x| x.as_str()).unwrap_or("").into(),
            cwd: g("cwd").and_then(|x| x.as_str()).unwrap_or("").into(),
            model: g("model").and_then(|x| x.as_str()).unwrap_or("").into(),
            created: sec(g("created_at")),
            beat: sec(g("last_activity_at")),
            title: g("title").and_then(|x| x.as_str()).unwrap_or("").into(),
            hidden: g("hidden").and_then(|x| x.as_i64()).unwrap_or(0) != 0,
            tokens: Some((f64u("tin"), f64u("tout"), f64u("tcache"))),
            last_msg: g("lastmsg").and_then(|x| x.as_str()).map(|s| s.to_string()),
        });
    }
    let root_dir = db_path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let relevant: HashSet<String> = list
        .iter()
        .filter(|r| !r.hidden && !r.id.is_empty())
        .map(|r| r.id.clone())
        .collect();
    let d = distro.to_string();
    let (live, live_beats) = devin_liveness(&root_dir, &relevant, move |pids| {
        pids_alive_wsl(&d, pids)
    });
    devin_build_agents(list, now, &live, &live_beats, db_path, |_| {
        ((0, 0, 0), "—".into())
    })
    .ok()
}

fn devin_tokens(conn: &rusqlite::Connection, sid: &str) -> (u64, u64, u64) {
    conn.query_row(
        "SELECT COALESCE(SUM(json_extract(chat_message,'$.metadata.metrics.input_tokens')),0), \
         COALESCE(SUM(json_extract(chat_message,'$.metadata.metrics.output_tokens')),0), \
         COALESCE(SUM(json_extract(chat_message,'$.metadata.metrics.cache_read_tokens')),0) \
         FROM message_nodes WHERE session_id=?1 AND json_extract(chat_message,'$.role')='assistant'",
        [sid],
        |row| {
            Ok((
                row.get::<_, f64>(0).unwrap_or(0.0) as u64,
                row.get::<_, f64>(1).unwrap_or(0.0) as u64,
                row.get::<_, f64>(2).unwrap_or(0.0) as u64,
            ))
        },
    )
    .unwrap_or((0, 0, 0))
}

fn devin_event_text(raw: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return clip(raw, 100);
    };
    // assistant のツール呼び出しは title("Ran …" / "Read file")が一番簡潔
    if let Some(tools) = v
        .get("metadata")
        .and_then(|m| m.get("extensions"))
        .and_then(|e| e.get("chisel/tool_call_content"))
        .and_then(|t| t.as_object())
    {
        if let Some(title) = tools
            .values()
            .filter_map(|t| t.get("title").and_then(|x| x.as_str()))
            .last()
        {
            return title.into();
        }
    }
    let raw = devin_msg_text(&v);
    if raw.is_empty() {
        "—".into()
    } else {
        clip(&raw, 100)
    }
}

fn devin_last_event(conn: &rusqlite::Connection, sid: &str) -> String {
    let raw: Option<String> = conn
        .query_row(
            "SELECT chat_message FROM message_nodes WHERE session_id=?1 \
             AND json_extract(chat_message,'$.role') IN ('user','assistant') \
             ORDER BY row_id DESC LIMIT 1",
            [sid],
            |row| row.get(0),
        )
        .ok();
    match raw {
        Some(r) => devin_event_text(&r),
        None => "—".into(),
    }
}

// assistant 応答は {"status":"completed","summary":"…"} の封筒に包まれることがある
fn devin_msg_text(v: &Value) -> String {
    let raw = match v.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|x| x.as_str()))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    };
    if let Ok(inner) = serde_json::from_str::<Value>(&raw) {
        for k in ["summary", "text", "message", "result"] {
            if let Some(t) = inner.get(k).and_then(|x| x.as_str()) {
                return t.into();
            }
        }
    }
    raw
}

// 詳細を開いたときだけ message_nodes から会話を組み立てる。
// 一覧では重いので拾わない（scan_devin で turns/logs はクリアしてある）。
pub(super) fn devin_detail(s: &mut Agent) {
    let Ok(conn) = open_scan_db(Path::new(&s.path)) else {
        return;
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT chat_message FROM message_nodes WHERE session_id=?1 \
         AND json_extract(chat_message,'$.role') IN ('user','assistant','tool') \
         ORDER BY row_id DESC LIMIT 400",
    ) else {
        return;
    };
    let rows: Vec<String> = stmt
        .query_map([s.session_id.as_str()], |r| r.get(0))
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    for (i, raw) in rows.iter().rev().enumerate() {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let role = v.get("role").and_then(|x| x.as_str()).unwrap_or("");
        let at = v
            .pointer("/metadata/created_at")
            .and_then(|x| x.as_str())
            .and_then(|t| datetime_ms(t))
            .unwrap_or(0);
        let text = devin_msg_text(&v);
        if role == "assistant" {
            // ツール呼び出しはタイトルを動作ログへ
            let ev = devin_event_text(raw);
            if ev != "—" && ev != text {
                s.logs.push(LogLine {
                    id: format!("{}:t:{}", s.id, i),
                    at,
                    stream: "tool".into(),
                    text: clip(&ev, 800),
                    role: "assistant".into(),
                });
            }
        } else if role == "tool" {
            s.logs.push(LogLine {
                id: format!("{}:t:{}", s.id, i),
                at,
                stream: "tool".into(),
                text: clip(&devin_event_text(raw), 800),
                role: "tool".into(),
            });
            continue;
        }
        let reasoning = v
            .get("thinking")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if text.is_empty() && reasoning.is_empty() {
            continue;
        }
        let text = if role == "user" {
            strip_wrapper(&text)
        } else {
            human_text(&text)
        };
        if text.is_empty() && reasoning.is_empty() {
            continue;
        }
        s.turns.push(Turn {
            id: format!("{}:{}", s.id, i),
            at,
            role: role.into(),
            text: clip_body(&text, 4000),
            reasoning: clip_reason(&reasoning, 8000),
            images: vec![],
        });
    }
}
