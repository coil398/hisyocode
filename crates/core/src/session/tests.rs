use super::*;
use crate::scan::parsers;
use std::fs;
use std::path::{Path, PathBuf};

mod claude;
mod grok;
mod opencode;

use claude::claude_text;

const T0: u64 = 1_700_000_000_000;

fn hook_run(event: &str, status: crate::agent::HookStatus, output: &str) -> HookRun {
    HookRun {
        event: event.into(), label: event.into(), status, exit_code: None,
        output: output.into(), at: None, source: None, duration_ms: None,
    }
}

#[test]
fn stop_hook_continuation_extracts_only_a_blocked_stop_reason() {
    use crate::agent::HookStatus::{Blocked, Failed, Succeeded};

    assert_eq!(
        hook_run("Stop", Blocked, r#"{"decision":"block","reason":"  指示文  "}"#).continuation().as_deref(),
        Some("指示文"),
    );
    assert_eq!(hook_run("Stop", Blocked, "  stderr の指示  ").continuation().as_deref(), Some("stderr の指示"));
    assert_eq!(hook_run("Stop", Blocked, r#"{"decision":"block","reason":"途中""#).continuation().as_deref(), Some(""));
    assert_eq!(hook_run("UserPromptSubmit", Blocked, "指示").continuation(), None);
    assert_eq!(hook_run("Stop", Succeeded, "指示").continuation(), None);
    assert_eq!(hook_run("Stop", Failed, "指示").continuation(), None);
}

#[test]
fn auto_review_action_text_is_human_readable_and_bounded() {
    let review = |action| ApprovalReview {
        id: "r".into(), thread_id: "t".into(), decision: ApprovalReviewDecision::Denied,
        reason: None, risk_level: None, action, denied_event: Some(serde_json::json!({"action":{"original":true}})),
    };
    let command = review(serde_json::json!({"type":"command","source":"unifiedExec","command":"cargo test","cwd":"/work"}));
    assert_eq!(command.action_text(), "コマンド: cargo test\n作業フォルダ: /work");
    let execve = review(serde_json::json!({"type":"execve","program":"/bin/rm","argv":["/bin/rm","-rf","/data"],"cwd":"/tmp"}));
    let text = execve.action_text();
    assert!(text.contains("/bin/rm") && text.contains("-rf") && text.contains("/data"));
    let read_only = review(serde_json::json!({"type":"requestPermissions","permissions":{"fileSystem":{"read":["/etc/hosts"],"write":null,"entries":null}}}));
    assert!(read_only.action_text().contains("/etc/hosts"));
    assert!(!read_only.action_text().contains("書き込み"));
    let entry = review(serde_json::json!({"type":"requestPermissions","permissions":{"fileSystem":{"entries":[{"path":"/tmp/a","access":"write"}]}}}));
    assert!(entry.action_text().contains("write: /tmp/a"));
    for (path, expected) in [
        (serde_json::json!({"type":"path","path":"/tmp/a"}), "/tmp/a"),
        (serde_json::json!({"type":"glob_pattern","pattern":"/tmp/**/*.rs"}), "/tmp/**/*.rs"),
        (serde_json::json!({"type":"special","value":{"kind":"project_roots","subpath":"src"}}), "project_roots / subpath: src"),
    ] {
        let review = review(serde_json::json!({"type":"requestPermissions","permissions":{"fileSystem":{"entries":[{"path":path,"access":"write"}]}}}));
        assert!(review.action_text().contains(expected), "{}", review.action_text());
    }
    let execve = review(serde_json::json!({"type":"execve","program":"/usr/bin/rm","argv":["rm","-rf","/data"]}));
    assert!(execve.action_text().contains("/usr/bin/rm -rf /data"));
    let network = review(serde_json::json!({"type":"requestPermissions","permissions":{"fileSystem":null,"network":{"enabled":true}}}));
    assert!(network.action_text().contains("ネットワーク"));
    let reason = ApprovalReview { reason: Some("必要な理由".into()), ..review(serde_json::json!({"type":"requestPermissions","permissions":{"network":{"enabled":true}}})) };
    assert!(reason.action_text().contains("ネットワーク") && reason.action_text().contains("必要な理由"));
    let patch = review(serde_json::json!({"type":"applyPatch","files":["a.rs","b.rs","c.rs","d.rs","e.rs","f.rs"]}));
    assert!(patch.action_text().contains("ほか 1 件"));
    let network = review(serde_json::json!({"type":"networkAccess","protocol":"https","host":"example.test","port":443}));
    assert!(network.action_text().contains("https://example.test:443"));
    let mcp = review(serde_json::json!({"type":"mcpToolCall","server":"docs","toolTitle":"Search"}));
    assert!(mcp.action_text().contains("docs / Search"));
    let stdin = review(serde_json::json!({"type":"writeStdin","stdin":"x".repeat(5000)}));
    let text = stdin.action_text();
    assert!(text.len() <= 1500);
    assert!(text.contains('…'));
    assert!(!text.contains("\"type\""));
    assert_eq!(stdin.denied_event.as_ref().unwrap()["action"]["original"], true);
}

struct Tmp(PathBuf);

impl Tmp {
    fn file(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-session-{name}-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        Self(path)
    }

    fn dir(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-session-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        if self.0.is_dir() {
            let _ = fs::remove_dir_all(&self.0);
        } else {
            let _ = fs::remove_file(&self.0);
        }
    }
}

fn roles(items: &[TurnItem]) -> Vec<&'static str> {
    items
        .iter()
        .map(|item| match item {
            TurnItem::UserMessage { .. } => "user",
            TurnItem::AssistantMessage { .. } => "assistant",
            TurnItem::Reasoning { .. } => "reasoning",
            TurnItem::Command { .. } => "command",
            TurnItem::OtherTool { .. } => "tool",
            _ => "other",
        })
        .collect()
}

fn parse(label: &str, runtime: &str, body: &str, now: u128) -> Agent {
    let file = Tmp::file(label);
    fs::write(file.path(), body).unwrap();
    parsers::parse_jsonl(file.path(), runtime, T0 as u128, now).expect("agent")
}

fn scan_turn(at: u64, role: &str, text: &str) -> ScanTurn {
    ScanTurn {
        id: format!("{role}-{at}"),
        at,
        role: role.into(),
        text: text.into(),
        reasoning: String::new(),
        images: vec![],
    }
}

#[test]
fn claude_import_keeps_hook_attachments_in_their_turn() {
    let input = include_str!("../../tests/fixtures/claude/injected-prompts.jsonl");
    let session = from_agent(&parse("claude-hook-context", "claude", input, T0 as u128));
    let contexts = session.turns[0].items.iter().filter_map(|item| match item {
        TurnItem::HookContext(context) => Some((context.event.as_str(), context.text.as_str())),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(contexts, [("SessionStart", "startup context"), ("UserPromptSubmit", "before answering")]);
}

#[test]
fn codex_import_keeps_recorded_hook_prompts_in_their_turn() {
    let input = include_str!("../../tests/fixtures/codex/hook-prompt.jsonl");
    let session = from_agent(&parse("codex-hook-context", "codex", input, T0 as u128));
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item, TurnItem::HookContext(context)
            if context.event == "UserPromptSubmit" && context.text == "追加の指示"
    )));
}

#[test]
fn turns_group_two_user_utterances() {
    let mut agent = Agent::default();
    agent.status = "idle".into();
    agent.runtime = "codex".into();
    agent.turns = vec![
        scan_turn(T0, "user", "first"),
        scan_turn(T0 + 10, "assistant", "a1"),
        scan_turn(T0 + 20, "tool", "bash"),
        scan_turn(T0 + 30, "reasoning", "r1"),
        scan_turn(T0 + 40, "user", "second"),
        scan_turn(T0 + 50, "assistant", "a2"),
        scan_turn(T0 + 60, "tool", "ls"),
        scan_turn(T0 + 70, "reasoning", "r2"),
    ];
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 2);
    assert_eq!(session.turns[0].index, 0);
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    assert_eq!(session.turns[0].started_at, Some(T0));
    assert_eq!(session.turns[0].completed_at, Some(T0 + 30));
    assert_eq!(
        roles(&session.turns[0].items),
        ["user", "assistant", "tool", "reasoning"]
    );
    assert_eq!(
        session.turns[0].items,
        [
            TurnItem::UserMessage {
                text: "first".into()
            },
            TurnItem::AssistantMessage { text: "a1".into() },
            TurnItem::OtherTool {
                name: "bash".into()
            },
            TurnItem::Reasoning { text: "r1".into() },
        ]
    );
    assert_eq!(session.turns[1].index, 1);
    assert_eq!(session.turns[1].status, TurnStatus::Completed);
    assert_eq!(session.turns[1].started_at, Some(T0 + 40));
    assert_eq!(session.turns[1].completed_at, Some(T0 + 70));
    assert_eq!(
        roles(&session.turns[1].items),
        ["user", "assistant", "tool", "reasoning"]
    );
    assert_eq!(
        session.turns[1].items,
        [
            TurnItem::UserMessage {
                text: "second".into()
            },
            TurnItem::AssistantMessage { text: "a2".into() },
            TurnItem::OtherTool { name: "ls".into() },
            TurnItem::Reasoning { text: "r2".into() },
        ]
    );

    agent.status = "running".into();
    let running = from_agent(&agent);
    assert_eq!(running.turns.len(), 2);
    assert_eq!(running.turns[0].status, TurnStatus::Completed);
    assert_eq!(running.turns[0].completed_at, Some(T0 + 30));
    assert_eq!(running.turns[1].status, TurnStatus::Running);
    assert_eq!(running.turns[1].completed_at, None);
    assert_eq!(running.turns[1].started_at, Some(T0 + 40));
}

