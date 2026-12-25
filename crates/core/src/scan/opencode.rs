use super::*;

pub(super) fn scan_opencode_storage(
    root: PathBuf,
    now: u128,
    budget: &mut usize,
    seen_files: &mut HashSet<String>,
    history: bool,
) -> Vec<Agent> {
    let mut out = scan_jsonl(root.join("project"), "opencode", now, budget, seen_files, history);
    out.extend(scan_json_dir(root.join("project"), "opencode", now, budget, seen_files, history));
    out.extend(scan_json_dir(root.join("data"), "opencode", now, budget, seen_files, history));
    out
}

pub(super) fn scan_opencode_db(path: &Path, now: u128, history: bool) -> Result<Vec<Agent>, rusqlite::Error> {
    let conn = open_scan_db(path)?;
    let has_table = |table: &str| conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)", [table], |row| row.get::<_, bool>(0),
    ).unwrap_or(false);
    let mut out = Vec::new();
    if history && has_table("session_v2") {
        out = opencode_session_rows(&conn, path, "session_v2", now, history)?;
    }
    if let Some(table) = ["session", "sessions"].into_iter().find(|table| has_table(table)) {
        let mut legacy = opencode_session_rows(&conn, path, table, now, history)?;
        if !out.is_empty() {
            let migrated: HashSet<_> = out.iter().map(|agent| agent.session_id.as_str()).collect();
            legacy.retain(|agent| !migrated.contains(agent.session_id.as_str()));
        }
        out.extend(legacy);
    }
    if history {
        let mut excerpts = OpenCodeExcerpts::new(&conn)?;
        out.retain_mut(|agent| match excerpts.fill(agent) {
            Ok(has_prompt) => has_prompt,
            Err(error) => {
                crate::dlog::kv("terminal_history.opencode.excerpts", &[
                    ("id", &agent.session_id), ("error", &error.to_string()),
                ]);
                false
            }
        });
        return Ok(out);
    }
    // セッション設定の更新と、直近メッセージの処理を区別する。
    let mut activity = conn.prepare(
        "SELECT max(m.time_updated, coalesce((SELECT max(p.time_updated) FROM part p \
         WHERE p.message_id=m.id), 0)), json_extract(m.data,'$.role'), \
         json_extract(m.data,'$.time.completed'), json_extract(m.data,'$.finish'), \
         json_type(m.data,'$.error') \
         FROM message m WHERE m.session_id=?1 ORDER BY m.time_created DESC, m.id DESC LIMIT 1",
    ).ok();
    // 最新の text part を last_event に。part は session_id 索引で軽い
    for s in &mut out {
        if let Some(stmt) = &mut activity {
            if let Ok((beat, open)) = stmt.query_row([s.session_id.as_str()], |row| {
                let beat: u64 = row.get(0)?;
                let role: Option<String> = row.get(1)?;
                let completed: Option<u64> = row.get(2)?;
                let finish: Option<String> = row.get(3)?;
                let error: Option<String> = row.get(4)?;
                let open = match role.as_deref() {
                    Some("user") => true,
                    Some("assistant") => {
                        (completed.is_none() || finish.as_deref() == Some("tool-calls"))
                            && error.as_deref().is_none_or(|kind| kind == "null")
                    }
                    _ => false,
                };
                Ok((beat, open))
            }) {
                s.last_beat_at = beat;
                if open && now.saturating_sub(beat as u128) < RUNNING_MS {
                    s.status = "running".into();
                }
                pulse_heartbeat(&mut s.heartbeat, beat, now);
            }
        }
        let ev = conn
            .query_row(
                "SELECT p.data FROM part p WHERE p.session_id=?1 \
                 AND json_extract(p.data,'$.type')='text' \
                 ORDER BY p.time_created DESC LIMIT 1",
                [s.session_id.as_str()],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|d| serde_json::from_str::<Value>(&d).ok())
            .and_then(|v| {
                v.get("text")
                    .and_then(|x| x.as_str())
                    .map(|t| t.to_string())
            });
        if let Some(ev) = ev {
            let ev = strip_wrapper(&ev);
            if !ev.is_empty() {
                s.task = clip(&ev, 80);
                s.last_event = clip(&ev, 100);
            }
        }
    }
    Ok(out)
}

fn opencode_session_rows(
    conn: &rusqlite::Connection, path: &Path, table: &str, now: u128, history: bool,
) -> rusqlite::Result<Vec<Agent>> {
    let mut stmt = conn.prepare(&format!("SELECT * FROM {table}"))?;
    let cols: Vec<String> = stmt.column_names().iter().map(|name| name.to_string()).collect();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if let Some(mut agent) = agent_from_sql_row(row, &cols, now, history) {
            agent.path = path.to_string_lossy().into_owned();
            out.push(agent);
        }
    }
    Ok(out)
}

