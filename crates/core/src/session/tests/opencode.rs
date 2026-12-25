use super::*;

#[test]
fn opencode_session_maps_db_row_and_tool() {
    let dir = Tmp::dir("opencode");
    let db = dir.path().join("opencode.db");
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
    let created = T0 as i64;
    conn.execute(
        "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model,tokens_input,tokens_output,tokens_cache_read)
             VALUES ('ses_main','p','neon','/proj/x','SEO改善','1',?1,?1,?2,1000,200,300)",
        rusqlite::params![created, r#"{"id":"deepseek-v4-flash","providerID":"opencode"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session (id,project_id,parent_id,slug,directory,title,version,time_created,time_updated,model,tokens_input,tokens_output,tokens_cache_read)
             VALUES ('ses_sub','p','ses_main','otter','/proj/x','調査','1',?1,?1,?2,10,5,0)",
        rusqlite::params![created, r#"{"id":"kimi-k2","providerID":"opencode-go"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1','ses_main',?1,?1,?2)",
        rusqlite::params![created + 1, r#"{"role":"user"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m2','ses_main',?1,?1,?2)",
        rusqlite::params![created + 4, r#"{"role":"assistant"}"#],
    )
    .unwrap();
    for (id, message, at, data) in [
        ("p1", "m1", created + 1, r#"{"type":"text","text":"調べて"}"#),
        ("p2", "m2", created + 2, r#"{"type":"reasoning","text":"まず考える"}"#),
        (
            "p3",
            "m2",
            created + 3,
            r#"{"type":"tool","tool":"bash","state":{"input":{"command":"ls -la"}}}"#,
        ),
        ("p4", "m2", created + 4, r#"{"type":"text","text":"結果です"}"#),
    ] {
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,?2,'ses_main',?3,?3,?4)",
            rusqlite::params![id, message, at, data],
        )
        .unwrap();
    }
    drop(conn);

    let now = T0 as u128;
    let agents = parsers::scan_opencode_db(&db, now).unwrap();
    let sub = agents.iter().find(|agent| agent.session_id == "ses_sub").unwrap();
    let sub_session = from_agent(sub);
    assert_eq!(sub_session.id, SessionId("ses_sub".into()));
    assert_eq!(sub_session.agent, AgentKind::OpenCode);
    assert_eq!(sub_session.parent, Some(SessionId("ses_main".into())));
    assert_eq!(sub_session.model.model.as_deref(), Some("kimi-k2"));
    assert_eq!(sub_session.model.provider.as_deref(), Some("opencode-go"));
    assert_eq!(sub_session.turns.len(), 1);
    assert!(sub_session.turns[0].items.is_empty());
    assert_eq!(sub_session.turns[0].status, TurnStatus::Completed);

    let mut main = agents
        .into_iter()
        .find(|agent| agent.session_id == "ses_main")
        .unwrap();
    parsers::opencode_detail(&mut main);
    let session = from_agent(&main);
    assert_eq!(session.id, SessionId("ses_main".into()));
    assert_eq!(session.agent, AgentKind::OpenCode);
    assert_eq!(session.title.as_deref(), Some("SEO改善"));
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/proj/x")));
    assert_eq!(session.parent, None);
    assert_eq!(session.model.model.as_deref(), Some("deepseek-v4-flash"));
    assert_eq!(session.model.effort, None);
    assert_eq!(session.model.service_tier, None);
    assert_eq!(
        session.usage,
        TokenUsage {
            input: 1000,
            cached_input: 300,
            cache_write: 0,
            output: 200,
            reasoning: 0,
        }
    );
    assert_eq!(session.started_at, Some(T0));
    assert_eq!(session.turns.len(), 1);
    assert_eq!(
        roles(&session.turns[0].items),
        ["user", "command", "assistant", "reasoning"]
    );
    assert_eq!(
        session.turns[0].items[0],
        TurnItem::UserMessage {
            text: "調べて".into()
        }
    );
    assert_eq!(
        session.turns[0].items[1],
        TurnItem::Command {
            context: CommandContext { started_at: Some(T0 + 3), cwd: None },
            command: "ls -la".into(),
            exit_code: None,
            output: None,
        end: CommandEnd::Unspecified,
    }
    );
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } if opencode_shell_name(name)
    )));
    assert_eq!(session.turns[0].status, TurnStatus::Running);
    assert_eq!(session.turns[0].started_at, Some(T0 + 1));
    assert_eq!(session.turns[0].completed_at, None);
    assert_eq!(session.context, None);
    assert_eq!(session.git, None);
    assert!(session.turns.iter().all(|turn| turn.checkpoint.is_none()));
}

#[test]
fn opencode_bash_command() {
    let dir = Tmp::dir("opencode-bash");
    let db = dir.path().join("opencode.db");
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
    let created = T0 as i64;
    conn.execute(
        "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model)
             VALUES ('ses_bash','p','shell','/tmp/proj','hello','1',?1,?1,'kimi')",
        [created],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1','ses_bash',?1,?1,?2)",
        rusqlite::params![created + 1, r#"{"role":"user"}"#],
    )
    .unwrap();
    for (id, at, data) in [
        ("p1", created + 1, r#"{"type":"text","text":"hello"}"#),
        (
            "p2",
            created + 2,
            r#"{"type":"tool","tool":"bash","state":{"input":{"command":"ls /tmp/proj"},"output":"a.txt"}}"#,
        ),
        (
            "p3",
            created + 3,
            r#"{"type":"tool","tool":"bash","state":{"status":"error","input":{"command":"false"},"output":"nope"}}"#,
        ),
    ] {
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,'m1','ses_bash',?2,?2,?3)",
            rusqlite::params![id, at, data],
        )
        .unwrap();
    }
    drop(conn);

    let mut agent = parsers::scan_opencode_db(&db, T0 as u128)
        .unwrap()
        .into_iter()
        .find(|agent| agent.session_id == "ses_bash")
        .unwrap();
    parsers::opencode_detail(&mut agent);
    let session = from_agent(&agent);
    let commands: Vec<_> = session
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter(|item| matches!(item, TurnItem::Command { .. }))
        .cloned()
        .collect();
    assert_eq!(
        commands,
        [
            TurnItem::Command {
                context: CommandContext { started_at: Some(T0 + 2), cwd: None },
                command: "ls /tmp/proj".into(),
                exit_code: None,
                output: Some("a.txt".into()),
        end: CommandEnd::Unspecified,
    },
            TurnItem::Command {
                context: CommandContext { started_at: Some(T0 + 3), cwd: None },
                command: "false".into(),
                exit_code: Some(1),
                output: Some("nope".into()),
                end: CommandEnd::Failed,
            },
        ]
    );
    assert!(!session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } if opencode_shell_name(name)
    ))));
}