#[test]
fn codex_session_maps_meta_usage_and_turns() {
    let now = (T0 + 4_000) as u128;
    let agent = parse(
        "codex",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-codex","cwd":"/proj/app","title":"市況ボード","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"user_message","message":"銘柄を足す"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"agent_reasoning","text":"まず一覧を見る"}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"agent_message","message":"足します"}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":120,"cached_input_tokens":40,"output_tokens":15,"reasoning_output_tokens":7}}}}
"#,
        now,
    );
    let session = from_agent(&agent);
    assert_eq!(session.id, SessionId("sess-codex".into()));
    assert_eq!(session.agent, AgentKind::Codex);
    assert_eq!(session.title.as_deref(), Some("市況ボード"));
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/proj/app")));
    assert_eq!(session.parent, None);
    assert_eq!(session.model.model.as_deref(), Some("gpt-5.4"));
    assert_eq!(session.model.effort, None);
    assert_eq!(session.model.service_tier, None);
    assert_eq!(session.git, None);
    assert_eq!(session.context, None);
    assert!(session.pending_approvals.is_empty());
    assert_eq!(
        session.usage,
        TokenUsage {
            input: 120,
            cached_input: 40,
            cache_write: 0,
            output: 15,
            reasoning: 7,
        }
    );
    assert_eq!(session.started_at, Some(T0));
    assert_eq!(session.updated_at, Some(T0 + 4_000));
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].index, 0);
    assert_eq!(session.turns[0].status, TurnStatus::Running);
    assert_eq!(session.turns[0].started_at, Some(T0 + 1_000));
    assert_eq!(session.turns[0].completed_at, None);
    assert_eq!(
        roles(&session.turns[0].items),
        ["user", "assistant", "reasoning"]
    );
    assert_eq!(
        session.turns[0].items[0],
        TurnItem::UserMessage {
            text: "銘柄を足す".into()
        }
    );
    assert_eq!(
        session.turns[0].items[2],
        TurnItem::Reasoning {
            text: "まず一覧を見る".into()
        }
    );
    assert!(session.turns.iter().all(|turn| turn.usage.is_none()));
    assert!(session.turns.iter().all(|turn| turn.checkpoint.is_none()));

    let json = serde_json::to_string(&session).unwrap();
    let back: Session = serde_json::from_str(&json).unwrap();
    assert_eq!(back, session);
    assert!(json.contains("\"sess-codex\""));

    let mut idle = agent.clone();
    idle.status = "idle".into();
    let idle_session = from_agent(&idle);
    assert_eq!(
        idle_session.turns.last().unwrap().status,
        TurnStatus::Completed
    );
    assert_eq!(
        idle_session.turns.last().unwrap().completed_at,
        Some(T0 + 3_000)
    );
    let mut failed = agent.clone();
    failed.status = "error".into();
    assert_eq!(
        from_agent(&failed).turns.last().unwrap().status,
        TurnStatus::Failed(ErrorClass::Unknown)
    );
    let mut unknown = agent;
    unknown.status = "bogus".into();
    assert_eq!(
        from_agent(&unknown).turns.last().unwrap().status,
        TurnStatus::Unknown
    );
}