fn agent_from_sql_row(row: &rusqlite::Row<'_>, cols: &[String], now: u128, history: bool) -> Option<Agent> {
    let id = sql_str(row, cols, &["id", "session_id", "sessionID"]).unwrap_or_else(|| "oc".into());
    let archived = sql_i64(row, cols, &["time_archived", "archived_at", "archived"]);
    if archived.map(|v| v > 0).unwrap_or(false) {
        return None;
    }
    let updated = sql_time(row, cols, &["time_updated", "updated_at", "updated", "mtime", "time"]);
    let created = sql_time(row, cols, &["time_created", "created_at", "created"]).unwrap_or(updated.unwrap_or(now as u64));
    let beat = updated.unwrap_or(created);
    if !history && now.saturating_sub(beat as u128) > walk_ms() {
        return None;
    }
    let cwd = sql_str(row, cols, &["directory", "cwd", "project", "path"]).unwrap_or_default();
    let stored_title = sql_str(row, cols, &["title", "name", "summary"]);
    let title_from_provider = stored_title.as_deref().and_then(crate::providers::provider_titles::opencode_title).is_some();
    let title = stored_title
        .as_deref()
        .and_then(crate::providers::provider_titles::opencode_title)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            Path::new(&cwd)
                .file_name()
                .map(|s| s.to_string_lossy().into())
                .unwrap_or_else(|| id.clone())
        });
    let tokens_in = sql_i64(row, cols, &["tokens_input", "input_tokens"])
        .map(|v| v.max(0) as u64)
        .unwrap_or(0);
    let tokens_out = sql_i64(row, cols, &["tokens_output", "output_tokens"])
        .map(|v| v.max(0) as u64)
        .unwrap_or(0);
    let cached = sql_i64(row, cols, &["tokens_cache_read", "cache_read_tokens"])
        .map(|v| v.max(0) as u64)
        .unwrap_or(0);
    let mut token_stats = TokenUse {
        input: tokens_in,
        cached,
        output: tokens_out,
        ..TokenUse::default()
    };
    token_stats.fill();
    let parent = sql_str(row, cols, &["parent_id", "parent_session_id"]).unwrap_or_default();
    let model_raw = sql_str(row, cols, &["model"]);
    let model_json = model_raw.as_deref().and_then(|m| serde_json::from_str::<Value>(m).ok());
    Some(Agent {
        id: format!("opencode:{id}"),
        name: title.clone(),
        title_from_provider,
        slug: Path::new(&cwd)
            .file_name()
            .map(|s| s.to_string_lossy().into())
            .unwrap_or(title),
        status: "idle".into(),
        runtime: "opencode".into(),
        // model カラムは {"id":"deepseek-v4-flash","providerID":..} の JSON
        model: model_json
            .as_ref()
            .and_then(|v| v.get("id").or_else(|| v.get("modelID")).and_then(|x| x.as_str()))
            .map(String::from)
            .or(model_raw.clone())
            .unwrap_or_default(),
        provider: model_json
            .as_ref()
            .and_then(|v| v.get("providerID").and_then(|x| x.as_str()))
            .unwrap_or_default()
            .into(),
        task: "—".into(),
        last_event: "—".into(),
        started_at: created,
        last_beat_at: beat,
        tokens_in,
        tokens_out,
        token_stats,
        files: vec![],
        logs: vec![],
        heartbeat: heartbeat_from(&[created, beat], now),
        waiting_notified: false,
        session_id: id.clone(),
        cwd,
        path: String::new(),
        turns: vec![],
        goal: String::new(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: parent.clone(),
        agent_kind: if parent.is_empty() {
            String::new()
        } else {
            "サブ".into()
        },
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
    })
}

// 一覧の抜粋は先頭のユーザー発言と末尾の発言を取得する。
struct OpenCodeExcerpts<'a> {
    v2: Option<ExcerptQueries<'a>>,
    legacy: Option<ExcerptQueries<'a>>,
}

pub(super) struct ExcerptQueries<'a> {
    pub(super) first: rusqlite::Statement<'a>,
    pub(super) last: rusqlite::Statement<'a>,
}

fn sqlite_has_table(conn: &rusqlite::Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )
}