#[test]
fn opencode_file_changes() {
    let dir = Tmp::dir("opencode-file");
    let db = dir.path().join("opencode.db");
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
    let created = T0 as i64;
    conn.execute(
        "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model)
             VALUES ('ses_file','p','edit','/tmp/proj','hello','1',?1,?1,'kimi')",
        [created],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1','ses_file',?1,?1,?2)",
        rusqlite::params![created + 1, r#"{"role":"user"}"#],
    )
    .unwrap();
    for (id, at, data) in [
        ("p1", created + 1, r#"{"type":"text","text":"hello"}"#),
        (
            "p2",
            created + 2,
            r#"{"type":"tool","tool":"edit","state":{"status":"completed","input":{"filePath":"/tmp/proj/a.txt","oldString":"a","newString":"b\nc"}}}"#,
        ),
        (
            "p3",
            created + 3,
            r#"{"type":"tool","tool":"write","state":{"input":{"filePath":"/tmp/proj/c.txt","content":"x\ny\nz"}}}"#,
        ),
        (
            "p4",
            created + 4,
            r#"{"type":"tool","tool":"edit","state":{"status":"error","input":{"filePath":"/tmp/proj/d.txt","oldString":"z","newString":"qq"}}}"#,
        ),
    ] {
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,'m1','ses_file',?2,?2,?3)",
            rusqlite::params![id, at, data],
        )
        .unwrap();
    }
    drop(conn);

    let mut agent = parsers::scan_opencode_db(&db, T0 as u128)
        .unwrap()
        .into_iter()
        .find(|agent| agent.session_id == "ses_file")
        .unwrap();
    parsers::opencode_detail(&mut agent);
    let session = from_agent(&agent);
    let files: Vec<_> = session
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter(|item| matches!(item, TurnItem::FileChange { .. }))
        .cloned()
        .collect();
    assert_eq!(
        files,
        [
            TurnItem::FileChange {
                path: PathBuf::from("/tmp/proj/a.txt"),
                additions: Some(2),
                deletions: Some(1),
            },
            TurnItem::FileChange {
                path: PathBuf::from("/tmp/proj/c.txt"),
                additions: Some(3),
                deletions: None,
            },
        ]
    );
    assert!(files.iter().all(|item| !matches!(
        item,
        TurnItem::FileChange { path, .. } if path.ends_with("d.txt")
    )));
    assert!(!session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } | TurnItem::AssistantMessage { text: name }
            if opencode_file_name(name) && !name.contains("d.txt")
    ))));
    assert!(session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } if name.contains("/d.txt")
    ))));
}