#[test]
fn codex_subagent_and_pending_approvals() {
    let now = (T0 + 9_000) as u128;
    let child = parse(
        "codex-sub",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"child-1","cwd":"/proj/app","parent_thread_id":"main-9","model":"codex-auto-review"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"agent_message","message":"レビューします"}}
"#,
        now,
    );
    let session = from_agent(&child);
    assert_eq!(session.id, SessionId("child-1".into()));
    assert_eq!(session.agent, AgentKind::Codex);
    assert_eq!(session.parent, Some(SessionId("main-9".into())));
    assert_eq!(session.model.model.as_deref(), Some("codex-auto-review"));

    let cases = [
        (
            "exec_approval_request",
            r#""command":"cargo test""#,
            ApprovalKind::Command,
            "cargo test",
        ),
        (
            "apply_patch_approval_request",
            r#""command":"diff a b""#,
            ApprovalKind::FilePatch,
            "diff a b",
        ),
        (
            "request_permissions",
            r#""reason":"network""#,
            ApprovalKind::Permissions,
            "network",
        ),
        (
            "request_user_input",
            r#""prompt":"which file""#,
            ApprovalKind::UserInput,
            "which file",
        ),
    ];
    for (kind, extra, expect, detail) in cases {
        let body = format!(
            r#"{{"timestamp":1700000000000,"type":"session_meta","payload":{{"id":"apr","cwd":"/proj"}}}}
{{"timestamp":1700000001000,"type":"event_msg","payload":{{"type":"user_message","message":"進めて"}}}}
{{"timestamp":1700000002000,"type":"event_msg","payload":{{"type":"{kind}",{extra}}}}}
"#
        );
        let agent = parse(kind, "codex", &body, now);
        let session = from_agent(&agent);
        assert_eq!(session.pending_approvals.len(), 1, "{kind}");
        assert_eq!(session.pending_approvals[0].kind, expect, "{kind}");
        assert_eq!(session.pending_approvals[0].detail, detail, "{kind}");
        assert_eq!(session.pending_approvals[0].requested_at, None);
        assert_eq!(
            session.turns.last().unwrap().status,
            TurnStatus::WaitingApproval,
            "{kind}"
        );
    }
}