impl<'a> OpenCodeExcerpts<'a> {
    pub(super) fn new(conn: &'a rusqlite::Connection) -> rusqlite::Result<Self> {
        let v2 = if sqlite_has_table(conn, "session_message")? {
            let split = if sqlite_has_table(conn, "session_part")? {
                "(SELECT json_extract(p.data,'$.text') FROM session_part p
                  WHERE p.message_id=m.id AND p.type='text' ORDER BY p.ordinal LIMIT 1),"
            } else {
                ""
            };
            Some(ExcerptQueries {
                first: conn.prepare(
                    "SELECT substr(json_extract(data,'$.text'), 1, 240)
                     FROM session_message WHERE session_id=?1 AND type='user' ORDER BY seq LIMIT 1",
                )?,
                last: conn.prepare(&format!(
                    "SELECT substr(coalesce(json_extract(m.data,'$.text'), {split}
                            (SELECT json_extract(block.value,'$.text')
                             FROM json_each(m.data,'$.content') block
                             WHERE json_extract(block.value,'$.type')='text' LIMIT 1)), 1, 240)
                     FROM session_message m WHERE m.session_id=?1 AND m.type IN ('user','assistant')
                     ORDER BY m.seq DESC LIMIT 1",
                ))?,
            })
        } else {
            None
        };
        let legacy = if sqlite_has_table(conn, "part")? && sqlite_has_table(conn, "message")? {
            Some(ExcerptQueries {
                first: conn.prepare(
                    "SELECT substr(json_extract(p.data,'$.text'), 1, 240)
                     FROM part p JOIN message m ON m.id=p.message_id
                     WHERE p.session_id=?1 AND json_extract(p.data,'$.type')='text'
                       AND json_extract(m.data,'$.role')='user' ORDER BY p.time_created, p.id LIMIT 1",
                )?,
                last: conn.prepare(
                    "SELECT substr(json_extract(p.data,'$.text'), 1, 240)
                     FROM part p WHERE p.session_id=?1 AND json_extract(p.data,'$.type')='text'
                     ORDER BY p.time_created DESC, p.id DESC LIMIT 1",
                )?,
            })
        } else {
            None
        };
        Ok(Self { v2, legacy })
    }

    pub(super) fn fill(&mut self, agent: &mut Agent) -> rusqlite::Result<bool> {
        use rusqlite::OptionalExtension;
        let id = agent.session_id.as_str();
        for queries in [&mut self.v2, &mut self.legacy].into_iter().flatten() {
            let Some(first) = queries.first.query_row([id], |row| row.get::<_, Option<String>>(0))
                .optional()?.flatten().filter(|text| !text.trim().is_empty()) else { continue };
            agent.first_text = strip_wrapper(&first);
            agent.last_event = queries.last.query_row([id], |row| row.get::<_, Option<String>>(0))
                .optional()?.flatten().unwrap_or_default();
            return Ok(true);
        }
        Ok(false)
    }
}

// OpenCode 2.x は発言を session_message と session_part に記録する。
pub(super) fn opencode_terminal_v2_detail(conn: &rusqlite::Connection, agent: &mut Agent) -> rusqlite::Result<()> {
    if !sqlite_has_table(conn, "session_message")? {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "SELECT id, type, time_created, data FROM session_message WHERE session_id=?1
         AND type IN ('user','assistant') ORDER BY seq",
    )?;
    let mut rows = stmt.query([agent.session_id.as_str()])?;
    let mut parts = sqlite_has_table(conn, "session_part")?.then(|| conn.prepare(
        "SELECT json_extract(data,'$.text') FROM session_part WHERE message_id=?1 AND type='text' ORDER BY ordinal",
    )).transpose()?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let role: String = row.get(1)?;
        let at = row.get(2)?;
        let data: String = row.get(3)?;
        let Ok(data) = serde_json::from_str::<Value>(&data) else { continue };
        let text = if role == "user" {
            strip_wrapper(data["text"].as_str().unwrap_or_default())
        } else {
            let mut blocks = match &mut parts {
                Some(parts) => parts.query_map([id.as_str()], |row| row.get::<_, Option<String>>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?.into_iter().flatten().collect(),
                None => Vec::new(),
            };
            blocks.extend(data["content"].as_array().into_iter().flatten()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str().map(str::to_owned)));
            human_text(&blocks.join("\n"))
        };
        if !text.is_empty() {
            agent.turns.push(Turn { id, at, role, text, reasoning: String::new(), images: Vec::new() });
        }
    }
    Ok(())
}

pub(super) fn opencode_terminal_legacy_detail(conn: &rusqlite::Connection, agent: &mut Agent) -> rusqlite::Result<()> {
    if !sqlite_has_table(conn, "part")? || !sqlite_has_table(conn, "message")? {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "SELECT p.id, p.time_created, coalesce(json_extract(m.data,'$.role'), 'assistant'),
                json_extract(p.data,'$.text')
         FROM part p LEFT JOIN message m ON m.id=p.message_id
         WHERE p.session_id=?1 AND json_extract(p.data,'$.type')='text'
         ORDER BY p.time_created, p.id",
    )?;
    let mut rows = stmt.query([agent.session_id.as_str()])?;
    while let Some(row) = rows.next()? {
        let role: String = row.get(2)?;
        let Some(raw): Option<String> = row.get(3)? else { continue };
        let text = match role.as_str() {
            "user" => strip_wrapper(&raw),
            "assistant" => human_text(&raw),
            _ => continue,
        };
        if !text.is_empty() {
            agent.turns.push(Turn {
                id: row.get(0)?, at: row.get(1)?, role, text, reasoning: String::new(), images: Vec::new(),
            });
        }
    }
    Ok(())
}

