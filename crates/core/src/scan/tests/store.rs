use super::*;

#[test]
fn owned_opencode_usage_reads_only_the_recorded_session_and_turn() {
    use crate::agent::{AgentEvent, ThreadEvent, ThreadId, TurnOutcome};
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE message (session_id TEXT, time_created INT, data TEXT);",
    ).unwrap();
    for (id, at, input) in [
        ("ses_owned", 15u64, 7), ("ses_owned", 25, 100), ("ses_other", 15, 1000),
    ] {
        conn.execute("INSERT INTO message VALUES (?1, ?2, ?3)", rusqlite::params![
            id, at, serde_json::json!({"role":"assistant","tokens":{"input":input,"output":3}}).to_string(),
        ]).unwrap();
    }
    let event = |at, event| ThreadEvent {
        thread_id: ThreadId("h-opencode".into()), seq: at, at_ms: at, event,
    };
    let mut session = crate::event_replay::session_from_events("h-opencode", None, &[
        event(1, AgentEvent::Started { native_session_id: "ses_owned".into(), model: "m".into() }),
        event(10, AgentEvent::TurnStarted { turn_id: "t1".into() }),
        event(20, AgentEvent::TurnCompleted { turn_id: "t1".into(), outcome: TurnOutcome::Completed }),
        event(30, AgentEvent::Exited { code: Some(0) }),
    ]);
    opencode_usage_from(&conn, &mut session).unwrap();
    assert_eq!(session.usage.input, 7);
    assert_eq!(session.usage.output, 3);
    assert_eq!(session.turns[0].usage.as_ref(), Some(&session.usage));
    assert_eq!(session.context.unwrap().used, 7);
}