#[test]
fn devin_session_maps_db_and_tool_log() {
    let dir = Tmp::dir("devin");
    let db = dir.path().join("sessions.db");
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
    let sec = (T0 / 1000) as i64;
    conn.execute(
        "INSERT INTO sessions VALUES ('s-main','/proj/hisyocode','windsurf','swe-2-high','bypass',?1,?1,'エージェントを増やす',0)",
        [sec],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_nodes (session_id,node_id,chat_message,created_at) VALUES \
             ('s-main',1,'{\"role\":\"user\",\"content\":\"エージェントを増やして\"}',?1),\
             ('s-main',2,'{\"role\":\"assistant\",\"content\":\"\",\"metadata\":{\"metrics\":{\"input_tokens\":100,\"output_tokens\":20,\"cache_read_tokens\":50},\"extensions\":{\"chisel/tool_call_content\":{\"a\":{\"title\":\"Ran cargo test\"}}}}}',?1)",
        [sec],
    )
    .unwrap();
    drop(conn);

    let agents = parsers::scan_devin_db(&db, T0 as u128).unwrap();
    let mut main = agents
        .into_iter()
        .find(|agent| agent.session_id == "s-main")
        .expect("devin main");
    parsers::devin_detail(&mut main);
    let session = from_agent(&main);
    assert_eq!(session.id, SessionId("s-main".into()));
    assert_eq!(session.agent, AgentKind::Devin);
    assert_eq!(session.title.as_deref(), Some("エージェントを増やす"));
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/proj/hisyocode")));
    assert_eq!(session.model.model.as_deref(), Some("swe-2-high"));
    assert_eq!(session.parent, None);
    assert_eq!(
        session.usage,
        TokenUsage {
            input: 100,
            cached_input: 50,
            cache_write: 0,
            output: 20,
            reasoning: 0,
        }
    );
    assert_eq!(session.turns.len(), 1);
    assert_eq!(roles(&session.turns[0].items), ["user", "tool"]);
    assert_eq!(
        session.turns[0].items[1],
        TurnItem::OtherTool {
            name: "Ran cargo test".into()
        }
    );
    assert_eq!(session.turns[0].status, TurnStatus::Running);
    assert_eq!(
        session.turns[0].usage,
        Some(TokenUsage {
            input: 100,
            cached_input: 50,
            cache_write: 0,
            output: 20,
            reasoning: 0,
        })
    );
    assert_eq!(session.model.effort, None);
    assert_eq!(session.context, None);
    assert_eq!(session.git, None);
}

#[test]
fn cursor_store_maps_meta() {
    let dir = Tmp::dir("cursor");
    let composer = "composer-1";
    let store = dir.path().join("myproj").join(composer);
    fs::create_dir_all(&store).unwrap();
    let db = store.join("store.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(&format!(
        "CREATE TABLE meta (key TEXT, value TEXT);
             INSERT INTO meta (key, value) VALUES ('name', '時計の修正');
             INSERT INTO meta (key, value) VALUES ('lastUsedModel', 'gpt-5');
             INSERT INTO meta (key, value) VALUES ('createdAt', '{T0}');"
    ))
    .unwrap();
    drop(conn);

    let agent = parsers::scan_cursor_store(&db, "cursor", (T0 + 50) as u128, (T0 + 90_000) as u128)
        .expect("cursor");
    let session = from_agent(&agent);
    assert_eq!(session.agent, AgentKind::Cursor);
    assert_eq!(session.title.as_deref(), Some("時計の修正"));
    assert_eq!(session.model.model.as_deref(), Some("gpt-5"));
    assert_eq!(session.id, SessionId(composer.into()));
    assert_eq!(session.started_at, Some(T0));
    assert_eq!(session.cwd, None);
    // meta に本文は無い。idle なので空の完了 turn が一つ残る。
    assert_eq!(session.turns.len(), 1);
    assert!(session.turns[0].items.is_empty());
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    assert_eq!(session.turns[0].started_at, Some(T0));
    assert_eq!(session.turns[0].completed_at, None);
    assert_eq!(session.turns[0].usage, None);
}