// OpenCode 1.x の詳細は part テーブルから組み立てる。
pub(super) fn opencode_detail(s: &mut Agent) {
    let Ok(conn) = open_scan_db(Path::new(&s.path)) else {
        return;
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT p.data, m.data, p.time_created, m.id FROM part p \
         LEFT JOIN message m ON m.id = p.message_id \
         WHERE p.session_id = ?1 ORDER BY p.time_created DESC LIMIT 400",
    ) else {
        return;
    };
    let rows: Vec<(String, Option<String>, i64, Option<String>)> = stmt
        .query_map([s.session_id.as_str()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    let mut pending_reason = String::new();
    let mut seen_message = HashSet::new();
    for (i, (pdata, mdata, at, message_id)) in rows.iter().rev().enumerate() {
        let Ok(pv) = serde_json::from_str::<Value>(pdata) else {
            continue;
        };
        let message = mdata.as_deref().and_then(|m| serde_json::from_str::<Value>(m).ok());
        let role = message
            .as_ref()
            .and_then(|v| v.get("role").and_then(|x| x.as_str()).map(|x| x.to_string()))
            .unwrap_or_else(|| "assistant".into());
        let typ = pv.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let at = (*at).max(0) as u64;
        if let Some(id) = message_id.as_deref().filter(|id| !id.is_empty()) {
            if seen_message.insert(id.to_string()) {
                if let Some(message) = message.as_ref() {
                    opencode_note_message(&mut s.opencode, message, at);
                    if let Some((class, text)) = opencode_message_failure(message) {
                        s.opencode.items.push((
                            at,
                            TurnItem::Error {
                                class: class.clone(),
                                message: text,
                            },
                        ));
                        s.opencode.failed.push((at, class));
                    }
                }
            }
        }
        match typ {
            "text" => {
                let text = pv.get("text").and_then(|x| x.as_str()).unwrap_or("");
                let text = if role == "user" {
                    strip_wrapper(text)
                } else {
                    human_text(text)
                };
                if text.is_empty() && pending_reason.is_empty() {
                    continue;
                }
                let mut t = Turn {
                    id: format!("{}:{}", s.id, i),
                    at,
                    role: if role == "user" { "user".into() } else { "assistant".into() },
                    text: clip_body(&text, 4000),
                    reasoning: clip_reason(&pending_reason, 8000),
                    images: vec![],
                };
                if t.role == "user" {
                    t.reasoning.clear();
                    if !text.is_empty() {
                        s.opencode.markers.push(OpenCodeMarker {
                            started_at: at,
                            completed_at: 0,
                            end: OpenCodeEnd::Open,
                            usage: None,
                        });
                    }
                }
                pending_reason.clear();
                s.turns.push(t);
                s.logs.push(LogLine {
                    id: format!("{}:{}", s.id, i),
                    at,
                    stream: "stdout".into(),
                    text: clip(&text, 800),
                    role: role.clone(),
                });
            }
            "reasoning" => {
                let chunk = pv.get("text").and_then(|x| x.as_str()).unwrap_or("");
                if !chunk.is_empty() {
                    if !pending_reason.is_empty() {
                        pending_reason.push('\n');
                    }
                    pending_reason.push_str(chunk);
                    s.logs.push(LogLine {
                        id: format!("{}:r:{}", s.id, i),
                        at,
                        stream: "system".into(),
                        text: clip_reason(chunk, 8000),
                        role: "reasoning".into(),
                    });
                }
            }
            "tool" => {
                let tool = pv.get("tool").and_then(|x| x.as_str()).unwrap_or("");
                let input = pv
                    .pointer("/state/input")
                    .and_then(|i| {
                        i.get("command")
                            .or_else(|| i.get("description"))
                            .or_else(|| i.get("filePath"))
                            .or_else(|| i.get("path"))
                            .or_else(|| i.get("pattern"))
                    })
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                s.logs.push(LogLine {
                    id: format!("{}:t:{}", s.id, i),
                    at,
                    stream: "tool".into(),
                    text: clip(&format!("{tool} {input}").trim().to_string(), 800),
                    role: "tool".into(),
                });
                if let Some(item) = opencode_shell_command(&pv, at) {
                    s.opencode.items.push((at, item));
                }
                if let Some(item) = opencode_file_change(&pv) {
                    s.opencode.items.push((at, item));
                }
                if let Some(item) = opencode_plan(&pv) {
                    s.opencode.items.push((at, item));
                }
                if let Some(item) = opencode_tool_error(&pv) {
                    s.opencode.items.push((at, item));
                }
            }
            _ => {}
        }
    }
}

/// 開いている発話へ assistant `message.data` を一度だけ載せる。
/// `completed_at` は `time.completed`。finish=stop だけで時刻が無いときは 0 のまま。
/// `tokens` は発話へ足す。`cost` は読まない。context は最後の `tokens` だけ。
fn opencode_note_message(trace: &mut OpenCodeTrace, message: &Value, at: u64) {
    if message.get("role").and_then(|x| x.as_str()) != Some("assistant") {
        return;
    }
    let Some(last) = trace.markers.len().checked_sub(1) else {
        return;
    };
    let usage = opencode_message_usage(message);
    if let Some(usage) = usage.as_ref() {
        trace.context_used = usage
            .input
            .saturating_add(usage.cached_input)
            .saturating_add(usage.cache_write);
    }
    let marker = &mut trace.markers[last];
    let clock = parse_time(message.pointer("/time/completed"));
    let finish = message.get("finish").and_then(|x| x.as_str()).unwrap_or("");
    let err = message.get("error").and_then(opencode_error_text).unwrap_or_default();
    if opencode_message_interrupted(finish, &err) {
        marker.end = OpenCodeEnd::Interrupted;
        marker.completed_at = clock.unwrap_or(at);
    } else if finish.eq_ignore_ascii_case("stop") || clock.is_some() {
        marker.end = OpenCodeEnd::Completed;
        marker.completed_at = clock.unwrap_or(0);
    } else {
        marker.end = OpenCodeEnd::Open;
        marker.completed_at = 0;
    }
    let Some(usage) = usage else {
        return;
    };
    match &mut marker.usage {
        Some(total) => {
            total.input = total.input.saturating_add(usage.input);
            total.cached_input = total.cached_input.saturating_add(usage.cached_input);
            total.cache_write = total.cache_write.saturating_add(usage.cache_write);
            total.output = total.output.saturating_add(usage.output);
            total.reasoning = total.reasoning.saturating_add(usage.reasoning);
        }
        None => marker.usage = Some(usage),
    }
}

/// assistant `message.data.tokens`。`cache.read` が cached_input、`cache.write` が cache_write。
fn opencode_message_usage(message: &Value) -> Option<TokenUsage> {
    let tokens = message.get("tokens").filter(|value| value.is_object())?;
    let cache = tokens.get("cache");
    Some(TokenUsage {
        input: json_num(tokens.get("input")),
        cached_input: json_num(cache.and_then(|value| value.get("read"))),
        cache_write: json_num(cache.and_then(|value| value.get("write"))),
        output: json_num(tokens.get("output")),
        reasoning: json_num(tokens.get("reasoning")),
    })
}

/// Read omitted usage from the OpenCode database for the session's location.
pub fn complete_opencode_usage(home: &Path, session: &mut crate::session::Session) -> Result<(), String> {
    use crate::agent::location::Location;
    let location = session.location.as_ref().unwrap_or(&Location::Native);
    let paths = crate::providers::provider_paths::ProviderPaths::resolve(home, location)
        .map_err(|error| error.to_string())?;
    let needs_usage = |session: &crate::session::Session| {
        session.turns.iter().filter(|turn| turn.usage.is_none()).count()
    };
    let missing = needs_usage(session);
    let mut error = None;
    for path in paths.opencode_databases().into_iter().filter(|path| path.is_file()) {
        match read_opencode_usage(&path, session) {
            Ok(()) if needs_usage(session) < missing => return Ok(()),
            Ok(()) => {}
            Err(err) => error = Some(err.to_string()),
        }
    }
    if let Some(error) = error {
        return Err(error);
    }
    Ok(())
}

/// OpenCode の記録にあるそのセッションの最後のメッセージの時刻（OpenCode 側の時計）。
/// ターンの前後を hisyocode の時計と比べないための区切りで、読めないときは `None`。
pub fn opencode_usage_baseline(
    home: &Path,
    location: &crate::agent::location::Location,
    native_id: &str,
) -> Option<u64> {
    opencode_turn_usage(home, location, native_id, None).ok()?.last_message_ms
}

/// ターンの終わりに OpenCode の記録から読んだ分。
pub struct OpenCodeTurnUsage {
    pub records: Vec<crate::session::ReportedUsage>,
    /// 読んだ時点の最後のメッセージの時刻。次のターンの区切りで、全部の記録を読めたときだけ入る。
    pub last_message_ms: Option<u64>,
}

/// OpenCode の記録から、`since_ms` より後の assistant メッセージごとの使用量を読む。
/// `since_ms` が `None` のときは使用量を読まず、最後のメッセージの時刻だけを返す。
/// 費用は OpenCode が計上した（0 より大きい）ものだけを渡し、それ以外は料金表で見積もる。
pub fn opencode_turn_usage(
    home: &Path,
    location: &crate::agent::location::Location,
    native_id: &str,
    since_ms: Option<u64>,
) -> Result<OpenCodeTurnUsage, String> {
    let paths = crate::providers::provider_paths::ProviderPaths::resolve(home, location)
        .map_err(|error| error.to_string())?;
    let mut records = Vec::new();
    let mut last = None;
    let mut error = None;
    for path in paths.opencode_databases().into_iter().filter(|path| path.is_file()) {
        let read = open_scan_db(&path).and_then(|db| {
            let newest: Option<i64> = db.conn.query_row(
                "SELECT MAX(time_created) FROM message WHERE session_id = ?1", [native_id], |row| row.get(0),
            )?;
            let found = match since_ms {
                Some(since) if records.is_empty() => opencode_message_records(&db.conn, native_id, since)?,
                _ => Vec::new(),
            };
            Ok((newest, found))
        });
        match read {
            Ok((newest, found)) => {
                last = last.max(newest.map(|at| at.max(0) as u64));
                if records.is_empty() {
                    records = found;
                }
            }
            Err(err) => error = Some(err.to_string()),
        }
    }
    match error {
        Some(error) if records.is_empty() => Err(error),
        Some(_) => Ok(OpenCodeTurnUsage { records, last_message_ms: None }),
        None => Ok(OpenCodeTurnUsage { records, last_message_ms: Some(last.unwrap_or(0)) }),
    }
}

pub(super) fn opencode_message_records(
    conn: &rusqlite::Connection,
    native_id: &str,
    since_ms: u64,
) -> rusqlite::Result<Vec<crate::session::ReportedUsage>> {
    let mut stmt = conn.prepare(
        "SELECT id, data FROM message WHERE session_id = ?1 AND time_created > ?2 ORDER BY time_created, id",
    )?;
    let mut rows = stmt.query(rusqlite::params![native_id, since_ms as i64])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let data: String = row.get(1)?;
        let Ok(message) = serde_json::from_str::<Value>(&data) else { continue };
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(usage) = opencode_message_usage(&message).filter(|usage| *usage != TokenUsage::default()) else {
            continue;
        };
        let Some(model) = message.get("modelID").and_then(Value::as_str).filter(|model| !model.is_empty()) else {
            continue;
        };
        let cost_usd = message.get("cost").and_then(Value::as_f64)
            .filter(|cost| cost.is_finite() && *cost > 0.)
            .and_then(serde_json::Number::from_f64);
        records.push(crate::session::ReportedUsage {
            request: Some((id, String::new())),
            model: model.to_owned(),
            usage,
            cost_usd,
            service_tier: None,
        });
    }
    Ok(records)
}

/// Fill usage omitted by ACP from messages for a single owned OpenCode session.
pub fn read_opencode_usage(path: &Path, session: &mut crate::session::Session) -> rusqlite::Result<()> {
    let db = open_scan_db(path)?;
    opencode_usage_from(&db.conn, session)
}

pub(super) fn opencode_usage_from(conn: &rusqlite::Connection, session: &mut crate::session::Session) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(
        "SELECT time_created, data FROM message WHERE session_id = ?1
         AND (?2 IS NULL OR time_created >= ?2)
         AND (?3 IS NULL OR time_created <= ?3)
         ORDER BY time_created",
    )?;
    let mut rows = stmt.query(rusqlite::params![
        session.id.0,
        session.started_at.map(|v| v as i64),
        session.updated_at.map(|v| v as i64),
    ])?;
    let mut timeline: Vec<(u64, Option<TokenUsage>)> = Vec::new();
    while let Some(row) = rows.next()? {
        let at: i64 = row.get(0)?;
        let at = at.max(0) as u64;
        let data: String = row.get(1)?;
        if let Ok(message) = serde_json::from_str::<Value>(&data) {
            let role = message.get("role").and_then(Value::as_str);
            if role == Some("assistant") {
                if let Some(usage) = opencode_message_usage(&message) {
                    timeline.push((at, Some(usage)));
                }
            } else if role == Some("user") {
                timeline.push((at, None));
            }
        }
    }
    let mut last_context = None;
    let mut messages = timeline.into_iter().peekable();
    let turn_count = session.turns.len();
    for idx in 0..turn_count {
        let Some(start) = session.turns[idx].started_at else {
            continue;
        };
        let next_start = session.turns[idx + 1..]
            .iter()
            .find_map(|next| next.started_at);
        let completed = session.turns[idx].completed_at;
        let mut usage: Option<TokenUsage> = None;
        while let Some(&(at, _)) = messages.peek() {
            if next_start.is_some_and(|next| at >= next) {
                break;
            }
            if completed.is_some_and(|end| at > end) {
                break;
            }
            if at < start {
                messages.next();
                continue;
            }
            let is_user = messages.peek().is_some_and(|(_, u)| u.is_none());
            if is_user && usage.is_some() {
                break;
            }
            if let Some((at, Some(next))) = messages.next() {
                last_context = Some((
                    at,
                    next.input
                        .saturating_add(next.cached_input)
                        .saturating_add(next.cache_write),
                ));
                usage.get_or_insert_with(TokenUsage::default).add(&next);
            }
        }
        if session.turns[idx].usage.is_none() {
            if let Some(usage) = &usage {
                session.usage.add(usage);
            }
            session.turns[idx].usage = usage;
        }
    }
    if let Some((at, used)) = last_context.filter(|_| session.context.is_none()) {
        session.context = Some(crate::session::ContextWindow { used, max: None, auto_compact_threshold: None });
        session.context_updated_at = Some(at);
    }
    Ok(())
}