#[test]
fn opencode_todowrite_plan() {
    let dir = Tmp::dir("opencode-todo");
    let db = dir.path().join("opencode.db");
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
    let created = T0 as i64;
    conn.execute(
        "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model)
             VALUES ('ses_todo','p','plan','/tmp/proj','hello','1',?1,?1,'kimi')",
        [created],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1','ses_todo',?1,?1,?2)",
        rusqlite::params![created + 1, r#"{"role":"user"}"#],
    )
    .unwrap();
    for (id, at, data) in [
        ("p1", created + 1, r#"{"type":"text","text":"hello"}"#),
        (
            "p2",
            created + 2,
            r#"{"type":"tool","tool":"todowrite","state":{"input":{"todos":[{"content":"read","status":"completed"},{"content":"edit","status":"in_progress"},{"content":"test","status":"pending"},{"content":"skip-me","status":"cancelled"}]}}}"#,
        ),
    ] {
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,'m1','ses_todo',?2,?2,?3)",
            rusqlite::params![id, at, data],
        )
        .unwrap();
    }
    drop(conn);

    let mut agent = parsers::scan_opencode_db(&db, T0 as u128)
        .unwrap()
        .into_iter()
        .find(|agent| agent.session_id == "ses_todo")
        .unwrap();
    parsers::opencode_detail(&mut agent);
    assert!(agent.logs.iter().any(|log| log.role == "tool" && log.text.eq_ignore_ascii_case("todowrite")));
    let session = from_agent(&agent);
    let plans: Vec<_> = session
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter(|item| matches!(item, TurnItem::Plan { .. }))
        .cloned()
        .collect();
    assert_eq!(
        plans,
        [TurnItem::Plan {
            steps: vec![
                PlanStep {
                    text: "read".into(),
                    status: PlanStepStatus::Completed,
                },
                PlanStep {
                    text: "edit".into(),
                    status: PlanStepStatus::InProgress,
                },
                PlanStep {
                    text: "test".into(),
                    status: PlanStepStatus::Pending,
                },
            ],
        }]
    );
    assert!(session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
        item,
        TurnItem::UserMessage { text } if text == "hello"
    ))));
    assert!(!session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } if opencode_plan_name(name)
    ))));
    assert!(!session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
        item,
        TurnItem::AssistantMessage { text } if opencode_plan_name(text)
    ))));
    assert!(!session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
        item,
        TurnItem::FileChange { .. }
    ))));
}

fn opencode_fixture(name: &str, session_id: &str) -> (Tmp, rusqlite::Connection) {
    let dir = Tmp::dir(name);
    let db = dir.path().join("opencode.db");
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
    let created = T0 as i64;
    conn.execute(
        "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model)
             VALUES (?1,'p','err','/tmp/proj','hello','1',?2,?2,'kimi')",
        rusqlite::params![session_id, created],
    )
    .unwrap();
    (dir, conn)
}

fn load_opencode(dir: &Tmp, session_id: &str) -> Agent {
    let db = dir.path().join("opencode.db");
    let mut agent = parsers::scan_opencode_db(&db, T0 as u128)
        .unwrap()
        .into_iter()
        .find(|agent| agent.session_id == session_id)
        .unwrap();
    parsers::opencode_detail(&mut agent);
    agent
}