#[test]
fn sai_done_maps_to_completed() {
    let file = Tmp::file("sai");
    fs::write(
        file.path(),
        r#"{"id":"20260917-abc123","status":"completed","task":"認証まわりを直して","cwd":"/work/repo","pid":1,"model":"gpt-5","createdAt":"2026-09-17T10:00:00Z","updatedAt":"2026-09-17T10:05:00Z","result":"直しました"}"#,
    )
    .unwrap();
    let agent = parsers::parse_sai_run(file.path(), T0 as u128, (T0 + 60_000) as u128).expect("sai");
    let session = from_agent(&agent);
    assert_eq!(session.agent, AgentKind::Other("sai".into()));
    assert_eq!(session.id, SessionId("/work/repo:20260917-abc123".into()));
    assert_eq!(session.title.as_deref(), Some("認証まわりを直して"));
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/work/repo")));
    assert_eq!(session.model.model.as_deref(), Some("gpt-5"));
    assert_eq!(session.turns.len(), 1);
    assert_eq!(
        session.turns[0].items,
        [
            TurnItem::UserMessage {
                text: "認証まわりを直して".into()
            },
            TurnItem::AssistantMessage {
                text: "直しました".into()
            },
        ]
    );
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    assert_eq!(session.turns[0].started_at, Some(1_789_639_200_000));
    assert_eq!(session.turns[0].completed_at, Some(1_789_639_500_000));
    assert_eq!(session.git, None);
    assert_eq!(session.context, None);
}

#[test]
fn sai_failed_and_cancelled_status() {
    let failed = Tmp::file("sai-failed");
    fs::write(
        failed.path(),
        r#"{"id":"fail-1","status":"failed","task":"直して","cwd":"/tmp/proj","model":"gpt-5","createdAt":"2026-09-17T10:00:00Z","updatedAt":"2026-09-17T10:05:00Z","error":"API Error: rate limit reached"}"#,
    )
    .unwrap();
    let agent = parsers::parse_sai_run(failed.path(), T0 as u128, (T0 + 60_000) as u128).expect("sai");
    assert_eq!(agent.status, "error");
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 1);
    assert_eq!(
        session.turns[0].status,
        TurnStatus::Failed(ErrorClass::UsageLimit)
    );
    assert!(session.turns[0].items.contains(&TurnItem::Error {
        class: ErrorClass::UsageLimit,
        message: "API Error: rate limit reached".into(),
    }));

    let cancelled = Tmp::file("sai-cancel");
    fs::write(
        cancelled.path(),
        r#"{"id":"cancel-1","status":"cancelled","task":"直して","cwd":"/tmp/proj","model":"gpt-5","createdAt":"2026-09-17T10:00:00Z","updatedAt":"2026-09-17T10:05:00Z","result":"途中"}"#,
    )
    .unwrap();
    let agent = parsers::parse_sai_run(cancelled.path(), T0 as u128, (T0 + 60_000) as u128).expect("sai");
    assert_eq!(agent.status, "interrupted");
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].status, TurnStatus::Interrupted);
}

#[test]
fn codex_native_turn_boundaries() {
    let now = (T0 + 86_400_000) as u128;
    let agent = parse(
        "codex-turns",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-turns","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001,"turn_id":"t1"}}
{"timestamp":1700000001500,"type":"event_msg","payload":{"type":"user_message","message":"add a line"}}
{"timestamp":1700000001800,"type":"event_msg","payload":{"type":"agent_message","message":"first"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"add another"}}
{"timestamp":1700000002500,"type":"event_msg","payload":{"type":"agent_message","message":"second"}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"task_complete","started_at":1700000001,"completed_at":1700000003,"turn_id":"t1"}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000004,"turn_id":"t2"}}
{"timestamp":1700000004500,"type":"event_msg","payload":{"type":"user_message","message":"stop here"}}
{"timestamp":1700000005000,"type":"event_msg","payload":{"type":"turn_aborted","turn_id":"t2","reason":"interrupted"}}
{"timestamp":1700000006000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000006,"turn_id":"t3"}}
{"timestamp":1700000006500,"type":"event_msg","payload":{"type":"user_message","message":"keep going"}}
"#,
        now,
    );
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 3);
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    assert_eq!(session.turns[0].started_at, Some(1_700_000_001_000));
    assert_eq!(session.turns[0].completed_at, Some(1_700_000_003_000));
    assert_eq!(
        roles(&session.turns[0].items),
        ["user", "assistant", "user", "assistant"]
    );
    assert_eq!(session.turns[1].status, TurnStatus::Interrupted);
    assert_eq!(session.turns[1].started_at, Some(1_700_000_004_000));
    assert_eq!(session.turns[1].completed_at, Some(1_700_000_005_000));
    assert_eq!(
        session.turns[1].items,
        [TurnItem::UserMessage {
            text: "stop here".into()
        }]
    );
    assert_eq!(session.turns[2].status, TurnStatus::Interrupted);
    assert_eq!(session.turns[2].started_at, Some(1_700_000_006_000));
    assert_eq!(session.turns[2].completed_at, None);
    assert_eq!(agent.status, "idle");

    let waiting = parse(
        "codex-wait",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-wait","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001}}
{"timestamp":1700000001500,"type":"event_msg","payload":{"type":"user_message","message":"run it"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"exec_approval_request","command":"cargo test"}}
"#,
        now,
    );
    let waiting = from_agent(&waiting);
    assert_eq!(waiting.turns.len(), 1);
    assert_eq!(waiting.turns[0].status, TurnStatus::WaitingApproval);
    assert_eq!(waiting.turns[0].completed_at, None);
    assert_eq!(waiting.pending_approvals[0].kind, ApprovalKind::Command);
}