fn opencode_message_interrupted(finish: &str, err: &str) -> bool {
    let finish = finish.trim().to_ascii_lowercase();
    if matches!(
        finish.as_str(),
        "abort" | "aborted" | "cancelled" | "canceled" | "interrupted"
    ) {
        return true;
    }
    let err = err.to_ascii_lowercase();
    err.contains("tool execution aborted") || err.contains("task cancelled")
}

/// assistant の `finish` が error/fail、または `error` が空でないときだけ発話を落とす。
/// `message.data` にセッション単位の別エラーキーは無い。
fn opencode_message_failure(message: &Value) -> Option<(ErrorClass, String)> {
    if message.get("role").and_then(|x| x.as_str()) != Some("assistant") {
        return None;
    }
    let finish = message.get("finish").and_then(|x| x.as_str()).unwrap_or("");
    let err = message.get("error").and_then(opencode_error_text).unwrap_or_default();
    if !opencode_finish_fails(finish) && err.is_empty() {
        return None;
    }
    let text = if err.is_empty() { finish.trim().to_string() } else { err };
    Some((classify_error(&text), text))
}

fn opencode_finish_fails(finish: &str) -> bool {
    let finish = finish.trim();
    finish.eq_ignore_ascii_case("error")
        || finish.eq_ignore_ascii_case("fail")
        || finish.eq_ignore_ascii_case("failed")
}