#[test]
fn opencode_message_error_fails_turn() {
    let session_id = "ses_msg_err";
    let (dir, conn) = opencode_fixture("opencode-msg-err", session_id);
    let created = T0 as i64;
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1',?1,?2,?2,?3)",
        rusqlite::params![session_id, created + 1, r#"{"role":"user"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m2',?1,?2,?2,?3)",
        rusqlite::params![
            session_id,
            created + 2,
            r#"{"role":"assistant","finish":"error","error":"API Error: rate limit reached"}"#
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p1','m1',?1,?2,?2,?3)",
        rusqlite::params![session_id, created + 1, r#"{"type":"text","text":"hello"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p2','m2',?1,?2,?2,?3)",
        rusqlite::params![session_id, created + 2, r#"{"type":"text","text":"stopped"}"#],
    )
    .unwrap();
    drop(conn);

    let agent = load_opencode(&dir, session_id);
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].status, TurnStatus::Failed(ErrorClass::UsageLimit));
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::AssistantMessage { text } if text == "stopped"
    )));
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::Error { class: ErrorClass::UsageLimit, message }
            if message == "API Error: rate limit reached"
    )));
}

#[test]
fn opencode_tool_error_does_not_fail_turn() {
    let session_id = "ses_tool_err";
    let (dir, conn) = opencode_fixture("opencode-tool-err", session_id);
    let created = T0 as i64;
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1',?1,?2,?2,?3)",
        rusqlite::params![session_id, created + 1, r#"{"role":"user"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m2',?1,?2,?2,?3)",
        rusqlite::params![session_id, created + 2, r#"{"role":"assistant","finish":"stop"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p1','m1',?1,?2,?2,?3)",
        rusqlite::params![session_id, created + 1, r#"{"type":"text","text":"hello"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p2','m2',?1,?2,?2,?3)",
        rusqlite::params![
            session_id,
            created + 2,
            r#"{"type":"tool","tool":"bash","state":{"status":"error","input":{"command":"false"},"output":"nope","error":"nope"}}"#
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p3','m2',?1,?2,?2,?3)",
        rusqlite::params![session_id, created + 3, r#"{"type":"text","text":"done"}"#],
    )
    .unwrap();
    drop(conn);

    let agent = load_opencode(&dir, session_id);
    assert!(agent.logs.iter().any(|log| log.role == "tool" && log.text.contains("bash")));
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 1);
    // 最終更新が scan の now と同じなので、失敗印が無い最後の turn は Running のまま。
    assert_eq!(session.turns[0].status, TurnStatus::Running);
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::AssistantMessage { text } if text == "done"
    )));
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::Command { command, exit_code: Some(1), .. } if command == "false"
    )));
    // "nope" は rate limit ではなく空でもないので Provider。
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::Error { class: ErrorClass::Provider, message } if message == "nope"
    )));
}