#[test]
fn opencode_db_scans_and_details() {
    let dir = std::env::temp_dir().join(format!("hisyocode-ocdb-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE session (
              id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT,
              directory TEXT, title TEXT, version TEXT,
              time_created INTEGER, time_updated INTEGER, time_archived INTEGER,
              model TEXT, tokens_input INTEGER, tokens_output INTEGER,
              tokens_reasoning INTEGER, tokens_cache_read INTEGER, tokens_cache_write INTEGER);
             CREATE TABLE message (
              id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
              time_updated INTEGER, data TEXT);
             CREATE TABLE part (
              id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
              time_created INTEGER, time_updated INTEGER, data TEXT);",
    )
    .unwrap();
    let now = now_ms() as i64;
    conn.execute(
        "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model,tokens_input,tokens_output,tokens_cache_read) \
             VALUES ('ses_main','p','neon-island','/proj/x','SEO改善点のIssue一括作成','1',?1,?1,'kimi',1000,200,300)",
        [now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session (id,project_id,parent_id,slug,directory,title,version,time_created,time_updated,model,tokens_input,tokens_output,tokens_cache_read) \
             VALUES ('ses_sub','p','ses_main','quiet-otter','/proj/x','調査 (@general subagent)','1',?1,?1,'kimi',10,5,0)",
        [now],
    )
    .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO message VALUES ('m1','ses_main',{now},{now},'{{\"role\":\"user\"}}');
             INSERT INTO message VALUES ('m2','ses_main',{},{},'{{\"role\":\"assistant\"}}');
             INSERT INTO part VALUES
              ('p1','m1','ses_main',{},{},'{{\"type\":\"text\",\"text\":\"調べて\"}}'),
              ('p2','m2','ses_main',{},{},'{{\"type\":\"reasoning\",\"text\":\"まず考える\"}}'),
              ('p3','m2','ses_main',{},{},'{{\"type\":\"tool\",\"tool\":\"bash\",\"state\":{{\"input\":{{\"command\":\"ls -la\"}}}}}}'),
              ('p4','m2','ses_main',{},{},'{{\"type\":\"text\",\"text\":\"結果です\"}}');",
        now + 1, now + 1, now + 1, now + 1, now + 2, now + 2, now + 3, now + 3, now + 4, now + 4
    ))
    .unwrap();
    drop(conn);
    let agents = scan_opencode_db(&db, now_ms(), false).unwrap();
    assert_eq!(agents.len(), 2);
    let main = agents.iter().find(|a| a.session_id == "ses_main").unwrap();
    assert_eq!(main.name, "SEO改善点のIssue一括作成");
    assert_eq!(main.cwd, "/proj/x");
    assert_eq!(main.tokens_in, 1000);
    assert_eq!(main.tokens_out, 200);
    let sub = agents.iter().find(|a| a.session_id == "ses_sub").unwrap();
    assert_eq!(sub.parent_id, "ses_main");
    assert_eq!(sub.agent_kind, "サブ");
    let mut det = main.clone();
    let sessions: Vec<_> = link_parents(agents.clone()).iter().map(crate::session::from_agent).collect();
    let roots: Vec<_> = sessions.iter().filter(|session| {
        crate::subagents::parent(&sessions, session).is_none()
    }).collect();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].id.0, "ses_main");
    let children = crate::subagents::children(&sessions, roots[0]);
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].id.0, "ses_sub");
    opencode_detail(&mut det);
    assert_eq!(det.turns.len(), 2);
    assert_eq!(det.turns[0].role, "user");
    assert_eq!(det.turns[1].text, "結果です");
    assert_eq!(det.turns[1].reasoning, "まず考える");
    assert!(det.logs.iter().any(|l| l.text.contains("bash ls -la")));
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn opencode_status_uses_recent_unfinished_message_activity() {
    let dir = std::env::temp_dir().join(format!("hisyocode-opencode-status-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE session (id TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER,
                 time_updated INTEGER, data TEXT);
             CREATE TABLE part (message_id TEXT, session_id TEXT, time_created INTEGER,
                 time_updated INTEGER, data TEXT);",
    ).unwrap();
    let now = 1_795_795_256_250_u64;
    let old = now - RUNNING_MS as u64;
    for (id, message_at, part_at, data, expected) in [
        ("stale", old, old, r#"{"role":"assistant","time":{"created":1795795206250}}"#, "idle"),
        ("fresh", old, now - 1, r#"{"role":"assistant","time":{"created":1795795206250}}"#, "running"),
        ("finished", old, now - 1, r#"{"role":"assistant","time":{"completed":1795795256249},"finish":"stop"}"#, "idle"),
    ] {
        // time_updated のメタデータ更新は、古いメッセージを再開しない。
        conn.execute("INSERT INTO session VALUES (?1,?2,?3)", (id, old, now)).unwrap();
        conn.execute("INSERT INTO message VALUES (?1,?1,?2,?2,?3)", (id, message_at, data)).unwrap();
        conn.execute(
            r#"INSERT INTO part VALUES (?1,?1,?2,?3,'{"type":"reasoning"}')"#,
            (id, message_at, part_at),
        ).unwrap();
        let mut agent = scan_opencode_db(&db, now.into(), false).unwrap()
            .into_iter().find(|agent| agent.session_id == id).unwrap();
        assert_eq!(agent.status, expected, "{id}");
        touch_status(&mut agent, now.into());
        assert_eq!(agent.status, expected, "{id} cache hit");
        touch_status(&mut agent, u128::from(part_at) + RUNNING_MS);
        assert_eq!(agent.status, "idle", "{id} expiry");
    }
    drop(conn);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn claude_injected_turns_remain_in_history_and_decode_for_display() {
    let notification = "<task-notification><status>completed</status><summary>ls &amp;&amp; echo &gt; &#x41;</summary></task-notification>";
    assert_eq!(injected_user_turn(notification), Some("バックグラウンドの作業が完了"));
    assert!(decode_message_entities(notification).contains("ls && echo > A"));
    assert_eq!(decode_message_entities("&amp;lt; &#39; &unknown;"), "&lt; ' &unknown;");
    assert_eq!(injected_user_turn("<system-reminder>note</system-reminder>"), Some("システムからの通知"));
    assert_eq!(injected_user_turn("<local-command-caveat>note</local-command-caveat>"), Some("ローカルコマンド"));
    assert_eq!(injected_user_turn("<command-name>/context</command-name>"), Some("ローカルコマンド"));
    assert_eq!(injected_user_turn("<system-reminder>note</system-reminder>実際の質問"), None);
    assert_eq!(injected_user_turn("タグ <task-notification> を説明して"), None);
    let dir = std::env::temp_dir().join(format!("hisyocode-claude-notes-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let messages = [notification, "<system-reminder>note</system-reminder>", "実際に送った質問"]
        .into_iter().map(|text| serde_json::json!({
            "type": "user", "sessionId": "claude-notes", "entrypoint": "sdk-cli",
            "timestamp": "2026-11-27T15:44:20Z",
            "message": { "role": "user", "content": [{ "type": "text", "text": text }] }
        }).to_string()).collect::<Vec<_>>().join("\n");
    let path = write_jsonl(&dir, "claude-notes.jsonl", &messages);
    let agent = parse_jsonl(&path, "claude", 1795794260000, 1795794260000, true).unwrap();
    assert!(agent.claude.non_interactive);
    assert_eq!(agent.first_text, "実際に送った質問");
    assert!(agent.turns.iter().any(|turn| turn.text == notification));
    assert!(agent.turns.iter().any(|turn| turn.text == "<system-reminder>note</system-reminder>"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn claude_successful_open_command_adds_only_image_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let command = format!(
        "D={} && cd $D && python3 -c 'subprocess.run(...)' && open gen-C-3.png motion-C-3.gif && ls -l gen-C-3.png motion-C-3.gif",
        dir.path().display(),
    );
    let lines = [
        serde_json::json!({
            "type": "user", "sessionId": "open-images", "timestamp": "2026-12-11T08:24:00Z",
            "cwd": dir.path(), "message": {"role": "user", "content": "画像を作って開く"}
        }),
        serde_json::json!({
            "type": "assistant", "sessionId": "open-images", "timestamp": "2026-12-11T08:24:01Z",
            "cwd": dir.path(), "message": {"role": "assistant", "content": [{
                "type": "tool_use", "id": "open-ok", "name": "Bash", "input": {"command": command}
            }]}
        }),
        serde_json::json!({
            "type": "user", "sessionId": "open-images", "timestamp": "2026-12-11T08:24:02Z",
            "message": {"role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "open-ok",
                "content": ".rw-r--r-- 1 user staff 1100000 gen-C-3.png\n.rw-r--r-- 1 user staff 826000 motion-C-3.gif",
                "is_error": false
            }]}
        }),
        serde_json::json!({
            "type": "assistant", "sessionId": "open-images", "timestamp": "2026-12-11T08:24:03Z",
            "cwd": dir.path(), "message": {"role": "assistant", "content": [{
                "type": "tool_use", "id": "open-failed", "name": "Bash", "input": {"command": command}
            }]}
        }),
        serde_json::json!({
            "type": "user", "sessionId": "open-images", "timestamp": "2026-12-11T08:24:04Z",
            "message": {"role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "open-failed", "content": "failed", "is_error": true
            }]}
        }),
    ]
    .into_iter()
    .map(|line| line.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    let path = write_jsonl(dir.path(), "claude-open.jsonl", &lines);
    let agent = parse_jsonl(&path, "claude", 1, 1, true).unwrap();
    let outputs: Vec<_> = agent
        .claude
        .markers
        .iter()
        .flat_map(|marker| marker.items.iter())
        .filter_map(|(_, item)| match item {
            TurnItem::OutputImages { images, tool: true } => Some(images),
            _ => None,
        })
        .flatten()
        .map(|image| image.filename())
        .collect();
    assert_eq!(outputs, ["gen-C-3.png", "motion-C-3.gif"]);
}

#[test]
fn cursor_desktop_discovers_wal_history_and_opens_the_selected_conversation() {
    let home = tempfile::tempdir().unwrap();
    let db = crate::sys::cursor_config_dirs(home.path())[0].join(crate::settings::plugins::CURSOR_DESKTOP_DB);
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let mut writer = rusqlite::Connection::open(&db).unwrap();
    writer.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
    ).unwrap();
    let created = now_ms() as u64;
    let composer = serde_json::json!({
        "name": "DB conversation",
        "createdAt": created - 2,
        "modelConfig": { "modelName": "test-model" },
        "fullConversationHeadersOnly": [
            { "bubbleId": "z-prompt", "type": 1, "createdAt": created },
            { "bubbleId": "missing", "type": 2 },
            { "bubbleId": "a-answer", "type": 2, "createdAt": created - 1 }
        ]
    }).to_string();
    let insert = "INSERT INTO cursorDiskKV VALUES (?1, ?2)";
    for id in ["desktop-only", "duplicate"] {
        writer.execute(insert, (format!("composerData:{id}"), &composer)).unwrap();
    }
    for (key, value) in [
        ("composerData:draft", r#"{"fullConversationHeadersOnly":[]}"#),
        ("composerData:invalid", "{"),
        ("composerData:tool-only", r#"{"fullConversationHeadersOnly":[{"bubbleId":"tool","type":2}]}"#),
        ("bubbleId:tool-only:tool", r#"{"type":2,"text":"","toolFormerData":{}}"#),
        ("bubbleId:desktop-only:a-answer", r#"{"type":2,"text":"answer from DB"}"#),
        ("bubbleId:desktop-only:z-prompt", r#"{"type":1,"text":"prompt from DB"}"#),
        ("bubbleId:duplicate:missing", r#"{"type":2,"text":"another conversation"}"#),
    ] {
        writer.execute(insert, (key, value.as_bytes())).unwrap();
    }
    assert!(wal_path(&db).is_file());
    let pending = writer.transaction().unwrap();
    pending.execute(insert, ("bubbleId:desktop-only:a-answer", r#"{"type":2,"text":"uncommitted answer"}"#)).unwrap();
    let projects = home.path().join(".cursor").join("projects");
    fs::create_dir_all(&projects).unwrap();
    let jsonl = projects.join("duplicate.jsonl");
    fs::write(&jsonl, r#"{"sessionId":"duplicate","type":"user","message":{"role":"user","content":"existing JSONL conversation"}}"#).unwrap();

    let roots: Vec<_> = roots(home.path()).into_iter().filter(|root| root.runtime == "cursor").collect();
    assert!(roots.iter().any(|root| root.kind == "cursor-db" && root.path == db));
    let changed = roots.iter().map(|root| root.path.clone()).collect();
    let _scan = SCANNING.lock().unwrap_or_else(|error| error.into_inner());
    let agents = ScanSnapshot::default().collect_locked(
        &roots, &changed, 8, &ClaudeStatuses::new(Instant::now()), false,
    );
    assert_eq!(agents.len(), 2);
    assert_eq!(agents.iter().find(|agent| agent.session_id == "duplicate").unwrap().path, jsonl.to_string_lossy());
    let listed = agents.iter().find(|agent| agent.session_id == "desktop-only").unwrap();
    assert_eq!(listed.name, "DB conversation");
    assert_eq!(listed.model, "test-model");
    assert_eq!(listed.last_beat_at, created);
    assert!(listed.turns.is_empty());

    let opened = detail(&listed.id).unwrap();
    let messages: Vec<_> = opened.turns.iter().map(|turn| (turn.role.as_str(), turn.text.as_str())).collect();
    assert_eq!(messages, [("user", "prompt from DB"), ("assistant", "answer from DB")]);
    let session = crate::session::from_agent(&opened);
    assert!(matches!(session.turns[0].items.as_slice(), [TurnItem::UserMessage { .. }, TurnItem::AssistantMessage { .. }]));
    pending.rollback().unwrap();
    let error = open_scan_db(&db).unwrap().execute(insert, ("unexpected", "mutation")).unwrap_err();
    assert_eq!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::ReadOnly));

    writer.execute("DELETE FROM cursorDiskKV WHERE key = 'composerData:desktop-only'", []).unwrap();
    assert!(detail(&listed.id).is_none());
}

#[test]
fn scanner_copies_only_unc_stores_and_keeps_the_wal_name() {
    let unc = Path::new(r"\\wsl.localhost\Ubuntu\home\a b\db#1.sqlite");
    assert!(is_unc_scan_db(unc));
    assert!(is_unc_scan_db(Path::new(r"\\?\UNC\wsl$\Ubuntu\home\test.db")));
    assert_eq!(wal_path(unc), Path::new(r"\\wsl.localhost\Ubuntu\home\a b\db#1.sqlite-wal"));
    assert!(!is_unc_scan_db(Path::new(r"C:\Users\me\agent.db")));
    assert!(!is_unc_scan_db(Path::new("/home/me/agent.db")));
}

#[test]
fn sqlite_snapshot_reads_uncheckpointed_wal_and_cleans_up() {
    let dir = std::env::temp_dir().join(format!("hisyocode-wal-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("with spaces #.db");
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE messages (text); INSERT INTO messages VALUES ('latest');").unwrap();
    assert!(wal_path(&path).is_file());
    let (_, snapshot) = copy_scan_db(&path, ScanDbStamp::read(&path).unwrap()).unwrap();
    let copied_dir = snapshot.0.clone();
    let reader = rusqlite::Connection::open_with_flags(
        copied_dir.join("scan.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ).unwrap();
    let text: String = reader.query_row("SELECT text FROM messages", [], |row| row.get(0)).unwrap();
    assert_eq!(text, "latest");
    drop(reader);
    drop(snapshot);
    assert!(!copied_dir.exists());
    drop(writer);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sqlite_snapshot_cache_reuses_current_copy_and_replaces_changed_or_removed_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.db");
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE items (id INTEGER); INSERT INTO items VALUES (1);",
    ).unwrap();

    let mut cache = ScanDbCache::default();
    let first = cache.snapshot(&path).unwrap();
    assert!(Arc::ptr_eq(&first, &cache.snapshot(&path).unwrap()));
    let query = |snapshot: &ScanDbSnapshot| {
        let reader = rusqlite::Connection::open_with_flags(
            snapshot.0.join("scan.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ).unwrap();
        reader.query_row("SELECT MAX(id) FROM items", [], |row| row.get::<_, i64>(0)).unwrap()
    };
    assert_eq!(query(&first), 1);

    writer.execute("INSERT INTO items VALUES (2)", []).unwrap();
    let second = cache.snapshot(&path).unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(query(&first), 1);
    assert_eq!(query(&second), 2);
    let first_dir = first.0.clone();
    drop(first);
    assert!(!first_dir.exists());

    drop(writer);
    assert!(!wal_path(&path).exists());
    let third = cache.snapshot(&path).unwrap();
    assert!(!Arc::ptr_eq(&second, &third));
    assert!(!wal_path(&third.0.join("scan.db")).exists());
    assert_eq!(query(&third), 2);
    let third_dir = third.0.clone();
    drop(third);
    drop(cache);
    assert!(!third_dir.exists());
}

#[test]
fn codex_exec_rollout_status_expires_and_respects_completion() {
    let dir = std::env::temp_dir().join(format!("hisyocode-codex-status-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let open = r#"{"timestamp":"2026-11-27T15:44:20.253Z","type":"session_meta","payload":{"id":"exec","cwd":"/repo/work","source":"exec","originator":"codex_exec"}}
{"timestamp":"2026-11-27T15:44:21.358Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}
{"timestamp":"2026-11-27T16:00:56.250Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"確認しています"}]}}
"#;
    let path = write_jsonl(&dir, "rollout-exec.jsonl", open);
    let beat = 1_795_795_256_250_u128;
    let mut agent = parse_jsonl(&path, "codex", beat, beat + 1, false).unwrap();
    assert!(agent.codex.non_interactive);
    assert_eq!(agent.status, "running");
    touch_status(&mut agent, beat + RUNNING_MS);
    assert_eq!(agent.status, "idle");
    assert_eq!(parse_jsonl(&path, "codex", beat, beat + RUNNING_MS, false).unwrap().status, "idle");

    // 48 行の一覧先頭の直後に短い完了イベントが来る。
    let padding = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\"}}\n".repeat(45);
    let closed = format!("{open}{padding}{}\n",
        r#"{"timestamp":"2026-11-27T16:00:56.251Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1"}}"#);
    fs::write(&path, closed).unwrap();
    let mut agent = parse_jsonl(&path, "codex", beat + 1, beat + 1, false).unwrap();
    touch_status(&mut agent, beat + 2);
    assert_eq!(agent.status, "idle");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn opencode_detail_reads_fixture_db() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE part (
               id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT
             );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message VALUES ('message-1','fixture-session',?1,'{\"role\":\"user\"}')",
        [now_ms() as i64],
    ).unwrap();
    conn.execute(
        "INSERT INTO part VALUES (
               'part-1','message-1','fixture-session',?1,
               '{\"type\":\"text\",\"text\":\"fixture transcript\"}'
             )",
        [now_ms() as i64],
    ).unwrap();
    drop(conn);

    let mut agent = stub(
        "opencode:fixture",
        "fixture-session",
        "/proj",
        1000,
        "opencode",
        "",
    );
    agent.path = db.to_string_lossy().into_owned();
    opencode_detail(&mut agent);
    assert!(!agent.turns.is_empty());
    assert!(agent
        .turns
        .iter()
        .all(|turn| !turn.text.is_empty() || !turn.reasoning.trim().is_empty()));
    assert!(!agent.logs.is_empty());
}

#[test]
fn devin_detail_reads_fixture_db() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sessions.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE message_nodes (row_id INTEGER PRIMARY KEY, session_id TEXT, chat_message TEXT);
             INSERT INTO message_nodes VALUES
               (1,'fixture-session','{\"role\":\"user\",\"content\":\"fixture question\"}'),
               (2,'fixture-session','{\"role\":\"assistant\",\"content\":\"fixture answer\",\"metadata\":{\"created_at\":\"2026-11-29T10:00:00Z\"}}');",
    )
    .unwrap();
    drop(conn);

    let mut agent = stub(
        "devin:fixture",
        "fixture-session",
        "/proj",
        1000,
        "devin",
        "",
    );
    agent.path = db.to_string_lossy().into_owned();
    devin_detail(&mut agent);
    assert!(!agent.turns.is_empty());
    assert!(agent.turns.iter().any(|turn| turn.role == "assistant"));
    assert!(agent
        .turns
        .iter()
        .all(|turn| !turn.id.is_empty() && !turn.text.is_empty()));
    assert!(agent.turns.iter().any(|turn| turn.at > 0));
}

#[test]
fn devin_db_scans_sessions() {
    let dir = std::env::temp_dir().join(format!("hisyocode-devin-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("sessions.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE sessions (
              id TEXT PRIMARY KEY, working_directory TEXT NOT NULL, backend_type TEXT NOT NULL,
              model TEXT NOT NULL, agent_mode TEXT NOT NULL, created_at INTEGER NOT NULL,
              last_activity_at INTEGER NOT NULL, title TEXT, hidden INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE message_nodes (
              row_id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
              node_id INTEGER NOT NULL, parent_node_id INTEGER, chat_message TEXT NOT NULL,
              created_at INTEGER NOT NULL);",
    )
    .unwrap();
    let now = now_ms() as i64 / 1000;
    conn.execute(
        "INSERT INTO sessions VALUES ('s-main','/proj/hisyocode','windsurf','swe-2-high','bypass',?1,?2,'エージェントを増やす',0)",
        rusqlite::params![now - 60, now - 5],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions VALUES ('s-sub','/tmp/sub-x','windsurf','swe-2-high','normal',?1,?2,'<role-instructions> Deterministic worker </role-inst',0)",
        rusqlite::params![now - 30, now - 5],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sessions VALUES ('s-hid','/proj/x','windsurf','','bypass',?1,?2,'隠し',1)",
        rusqlite::params![now - 30, now - 5],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_nodes (session_id,node_id,chat_message,created_at) VALUES \
             ('s-main',1,'{\"role\":\"user\",\"content\":\"エージェントを増やして\"}',?1),\
             ('s-main',2,'{\"role\":\"assistant\",\"content\":\"\",\"metadata\":{\"metrics\":{\"input_tokens\":100,\"output_tokens\":20,\"cache_read_tokens\":50},\"extensions\":{\"chisel/tool_call_content\":{\"a\":{\"title\":\"Ran cargo test\"}}}}}',?1)",
        [now],
    )
    .unwrap();
    drop(conn);
    let agents = scan_devin_db(&db, now_ms()).unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(agents.len(), 2);
    let main = agents.iter().find(|s| s.id == "devin:s-main").unwrap();
    assert_eq!(main.runtime, "devin");
    assert_eq!(main.name, "エージェントを増やす");
    assert_eq!(main.slug, "hisyocode");
    assert_eq!(main.status, "running");
    assert_eq!(main.tokens_in, 100);
    assert_eq!(main.tokens_out, 20);
    assert_eq!(main.token_stats.cached, 50);
    assert_eq!(main.last_event, "Ran cargo test");
    let sub = agents.iter().find(|s| s.id == "devin:s-sub").unwrap();
    assert_eq!(sub.agent_kind, "サブ");
    assert_eq!(sub.name, "worker");
}

#[test]
fn sai_run_json_scans_agent() {
    let dir = std::env::temp_dir().join(format!("hisyocode-sai-{}", std::process::id()));
    let run_dir = dir.join("repo/.sai/runs/20260917-abc123");
    fs::create_dir_all(&run_dir).unwrap();
    // .sai/runs 直下でない run.json は拾わない
    fs::create_dir_all(dir.join("other")).unwrap();
    fs::write(dir.join("other/run.json"), "{}").unwrap();
    let now = now_ms();
    fs::write(
        run_dir.join("run.json"),
        r#"{"id":"20260917-abc123","status":"completed","task":"認証まわりを直して","cwd":"/work/repo","pid":1,"model":"gpt-5","createdAt":"2026-09-17T10:00:00Z","updatedAt":"2026-09-17T10:05:00Z","result":"直しました"}"#,
    )
    .unwrap();
    let cands = walk_files(&dir, FileKind::SaiRun, now, false);
    assert_eq!(cands.len(), 1);
    let agent = parse_sai_run(&cands[0].path, cands[0].mtime, now).unwrap();
    assert_eq!(agent.id, "sai:20260917-abc123");
    assert_eq!(agent.runtime, "sai");
    assert_eq!(agent.name, "認証まわりを直して");
    assert_eq!(agent.slug, "repo");
    assert_eq!(agent.status, "done");
    assert_eq!(agent.last_event, "直しました");
    assert_eq!(agent.model, "gpt-5");
    assert_eq!(agent.cwd, "/work/repo");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn opencode_turn_records_keep_priced_assistant_messages_in_the_turn() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);",
    ).unwrap();
    let rows = [
        ("m0", "ses", 900, r#"{"role":"assistant","modelID":"old","cost":9,"tokens":{"input":9,"output":9,"reasoning":0,"cache":{"read":0,"write":0}}}"#),
        ("m1", "ses", 1_000, r#"{"role":"user"}"#),
        ("m2", "ses", 1_001, r#"{"role":"assistant","modelID":"kimi-k2","providerID":"opencode-go","cost":0.25,"tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":40,"write":3}}}"#),
        ("m3", "ses", 1_002, r#"{"role":"assistant","modelID":"free","cost":0,"tokens":{"input":7,"output":1,"reasoning":0,"cache":{"read":0,"write":0}}}"#),
        ("m4", "ses", 1_003, r#"{"role":"assistant","modelID":"failed","cost":0,"tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"error":{"name":"APIError"}}"#),
        ("m5", "other", 1_004, r#"{"role":"assistant","modelID":"other","cost":1,"tokens":{"input":1,"output":1}}"#),
    ];
    for (id, session, at, data) in rows {
        conn.execute(
            "INSERT INTO message VALUES (?1, ?2, ?3, ?3, ?4)",
            rusqlite::params![id, session, at, data],
        ).unwrap();
    }
    let records = opencode_message_records(&conn, "ses", 1_000).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].model, "kimi-k2");
    assert_eq!(
        records[0].usage,
        TokenUsage { input: 100, cached_input: 40, cache_write: 3, output: 20, reasoning: 5 }
    );
    assert_eq!(records[0].cost_usd.as_ref().and_then(serde_json::Number::as_f64), Some(0.25));
    assert_eq!(records[0].request, Some(("m2".into(), String::new())));
    assert_eq!(records[1].model, "free");
    assert_eq!(records[1].cost_usd, None);
}