/// `status` が error のツール。中断は Error にしない。本文は `state.error`、無ければ output。
fn opencode_tool_error(part: &Value) -> Option<TurnItem> {
    let state = part.get("state")?;
    if !opencode_failed(state) && !opencode_failed(part) {
        return None;
    }
    if opencode_tool_interrupted(state) {
        return None;
    }
    let message = opencode_tool_error_message(state);
    Some(TurnItem::Error {
        class: classify_error(&message),
        message,
    })
}

fn opencode_tool_interrupted(state: &Value) -> bool {
    if state.pointer("/metadata/interrupted").and_then(|x| x.as_bool()) == Some(true) {
        return true;
    }
    let text = opencode_tool_error_message(state).to_ascii_lowercase();
    text.contains("tool execution aborted") || text.contains("task cancelled")
}

fn opencode_tool_error_message(state: &Value) -> String {
    if let Some(text) = state.get("error").and_then(opencode_error_text) {
        if !text.is_empty() {
            return text;
        }
    }
    state.get("output").and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
}

fn opencode_error_text(value: &Value) -> Option<String> {
    error_field_text(value).or_else(|| {
        value
            .pointer("/data/message")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    })
}

fn opencode_shell_command(part: &Value, at: u64) -> Option<TurnItem> {
    let tool = part.get("tool").and_then(|x| x.as_str()).unwrap_or("");
    let name = part.get("name").and_then(|x| x.as_str()).unwrap_or("");
    if !opencode_shell_id(tool) && !opencode_shell_id(name) {
        return None;
    }
    let command = part
        .pointer("/state/input/command")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();
    if command.is_empty() {
        return None;
    }
    let state = part.get("state");
    let exit_code = opencode_exit_code(part, state);
    let end = match state.and_then(|state| state.get("status")).and_then(Value::as_str) {
        Some("completed") => crate::session::CommandEnd::Succeeded,
        Some("failed" | "error") => crate::session::CommandEnd::Failed,
        _ => crate::session::CommandEnd::Unspecified,
    };
    Some(TurnItem::Command {
        command: command.to_string(),
        context: command_context(
            parse_time(part.pointer("/state/time/start")).unwrap_or(at),
            part.pointer("/state/input"),
        ),
        exit_code,
        output: state.and_then(opencode_output),
        end,
    })
}