#[test]
fn opencode_turn_status_and_duration() {
    let session_id = "ses_dur";
    let (dir, conn) = opencode_fixture("opencode-dur", session_id);
    let created = T0 as i64;
    for (id, at, data) in [
        ("m1", created + 1_000, r#"{"role":"user"}"#.to_string()),
        (
            "m2",
            created + 1_000,
            format!(
                r#"{{"role":"assistant","finish":"stop","time":{{"created":{},"completed":{}}}}}"#,
                T0 + 1_000,
                T0 + 5_000
            ),
        ),
        ("m3", created + 10_000, r#"{"role":"user"}"#.to_string()),
        (
            "m4",
            created + 10_000,
            format!(
                r#"{{"role":"assistant","finish":"stop","time":{{"created":{},"completed":{}}}}}"#,
                T0 + 10_000,
                T0 + 12_000
            ),
        ),
    ] {
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES (?1,?2,?3,?3,?4)",
            rusqlite::params![id, session_id, at, data],
        )
        .unwrap();
    }
    for (id, message, at, data) in [
        ("p1", "m1", created + 1_000, r#"{"type":"text","text":"hello"}"#),
        ("p2", "m2", created + 2_000, r#"{"type":"text","text":"one"}"#),
        ("p3", "m3", created + 10_000, r#"{"type":"text","text":"hello"}"#),
        ("p4", "m4", created + 11_000, r#"{"type":"text","text":"two"}"#),
    ] {
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,?2,?3,?4,?4,?5)",
            rusqlite::params![id, message, session_id, at, data],
        )
        .unwrap();
    }
    drop(conn);

    let session = from_agent(&load_opencode(&dir, session_id));
    assert_eq!(session.turns.len(), 2);
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    assert_eq!(session.turns[1].status, TurnStatus::Completed);
    assert_eq!(session.turns[0].started_at, Some(T0 + 1_000));
    assert_eq!(session.turns[0].completed_at, Some(T0 + 5_000));
    assert_eq!(session.turns[1].started_at, Some(T0 + 10_000));
    assert_eq!(session.turns[1].completed_at, Some(T0 + 12_000));
}

#[test]
fn opencode_interrupted_turn() {
    let session_id = "ses_intr";
    let (dir, conn) = opencode_fixture("opencode-intr", session_id);
    let created = T0 as i64;
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1',?1,?2,?2,?3)",
        rusqlite::params![session_id, created + 1_000, r#"{"role":"user"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m2',?1,?2,?2,?3)",
        rusqlite::params![
            session_id,
            created + 2_000,
            format!(
                r#"{{"role":"assistant","finish":"abort","time":{{"created":{},"completed":{}}}}}"#,
                T0 + 1_000,
                T0 + 5_000
            )
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p1','m1',?1,?2,?2,?3)",
        rusqlite::params![session_id, created + 1_000, r#"{"type":"text","text":"hello"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p2','m2',?1,?2,?2,?3)",
        rusqlite::params![session_id, created + 2_000, r#"{"type":"text","text":"stopped"}"#],
    )
    .unwrap();
    drop(conn);

    let session = from_agent(&load_opencode(&dir, session_id));
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].status, TurnStatus::Interrupted);
    assert_eq!(session.turns[0].completed_at, Some(T0 + 5_000));
}

#[test]
fn opencode_turn_usage_and_context() {
    let session_id = "ses_usage";
    let (dir, conn) = opencode_fixture("opencode-usage", session_id);
    let created = T0 as i64;
    conn.execute(
        "UPDATE session SET tokens_input=1000, tokens_output=200, tokens_cache_read=300 WHERE id=?1",
        [session_id],
    )
    .unwrap();
    let assistant = |completed: u64, input: u64, output: u64, reasoning: u64, read: u64, write: u64| {
        format!(
            r#"{{"role":"assistant","finish":"stop","cost":1.25,"time":{{"created":{},"completed":{}}},"tokens":{{"input":{},"output":{},"reasoning":{},"cache":{{"read":{},"write":{}}}}}}}"#,
            completed - 1,
            completed,
            input,
            output,
            reasoning,
            read,
            write
        )
    };
    for (id, at, data) in [
        ("m1", created + 1_000, r#"{"role":"user"}"#.to_string()),
        ("m2", created + 2_000, assistant(T0 + 5_000, 10, 4, 1, 2, 1)),
        ("m2b", created + 3_000, assistant(T0 + 6_000, 5, 6, 1, 1, 1)),
        ("m3", created + 10_000, r#"{"role":"user"}"#.to_string()),
        ("m4", created + 11_000, assistant(T0 + 12_000, 20, 7, 2, 4, 3)),
    ] {
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES (?1,?2,?3,?3,?4)",
            rusqlite::params![id, session_id, at, data],
        )
        .unwrap();
    }
    for (id, message, at, data) in [
        ("p1", "m1", created + 1_000, r#"{"type":"text","text":"hello"}"#),
        ("p2", "m2", created + 2_000, r#"{"type":"text","text":"one"}"#),
        ("p2b", "m2b", created + 3_000, r#"{"type":"text","text":"more"}"#),
        ("p3", "m3", created + 10_000, r#"{"type":"text","text":"hello"}"#),
        ("p4", "m4", created + 11_000, r#"{"type":"text","text":"two"}"#),
    ] {
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,?2,?3,?4,?4,?5)",
            rusqlite::params![id, message, session_id, at, data],
        )
        .unwrap();
    }
    drop(conn);

    let session = from_agent(&load_opencode(&dir, session_id));
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
    assert_eq!(session.turns.len(), 2);
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    assert_eq!(session.turns[1].status, TurnStatus::Completed);
    assert_eq!(
        session.usage,
        TokenUsage {
            input: 1000,
            cached_input: 300,
            cache_write: 0,
            output: 200,
            reasoning: 0,
        }
    );
    assert_eq!(
        session.turns[0].usage,
        Some(TokenUsage {
            input: 15,
            cached_input: 3,
            cache_write: 2,
            output: 10,
            reasoning: 2,
        })
    );
    assert_eq!(
        session.turns[1].usage,
        Some(TokenUsage {
            input: 20,
            cached_input: 4,
            cache_write: 3,
            output: 7,
            reasoning: 2,
        })
    );
    assert_eq!(
        session.context,
        Some(ContextWindow {
            used: 20 + 4 + 3,
            max: None,
            auto_compact_threshold: None,
        })
    );
    assert_eq!(session.model.effort, None);
}