#[test]
fn codex_turn_context_effort() {
    let now = (T0 + 2_000) as u128;
    let cases = [
        ("minimal", ReasoningEffort::Minimal),
        ("low", ReasoningEffort::Low),
        ("medium", ReasoningEffort::Medium),
        ("high", ReasoningEffort::High),
        ("xhigh", ReasoningEffort::XHigh),
        ("HIGH", ReasoningEffort::High),
        ("turbo", ReasoningEffort::Other("turbo".into())),
    ];
    for (word, expect) in cases {
        let body = format!(
            r#"{{"timestamp":1700000000000,"type":"session_meta","payload":{{"id":"sess-effort","cwd":"/tmp/proj"}}}}
{{"timestamp":1700000001000,"type":"turn_context","payload":{{"effort":"{word}","model":"gpt-5.4"}}}}
{{"timestamp":1700000002000,"type":"event_msg","payload":{{"type":"user_message","message":"hello"}}}}
"#
        );
        let agent = parse(&format!("effort-{word}"), "codex", &body, now);
        let session = from_agent(&agent);
        assert_eq!(session.model.effort, Some(expect), "{word}");
        assert_eq!(session.model.model.as_deref(), Some("gpt-5.4"), "{word}");
    }

    let nested = parse(
        "effort-nested",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-effort","cwd":"/tmp/proj"}}
{"timestamp":1700000001000,"type":"turn_context","payload":{"model":"gpt-5.4","collaboration_mode":{"settings":{"reasoning_effort":"xhigh"}}}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"hello"}}
"#,
        now,
    );
    assert_eq!(from_agent(&nested).model.effort, Some(ReasoningEffort::XHigh));

    let field = parse(
        "effort-field",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-effort","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"turn_context","payload":{"reasoning_effort":"low"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"hello"}}
"#,
        now,
    );
    assert_eq!(from_agent(&field).model.effort, Some(ReasoningEffort::Low));

    let prefer = parse(
        "effort-prefer",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-effort","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"turn_context","payload":{"effort":"minimal","collaboration_mode":{"settings":{"reasoning_effort":"high"}}}}
{"timestamp":1700000001500,"type":"turn_context","payload":{"effort":"high"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"hello"}}
"#,
        now,
    );
    let session = from_agent(&prefer);
    assert_eq!(session.model.effort, Some(ReasoningEffort::High));
    let raw = serde_json::to_string(&prefer).unwrap();
    assert!(!raw.contains("saw_window"));
    assert!(!raw.contains("context_max"));
}

#[test]
fn codex_context_window_uses_last_total_tokens() {
    let now = (T0 + 5_000) as u128;
    let agent = parse(
        "codex-window",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-window","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"hello"}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":200000,"last_token_usage":{"input_tokens":100,"cached_input_tokens":10,"cache_write_input_tokens":3,"output_tokens":8,"reasoning_output_tokens":2,"total_tokens":110},"total_token_usage":{"input_tokens":100,"cached_input_tokens":10,"output_tokens":8,"reasoning_output_tokens":2,"total_tokens":110}}}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000004000}}
"#,
        now,
    );
    let session = from_agent(&agent);
    assert_eq!(
        session.context,
        Some(ContextWindow {
            used: 110,
            max: Some(200_000),
            auto_compact_threshold: None,
        })
    );
    assert_eq!(
        session.usage,
        TokenUsage {
            input: 100,
            cached_input: 10,
            cache_write: 0,
            output: 8,
            reasoning: 2,
        }
    );

    let input_only = parse(
        "codex-window-input",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-window","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":8000,"last_token_usage":{"input_tokens":42,"output_tokens":1}}}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000004000}}
"#,
        now,
    );
    assert_eq!(
        from_agent(&input_only).context,
        Some(ContextWindow {
            used: 42,
            max: Some(8_000),
            auto_compact_threshold: None,
        })
    );
}