fn opencode_shell_id(name: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case("bash") || name.eq_ignore_ascii_case("shell")
}

/// edit / write / patch。失敗はファイルを変えていない。行数は `line_count`。
fn opencode_file_change(part: &Value) -> Option<TurnItem> {
    let tool = part.get("tool").and_then(|x| x.as_str()).unwrap_or("");
    let name = part.get("name").and_then(|x| x.as_str()).unwrap_or("");
    if !opencode_file_tool(tool) && !opencode_file_tool(name) {
        return None;
    }
    if opencode_failed(part)
        || part.get("state").is_some_and(opencode_failed)
        || part.pointer("/state/metadata").is_some_and(opencode_failed)
    {
        return None;
    }
    let input = part.pointer("/state/input").unwrap_or(&Value::Null);
    let path = input
        .get("filePath")
        .or_else(|| input.get("path"))
        .or_else(|| input.get("file"))
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim();
    if path.is_empty() {
        return None;
    }
    let old = input
        .get("oldString")
        .or_else(|| input.get("oldText"))
        .and_then(|value| value.as_str());
    let new = input
        .get("newString")
        .or_else(|| input.get("content"))
        .or_else(|| input.get("newText"))
        .and_then(|value| value.as_str());
    let (additions, deletions) = if old.is_some() {
        (Some(line_count(new.unwrap_or(""))), Some(line_count(old.unwrap_or(""))))
    } else if new.is_some() {
        (Some(line_count(new.unwrap_or(""))), None)
    } else {
        (None, None)
    };
    Some(TurnItem::FileChange {
        path: PathBuf::from(path),
        additions,
        deletions,
    })
}

