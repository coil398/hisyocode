use super::*;

pub(crate) fn is_cursor_desktop(agent: &Agent) -> bool {
    agent.runtime == "cursor" && Path::new(&agent.path).ends_with("state.vscdb")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CursorComposer {
    pub(super) name: Option<String>,
    pub(super) created_at: Option<u64>,
    pub(super) last_updated_at: Option<u64>,
    pub(super) model_config: Option<Value>,
    pub(super) workspace_identifier: Option<Value>,
    #[serde(default)]
    pub(super) full_conversation_headers_only: Vec<CursorBubbleHeader>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CursorBubbleHeader {
    pub(super) bubble_id: String,
    #[serde(rename = "type")]
    pub(super) role: Option<u64>,
    pub(super) created_at: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CursorBubble {
    #[serde(rename = "type")]
    pub(super) role: u64,
    pub(super) text: Option<String>,
    pub(super) created_at: Option<Value>,
}

pub(super) fn scan_cursor_desktop(path: &Path, now: u128) -> rusqlite::Result<Vec<Agent>> {
    let started = Instant::now();
    let conn = open_scan_db(path)?;
    let mut stmt = conn.prepare(
        "SELECT key, CAST(value AS BLOB) FROM cursorDiskKV WHERE key GLOB 'composerData:*'",
    )?;
    let mut rows = stmt.query([])?;
    let path = path.to_string_lossy();
    let db_id = hash(&path);
    let mut agents = Vec::new();
    let mut skipped = 0;
    let mut without_prompt = 0;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let session_id = key.strip_prefix("composerData:").unwrap_or_default();
        let raw = row.get_ref(1)?.as_blob_or_null()?;
        let Some(composer) = raw.and_then(|raw| serde_json::from_slice::<CursorComposer>(raw).ok()) else {
            skipped += 1;
            continue;
        };
        let headers = &composer.full_conversation_headers_only;
        if session_id.is_empty() {
            skipped += 1;
            continue;
        }
        // 発言前の状態やツールだけの記録は一覧に出さない。
        if !headers.iter().any(|header| header.role == Some(1)) {
            without_prompt += 1;
            continue;
        }
        let created = composer.created_at.unwrap_or_default();
        let last_beat_at = headers.iter().filter_map(|header| parse_time(header.created_at.as_ref())).max()
            .max(composer.last_updated_at).unwrap_or_default().max(created);
        let cwd = composer.workspace_identifier.as_ref().and_then(|workspace| workspace.get("uri"))
            .filter(|uri| uri["scheme"].as_str() == Some("file"))
            .and_then(|uri| uri["fsPath"].as_str().or_else(|| uri["path"].as_str()))
            .unwrap_or_default();
        let model = composer.model_config.as_ref().and_then(|config| config["modelName"].as_str())
            .unwrap_or_default();
        agents.push(Agent {
            id: format!("cursor:{db_id}:{session_id}"),
            name: composer.name.filter(|name| !name.trim().is_empty()).unwrap_or_else(|| session_id.into()),
            slug: basename(cwd).unwrap_or_default(),
            status: "idle".into(),
            runtime: "cursor".into(),
            model: model.into(),
            started_at: created,
            last_beat_at,
            heartbeat: heartbeat_from(&[created, last_beat_at], now),
            session_id: session_id.into(),
            cwd: cwd.into(),
            path: path.to_string(),
            ..Agent::default()
        });
    }
    crate::dlog::kv("scan.cursor.list", &[
        ("path", &path), ("n", &agents.len().to_string()),
        ("invalid", &skipped.to_string()), ("without_prompt", &without_prompt.to_string()),
        ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    Ok(agents)
}

pub(super) fn cursor_desktop_detail(agent: &mut Agent) -> rusqlite::Result<()> {
    use rusqlite::types::Type;
    use rusqlite::OptionalExtension;

    let started = Instant::now();
    let conn = open_scan_db(Path::new(&agent.path))?;
    // WAL の同じ時点からヘッダーと発言を読む。
    let tx = conn.unchecked_transaction()?;
    let mut stmt = tx.prepare("SELECT CAST(value AS BLOB) FROM cursorDiskKV WHERE key = ?1")?;
    let key = format!("composerData:{}", agent.session_id);
    let composer: CursorComposer = stmt.query_row([key], |row| {
        serde_json::from_slice(row.get_ref(0)?.as_blob()?)
            .map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, Type::Blob, Box::new(error)))
    })?;
    let headers = composer.full_conversation_headers_only.len();
    let mut turns = Vec::new();
    let mut unavailable = 0;
    for header in composer.full_conversation_headers_only {
        let key = format!("bubbleId:{}:{}", agent.session_id, header.bubble_id);
        let bubble = stmt.query_row([key], |row| {
            let raw = row.get_ref(0)?.as_blob_or_null()?;
            Ok(raw.and_then(|raw| serde_json::from_slice::<CursorBubble>(raw).ok()))
        }).optional()?.flatten();
        let Some(bubble) = bubble else {
            unavailable += 1;
            continue;
        };
        let role = match bubble.role {
            1 => "user",
            2 => "assistant",
            _ => continue,
        };
        let Some(text) = bubble.text.filter(|text| !text.trim().is_empty()) else {
            continue;
        };
        turns.push(Turn {
            id: header.bubble_id,
            at: parse_time(header.created_at.as_ref()).or_else(|| parse_time(bubble.created_at.as_ref()))
                .unwrap_or_default(),
            role: role.into(),
            text,
            reasoning: String::new(),
            images: vec![],
        });
    }
    crate::dlog::kv("scan.cursor.detail", &[
        ("path", &agent.path), ("id", &agent.session_id), ("headers", &headers.to_string()),
        ("messages", &turns.len().to_string()), ("unavailable", &unavailable.to_string()),
        ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    agent.turns = turns;
    Ok(())
}

pub(super) fn scan_cursor_store(path: &Path, runtime: &str, modified: u128, now: u128) -> Option<Agent> {
    let conn = open_scan_db(path).ok()?;
    let mut title = String::new();
    let mut model = String::new();
    let mut created = modified as u64;
    if let Ok(mut stmt) = conn.prepare("SELECT * FROM meta LIMIT 32") {
        let cols: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                if let Some(k) = sql_str(row, &cols, &["key"]) {
                    let val = sql_str(row, &cols, &["value"]).unwrap_or_default();
                    match k.as_str() {
                        "name" => title = val,
                        "lastUsedModel" | "model" => model = val,
                        "createdAt" => {
                            if let Ok(n) = val.parse::<u64>() {
                                created = if n < 1_000_000_000_000 { n * 1000 } else { n };
                            }
                        }
                        _ => {}
                    }
                } else {
                    if let Some(n) = sql_str(row, &cols, &["name", "title"]) {
                        title = n;
                    }
                    if let Some(m) = sql_str(row, &cols, &["lastUsedModel", "model"]) {
                        model = m;
                    }
                    if let Some(t) = sql_time(row, &cols, &["createdAt", "created_at"]) {
                        created = t;
                    }
                }
            }
        }
    }
    let title_from_provider = crate::providers::provider_titles::usable(&title).is_some();
    if !title_from_provider {
        title = path
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into())
            .unwrap_or_else(|| "cursor".into());
    }
    let composer = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into())
        .unwrap_or_else(|| title.clone());
    let project = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into())
        .unwrap_or_else(|| composer.clone());
    let name = if title == project || title.is_empty() {
        composer.clone()
    } else {
        title
    };
    Some(Agent {
        id: format!("{runtime}:{}", hash(&path.to_string_lossy())),
        name,
        title_from_provider,
        slug: project,
        status: "idle".into(),
        runtime: runtime.into(),
        model,
        provider: String::new(),
        task: "—".into(),
        last_event: "—".into(),
        started_at: created,
        last_beat_at: created.max(modified as u64),
        tokens_in: 0,
        tokens_out: 0,
        token_stats: TokenUse::default(),
        files: vec![],
        logs: vec![],
        heartbeat: heartbeat_from(&[created, modified as u64], now),
        waiting_notified: false,
        session_id: composer,
        cwd: String::new(),
        path: path.to_string_lossy().into(),
        turns: vec![],
        goal: String::new(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: String::new(),
        agent_kind: String::new(),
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