#[test]
fn codex_turn_usage_sums_last_token_usage() {
    let now = (T0 + 9_000) as u128;
    let agent = parse(
        "codex-usage",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-usage","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"first"}}
{"timestamp":1700000002500,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":10,"cached_input_tokens":4,"cache_write_input_tokens":2,"output_tokens":1,"reasoning_output_tokens":3,"total_tokens":14},"total_token_usage":{"input_tokens":999,"cached_input_tokens":1,"output_tokens":2,"reasoning_output_tokens":3,"total_tokens":1004}}}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":5,"cached_input_tokens":0,"cache_write_input_tokens":1,"output_tokens":2,"reasoning_output_tokens":0,"total_tokens":7},"total_token_usage":{"input_tokens":999,"cached_input_tokens":1,"output_tokens":2,"reasoning_output_tokens":3,"total_tokens":1004}}}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000004000}}
{"timestamp":1700000005000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000005000}}
{"timestamp":1700000006000,"type":"event_msg","payload":{"type":"user_message","message":"second"}}
{"timestamp":1700000007000,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":7,"cached_input_tokens":1,"cache_write_input_tokens":0,"output_tokens":1,"reasoning_output_tokens":0,"total_tokens":8},"total_token_usage":{"input_tokens":999,"cached_input_tokens":1,"output_tokens":2,"reasoning_output_tokens":3,"total_tokens":1004}}}}
{"timestamp":1700000008000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000008000}}
"#,
        now,
    );
    let session = from_agent(&agent);
    assert_eq!(
        session.usage,
        TokenUsage {
            input: 999,
            cached_input: 1,
            cache_write: 0,
            output: 2,
            reasoning: 3,
        }
    );
    assert_eq!(session.turns.len(), 2);
    assert_eq!(
        session.turns[0].usage,
        Some(TokenUsage {
            input: 15,
            cached_input: 4,
            cache_write: 3,
            output: 3,
            reasoning: 3,
        })
    );
    assert_eq!(
        session.turns[1].usage,
        Some(TokenUsage {
            input: 7,
            cached_input: 1,
            cache_write: 0,
            output: 1,
            reasoning: 0,
        })
    );
}

#[test]
fn codex_errors_fail_the_turn() {
    let now = (T0 + 20_000) as u128;
    let agent = parse(
        "codex-errors",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-err","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000001500,"type":"event_msg","payload":{"type":"user_message","message":"hello"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"error","message":"rate limit exceeded"}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000003000}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000004000}}
{"timestamp":1700000004500,"type":"event_msg","payload":{"type":"user_message","message":"again"}}
{"timestamp":1700000005000,"type":"event_msg","payload":{"type":"stream_error","message":"upstream closed"}}
{"timestamp":1700000006000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000006000}}
{"timestamp":1700000007000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000007000}}
{"timestamp":1700000007500,"type":"event_msg","payload":{"type":"user_message","message":"third"}}
{"timestamp":1700000008000,"type":"event_msg","payload":{"type":"error"}}
{"timestamp":1700000009000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000009000}}
{"timestamp":1700000010000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000010000}}
{"timestamp":1700000010500,"type":"event_msg","payload":{"type":"user_message","message":"fourth"}}
{"timestamp":1700000011000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000011000,"error":{"message":"usage limit reached","codex_error_info":"other"}}}
"#,
        now,
    );
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 4);
    assert_eq!(session.turns[0].status, TurnStatus::Failed(ErrorClass::UsageLimit));
    assert_eq!(
        session.turns[0].items.last(),
        Some(&TurnItem::Error {
            class: ErrorClass::UsageLimit,
            message: "rate limit exceeded".into(),
        })
    );
    assert_eq!(session.turns[0].completed_at, Some(1_700_000_003_000));
    assert_eq!(session.turns[1].status, TurnStatus::Failed(ErrorClass::Provider));
    assert_eq!(
        session.turns[1].items.last(),
        Some(&TurnItem::Error {
            class: ErrorClass::Provider,
            message: "upstream closed".into(),
        })
    );
    assert_eq!(session.turns[2].status, TurnStatus::Failed(ErrorClass::Unknown));
    assert_eq!(
        session.turns[2].items.last(),
        Some(&TurnItem::Error {
            class: ErrorClass::Unknown,
            message: String::new(),
        })
    );
    assert_eq!(session.turns[3].status, TurnStatus::Failed(ErrorClass::UsageLimit));
    assert_eq!(
        session.turns[3].items.last(),
        Some(&TurnItem::Error {
            class: ErrorClass::UsageLimit,
            message: "usage limit reached".into(),
        })
    );
}