fn opencode_file_tool(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    // todowrite は "write" を含むがファイル変更ではない。
    if name.contains("todowrite") {
        return false;
    }
    name.contains("edit") || name.contains("write") || name.contains("patch")
}

/// `todowrite` の todos。空なら積まない。part ごとに別の Plan。
fn opencode_plan(part: &Value) -> Option<TurnItem> {
    let tool = part.get("tool").and_then(|x| x.as_str()).unwrap_or("");
    let name = part.get("name").and_then(|x| x.as_str()).unwrap_or("");
    if !opencode_todo_tool(tool) && !opencode_todo_tool(name) {
        return None;
    }
    let source = part
        .pointer("/state/input")
        .filter(|value| value.get("todos").is_some())
        .or_else(|| part.pointer("/state/metadata").filter(|value| value.get("todos").is_some()))?;
    let mut args = source.clone();
    if let Some(Value::Array(steps)) = args.get_mut("todos") {
        steps.retain(|step| {
            let status = step.get("status").and_then(|value| value.as_str()).unwrap_or("");
            !status.eq_ignore_ascii_case("cancelled")
        });
    }
    let steps = plan_steps(&args);
    if steps.is_empty() {
        None
    } else {
        Some(TurnItem::Plan { steps })
    }
}

fn opencode_todo_tool(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("todowrite")
}

fn opencode_output(state: &Value) -> Option<String> {
    let text = state
        .get("output")
        .and_then(|x| x.as_str())
        .or_else(|| state.pointer("/metadata/output").and_then(|x| x.as_str()))?;
    if text.is_empty() {
        None
    } else {
        Some(trunc_output(text))
    }
}

fn opencode_exit_code(part: &Value, state: Option<&Value>) -> Option<i32> {
    let state = state.unwrap_or(&Value::Null);
    let meta = state.get("metadata").unwrap_or(&Value::Null);
    if let Some(code) = opencode_numeric_exit(meta).or_else(|| opencode_numeric_exit(state)) {
        return Some(code);
    }
    if opencode_failed(part) || opencode_failed(state) || opencode_failed(meta) {
        Some(1)
    } else {
        None
    }
}

fn opencode_numeric_exit(v: &Value) -> Option<i32> {
    v.get("exit").and_then(i32_value).or_else(|| exit_code_of(v))
}

fn opencode_failed(v: &Value) -> bool {
    if v.get("is_error").and_then(|x| x.as_bool()) == Some(true) {
        return true;
    }
    let status = v.get("status").and_then(|x| x.as_str()).unwrap_or("");
    status.eq_ignore_ascii_case("failed") || status.eq_ignore_ascii_case("error")
}