#[test]
fn codex_shell_and_exec_commands() {
    let now = (T0 + 8_000) as u128;
    let big = "x".repeat(3000);
    let body = format!(
        r#"{{"timestamp":1700000000000,"type":"session_meta","payload":{{"id":"sess-cmd","cwd":"/tmp/proj","model":"gpt-5.4"}}}}
{{"timestamp":1700000001000,"type":"event_msg","payload":{{"type":"task_started","started_at":1700000001000}}}}
{{"timestamp":1700000001500,"type":"event_msg","payload":{{"type":"user_message","message":"run it"}}}}
{{"timestamp":1700000002000,"type":"response_item","payload":{{"type":"function_call","name":"shell","call_id":"c1","arguments":"{{\"command\":\"echo hello\"}}"}}}}
{{"timestamp":1700000002500,"type":"event_msg","payload":{{"type":"exec_command_end","call_id":"c1","exit_code":0,"aggregated_output":"hello\n"}}}}
{{"timestamp":1700000003000,"type":"response_item","payload":{{"type":"function_call","name":"exec_command","call_id":"c2","arguments":{{"command":["cargo","test","--","--lib"]}}}}}}
{{"timestamp":1700000003500,"type":"response_item","payload":{{"type":"function_call","name":"shell","call_id":"c3","arguments":"{{\"command\":\"echo big\"}}"}}}}
{{"timestamp":1700000004000,"type":"event_msg","payload":{{"type":"exec_command_end","call_id":"c3","exit_code":1,"aggregated_output":"{big}"}}}}
{{"timestamp":1700000005000,"type":"event_msg","payload":{{"type":"task_complete","completed_at":1700000005000}}}}
"#
    );
    let session = from_agent(&parse("codex-cmd", "codex", &body, now));
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    let commands: Vec<_> = session.turns[0]
        .items
        .iter()
        .filter_map(|item| match item {
            TurnItem::Command {
                command,
                exit_code,
                output, .. } => Some((command.as_str(), *exit_code, output.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(commands.len(), 3);
    assert_eq!(commands[0].0, "echo hello");
    assert_eq!(commands[0].1, Some(0));
    assert_eq!(commands[0].2.as_deref(), Some("hello\n"));
    assert_eq!(commands[1].0, "cargo test -- --lib");
    assert_eq!(commands[1].1, None);
    assert_eq!(commands[1].2, None);
    assert_eq!(commands[2].0, "echo big");
    assert_eq!(commands[2].1, Some(1));
    let output = commands[2].2.as_ref().unwrap();
    assert_eq!(output.chars().count(), 2048);
    assert!(output.starts_with('x'));
    assert!(output.ends_with('…'));
}

#[test]
fn codex_file_changes_from_patch() {
    let now = (T0 + 8_000) as u128;
    let agent = parse(
        "codex-patch",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-patch","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000001500,"type":"event_msg","payload":{"type":"user_message","message":"edit files"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"patch_apply_begin","call_id":"p1","changes":{"/tmp/proj/a.txt":{"type":"update"}}}}
{"timestamp":1700000002500,"type":"event_msg","payload":{"type":"patch_apply_end","call_id":"p1","changes":{"/tmp/proj/a.txt":{"type":"update","unified_diff":"@@ -1 +1 @@\n-old\n+new\n"},"/tmp/proj/b.txt":{"type":"add","content":"one\ntwo\n"},"/tmp/proj/c.txt":{"type":"delete","content":"gone\n"},"/tmp/proj/d.txt":{"type":"update"}}}}
{"timestamp":1700000003000,"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"p2","input":"*** Begin Patch\n*** Update File: /tmp/proj/e.txt\n@@\n-a\n+b\n+c\n*** Add File: /tmp/proj/f.txt\n+hello\n*** End Patch\n"}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000004000}}
"#,
        now,
    );
    let session = from_agent(&agent);
    let files: Vec<_> = session.turns[0]
        .items
        .iter()
        .filter_map(|item| match item {
            TurnItem::FileChange {
                path,
                additions,
                deletions,
            } => Some((path.as_path(), *additions, *deletions)),
            _ => None,
        })
        .collect();
    assert_eq!(
        files,
        [
            (Path::new("/tmp/proj/a.txt"), Some(1), Some(1)),
            (Path::new("/tmp/proj/b.txt"), Some(2), Some(0)),
            (Path::new("/tmp/proj/c.txt"), Some(0), Some(1)),
            (Path::new("/tmp/proj/d.txt"), None, None),
            (Path::new("/tmp/proj/e.txt"), Some(2), Some(1)),
            (Path::new("/tmp/proj/f.txt"), Some(1), Some(0)),
        ]
    );
}

#[test]
fn codex_update_plan_steps() {
    let now = (T0 + 4_000) as u128;
    let agent = parse(
        "codex-plan",
        "codex",
        r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-plan","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000001500,"type":"event_msg","payload":{"type":"user_message","message":"plan it"}}
{"timestamp":1700000002000,"type":"response_item","payload":{"type":"function_call","name":"update_plan","call_id":"plan-1","arguments":"{\"plan\":[{\"step\":\"read the file\",\"status\":\"completed\"},{\"step\":\"edit it\",\"status\":\"in_progress\"},{\"step\":\"check\",\"status\":\"blocked\"}]}"}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000003000}}
"#,
        now,
    );
    let session = from_agent(&agent);
    assert_eq!(
        session.turns[0].items.iter().find(|item| matches!(item, TurnItem::Plan { .. })),
        Some(&TurnItem::Plan {
            steps: vec![
                PlanStep {
                    text: "read the file".into(),
                    status: PlanStepStatus::Completed,
                },
                PlanStep {
                    text: "edit it".into(),
                    status: PlanStepStatus::InProgress,
                },
                PlanStep {
                    text: "check".into(),
                    status: PlanStepStatus::Pending,
                },
            ],
        })
    );
}
