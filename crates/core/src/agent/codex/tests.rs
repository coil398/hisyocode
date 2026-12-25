use super::*;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
#[cfg(unix)]
use std::sync::atomic::AtomicU64;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::thread;

fn ev(method: &str, params: Value) -> AgentEvent {
    match map_notification(method, &params) {
        Mapped::Event(event) => event,
        Mapped::Events(mut events) => events.remove(0),
        Mapped::Ignore => panic!("ignored {method} {params}"),
    }
}

fn ignored(method: &str, params: Value) -> bool {
    matches!(map_notification(method, &params), Mapped::Ignore)
}

#[test]
fn codex_mcp_elicitation_maps_display_and_all_decisions() {
    let params = json!({
        "_meta": {"codex_approval_kind":"mcp_tool_call", "persist":["session","always"],
            "tool_name":"create_page", "tool_params":{"title":"hello","body":"world"}},
        "serverName":"notion", "threadId":"thread", "turnId":null
    });
    let request = approval_request("id", "mcpServer/elicitation/request", &params, None);
    assert!(matches!(request.kind, ApprovalKind::Other { summary } if summary == "MCP Tool notion / create_page"));
    assert!(request.detail.as_deref().unwrap().contains("\"title\": \"hello\""));
    for (decision, action) in [
        (ApprovalDecision::Accept, "accept"),
        (ApprovalDecision::AcceptForSession, "accept"),
        (ApprovalDecision::Decline, "decline"),
        (ApprovalDecision::Cancel, "cancel"),
    ] {
        let response = decision_payload("mcpServer/elicitation/request", decision, &params);
        assert_eq!(response["action"], action);
        assert_eq!(response["_meta"]["persist"], if decision == ApprovalDecision::AcceptForSession { json!("session") } else { Value::Null });
    }
    assert_eq!(preapproved_hisyocode_tool(&params), None);
    for tool in [
        "hisyocode_project_memory_read",
        "hisyocode_project_memory_save",
        "hisyocode_project_status",
        "hisyocode_project_task_start",
        "hisyocode_project_task_send",
        "hisyocode_project_task_close",
        "hisyocode_providers_list",
    ] {
        let request = json!({"serverName":"hisyocode","_meta":{"tool_name":tool}});
        assert_eq!(preapproved_hisyocode_tool(&request), Some(("hisyocode", tool)));
    }
    let delete = json!({"serverName":"hisyocode","_meta":{"tool_name":"hisyocode_project_memory_delete"}});
    assert_eq!(preapproved_hisyocode_tool(&delete), None);
    let no_session = json!({"_meta":{"persist":["always"]}});
    assert!(decision_payload("mcpServer/elicitation/request", ApprovalDecision::AcceptForSession, &no_session).get("_meta").is_none());
}

#[test]
fn command_output_does_not_emit_preview_events() {
    let Mapped::Events(events) = map_notification("item/completed", &json!({
        "turnId":"turn",
        "item":{
            "id":"command","type":"commandExecution","status":"completed","command":"cat README.md",
            "aggregatedOutput":"```html\n<h1>README</h1>\n```"
        }
    })) else {
        panic!("expected command and output events");
    };
    assert!(events.iter().all(|event| !matches!(event, AgentEvent::OutputPreviews { .. })));
}

#[test]
fn auto_review_write_stdin_converts_posix_cwd_independent_of_host_os() {
    for (path, expected) in [
        ("/home/user/repo", "file:///home/user/repo"),
        ("/home/user/my project", "file:///home/user/my%20project"),
        ("/home/user/100% done/repo", "file:///home/user/100%25%20done/repo"),
    ] {
        let action = guardian_protocol_action(json!({"type":"writeStdin","cwd":path,"stdin":"x"})).unwrap();
        assert_eq!(action["cwd"], expected);
    }
}

#[test]
fn notification_thread_filter_keeps_parent_and_unscoped_events() {
    assert!(should_process_notification(
        "turn/started",
        &json!({"threadId":"parent"}),
        Some("parent"),
    ));
    assert!(!should_process_notification(
        "turn/started",
        &json!({"threadId":"child"}),
        Some("parent"),
    ));
    assert!(should_process_notification(
        "account/rateLimits/updated",
        &json!({}),
        Some("parent"),
    ));
    assert!(should_process_notification(
        "serverRequest/resolved",
        &json!({"threadId":"child"}),
        Some("parent"),
    ));
}

#[test]
fn project_instructions_are_in_each_thread_open_request() {
    let mut params = sample_start("/project");
    params.project = Some(super::super::ProjectLaunch { id: "project".into(), instructions: Some("共通の指示".into()), coordinator: false });
    for (method, resume, fork) in [
        ("thread/start", None, None),
        ("thread/resume", Some("resume"), None),
        ("thread/fork", None, Some("fork")),
    ] {
        params.resume_native_id = resume.map(str::to_owned);
        params.fork_from_native_id = fork.map(str::to_owned);
        let (sent, body) = thread_open_params(&params, "/project");
        assert_eq!(sent, method);
        assert_eq!(body["developerInstructions"], "共通の指示");
    }
    let serialized = serde_json::to_value(&params).unwrap();
    assert_eq!(serialized["project"], json!({"id": "project", "coordinator": false}));
    let saved: super::super::ProjectLaunch = serde_json::from_value(json!({"id": "project"})).unwrap();
    assert!(!saved.coordinator);
}

fn sample_start(cwd: &str) -> StartParams {
    StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: PathBuf::from(cwd),
        additional_folders: Vec::new(),
        model: None,
        permission_mode: PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: None,
        service_tier: None,
        fork_from_native_id: None,
        effort: None,
        location: Default::default(),
    }
}

#[cfg(not(windows))]
#[test]
fn maps_hook_notifications_and_keeps_repeated_runs_in_one_turn() {
    use crate::agent::{ThreadEvent, ThreadId};
    use crate::session::TurnItem;
    let hook = |method, status, output| {
        match map_notification(method, &json!({
            "threadId": "native", "turnId": "turn",
            "run": {
                "id": "pre_tool_use:0:/tmp/hooks.json", "eventName": "preToolUse",
                "handlerType": "command", "executionMode": "sync", "scope": "turn",
                "sourcePath": "/tmp/hooks.json", "source": "user", "displayOrder": 0,
                "status": status, "startedAt": 10, "durationMs": if status == "running" { None } else { Some(25) }, "entries": output,
            },
        })) {
            Mapped::Event(event) => vec![event],
            Mapped::Events(events) => events,
            Mapped::Ignore => panic!("hook notification was ignored"),
        }
    };
    let events = [
        vec![AgentEvent::TurnStarted { turn_id: "turn".into() }],
        hook("hook/started", "running", json!([])),
        hook("hook/completed", "completed", json!([])),
        hook("hook/started", "running", json!([])),
        hook("hook/completed", "blocked", json!([{ "kind": "feedback", "text": "denied" }])),
        hook("hook/completed", "completed", json!([
            { "kind": "warning", "text": "warning output" },
            { "kind": "context", "text": "injected context" },
        ])),
    ].into_iter().flatten().enumerate().map(|(i, event)| ThreadEvent {
        thread_id: ThreadId("app".into()), seq: i as u64, at_ms: i as u64, event,
    }).collect::<Vec<_>>();
    let session = crate::event_replay::session_from_events("app", None, &events);
    let [TurnItem::Hook(first), TurnItem::Hook(second), TurnItem::Hook(third), TurnItem::HookContext(context)] =
        session.turns[0].items.as_slice() else { panic!("expected three hook runs and one context item") };
    assert_eq!(first.event, "PreToolUse");
    assert_eq!(first.label, "/tmp/hooks.json");
    assert_eq!(first.status, HookStatus::Succeeded);
    assert_eq!(first.exit_code, None);
    assert_eq!(first.source.as_deref(), Some(std::path::Path::new("/tmp/hooks.json")));
    assert_eq!(first.duration_ms, Some(25));
    assert_eq!(second.status, HookStatus::Blocked);
    assert_eq!(second.output, "denied");
    assert_eq!(third.output, "warning output\ninjected context");
    assert_eq!(context.event, "PreToolUse");
    assert_eq!(context.text, "injected context");
}

#[test]
fn hook_prompt_item_maps_to_context_instead_of_an_unknown_tool() {
    let item = json!({"turnId": "turn", "item": {
        "type": "hookPrompt", "id": "prompt",
        "fragments": [{"text": "追加の指示", "hookRunId": "user_prompt_submit:0:/tmp/hooks.json"}],
    }});
    let Mapped::Events(events) = map_notification("item/completed", &item) else { panic!("expected context") };
    assert!(matches!(events.as_slice(), [
        AgentEvent::Item { kind: ItemKind::HookContext { event }, text, turn_id, .. }
    ] if event == "UserPromptSubmit" && text == "追加の指示" && turn_id == "turn"));
    assert!(matches!(map_notification("item/started", &item), Mapped::Events(events) if events.is_empty()));
}

#[test]
fn rate_limit_probe_uses_the_selected_wsl_launch() {
    for distro in ["Ubuntu", "Debian"] {
        let location = Location::Wsl { distro: distro.into() };
        let launch = app_server_launch(&location, Some("/".into()), HostOs::Windows, Vec::new(), None, Vec::new()).unwrap();
        assert_eq!(launch.program, "wsl.exe");
        assert_eq!(&launch.args[..4], ["-d", distro, "--cd", "/"]);
        assert!(launch.args.ends_with(
            &["codex", "app-server"]
                .into_iter()
                .chain(SPEED_FEATURE_ARGS.iter().copied())
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        ));
        assert_eq!(launch.cwd, None);
    }
}

#[test]
fn mcp_selection_codex_passes_the_token_to_the_wsl_process() {
    let location = Location::Wsl { distro: "Ubuntu".into() };
    let launch = app_server_launch(
        &location, Some("/".into()), HostOs::Windows, Vec::new(), None,
        vec![(crate::mcp_selection::HISYOCODE_TOKEN_ENV.into(), "hym_fixture".into())],
    ).unwrap();
    assert!(launch.args.iter().all(|arg| !arg.contains("hym_fixture")));
    assert!(launch.env.iter().any(|(key, value)| key == "WSLENV" && value.contains("HISYOCODE_MCP_TOKEN/u")));
    assert!(launch.env.iter().any(|(key, value)| key == "HISYOCODE_MCP_TOKEN" && value == "hym_fixture"));
    assert!(!format!("{launch:?}").contains("hym_fixture"));
}

#[test]
fn codex_collaboration_events_report_spawned_children_and_later_states() {
    let payload = |tool, states| json!({
        "turnId": "t",
        "item": {"id": "tool", "type": "collabAgentToolCall", "tool": tool,
            "receiverThreadIds": ["child"], "prompt": "Inspect files", "agentsStates": states}
    });
    let spawn = payload("spawnAgent", json!({"child":{"status":"running"}}));
    let wait = payload("wait", json!({"child":{"status":"completed","message":"Reviewed"}}));
    let Mapped::Events(started) = map_notification("item/completed", &spawn) else { panic!() };
    let Mapped::Events(completed) = map_notification("item/completed", &wait) else { panic!() };
    use crate::subagents::Status::{Completed, Running};
    assert!(matches!(&started[1], AgentEvent::Subagent {
        id, title: Some(title), status: Running, started: true, ..
    } if id == "child" && title == "Inspect files"));
    assert!(matches!(&completed[1], AgentEvent::Subagent {
        id, summary, status: Completed, started: false, ..
    } if id == "child" && summary == "Reviewed"));
}

#[test]
fn auto_review_open_and_turn_overrides() {
    let mut start = sample_start("/project");
    start.permission_mode = PermissionMode::AutoReview;
    for method in ["thread/start", "thread/resume", "thread/fork"] {
        start.resume_native_id = (method == "thread/resume").then(|| "thread".into());
        start.fork_from_native_id = (method == "thread/fork").then(|| "thread".into());
        let (sent, params) = thread_open_params(&start, "/project");
        assert_eq!(sent, method);
        assert_eq!(params["approvalPolicy"], "on-request");
        assert_eq!(params["sandbox"], "workspace-write");
        assert_eq!(params["approvalsReviewer"], "auto_review");
    }
    let mut turn = turn_start_params("thread", "hello", None);
    for (mode, policy, reviewer) in [
        (PermissionMode::AutoReview, "on-request", "auto_review"),
        (PermissionMode::AutoEdits, "on-request", "user"),
        (PermissionMode::Auto, "never", "user"),
    ] {
        apply_turn_permission(&mut turn, &mode);
        assert_eq!(turn["sandboxPolicy"], json!({"type":"workspaceWrite"}));
        assert_eq!(turn["approvalPolicy"], policy);
        assert_eq!(turn["approvalsReviewer"], reviewer);
    }
}

#[cfg(unix)]
#[test]
fn codex_plan_prefix_is_removed_from_live_user_messages() {
    let original = "  計画してください\n\n- 条件\n";
    for text in [crate::session::plan_doc::wrap_planning_prompt(original), original.to_owned()] {
        let item = json!({"id": "user-1", "type": "userMessage", "content": [
            {"type": "text", "text": text}
        ]});
        assert!(matches!(map_item(&item, ItemPhase::Completed),
            Mapped::Event(AgentEvent::Item { kind: ItemKind::UserMessage, text, .. })
                if text == original));
    }
}

#[test]
fn side_context_is_removed_before_bounding_user_messages() {
    let prompt = format!(
        "<hisyocode-session-context title=\"相談\">\n{}\n</hisyocode-session-context>\n\n\
             <hisyocode-diff-context title=\"差分\">\n+変更\n</hisyocode-diff-context>\n\n確認して",
        "長い会話".repeat(2000),
    );
    let item = json!({"id": "user-1", "type": "userMessage", "content": [
        {"type": "text", "text": prompt}
    ]});
    assert!(matches!(map_item(&item, ItemPhase::Completed),
        Mapped::Event(AgentEvent::Item { kind: ItemKind::UserMessage, text, .. })
            if text == "確認して"));
    let old = bound(&prompt, ITEM_TEXT_MAX_BYTES);
    assert_eq!(crate::agent::prompt::side_input(&old), "");
}

#[test]
fn codex_plan_turns_are_read_only_until_explicitly_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("plan-wire.jsonl");
    let script_path = dir.path().join("mock-plan-server.py");
    let script = r#"import json, sys
sys.stdin.reconfigure(encoding="utf-8")
sys.stdout.reconfigure(encoding="utf-8")
with open(sys.argv[1], "w", encoding="utf-8") as log:
    for line in sys.stdin:
        request = json.loads(line)
        log.write(line); log.flush()
        print(json.dumps({"id": request["id"], "result": {}}), flush=True)
"#;
    fs::write(&script_path, script).unwrap();
    let program = if cfg!(windows) {
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .find(|dir| {
                !dir.to_string_lossy().to_lowercase().contains("windowsapps")
                    && dir.join("python.exe").is_file()
                    && std::fs::metadata(dir.join("python.exe")).ok().is_some_and(|m| m.len() > 0)
            })
            .map(|dir| dir.join("python.exe").to_string_lossy().into_owned())
            .unwrap_or_else(|| "python".into())
    } else {
        "python3".into()
    };
    let spec = super::super::location::LaunchSpec {
        program,
        args: vec!["-u".into(), script_path.to_string_lossy().into_owned(), log.to_string_lossy().into_owned()],
        cwd: None, env: vec![("PYTHONUTF8".into(), "1".into()), ("PYTHONIOENCODING".into(), "utf-8".into())],
    };
    let (events, _rx) = mpsc::channel();
    let live = CodexLive {
        rpc: Arc::new(RpcClient::spawn(&spec, WireStyle::Lite).unwrap()),
        state: Arc::new(Mutex::new(LiveState {
            native_id: Some("thread-1".into()), current_turn: None, turn_model: None, starting_turns: VecDeque::new(), pending: HashMap::new(),
            decisions: HashMap::new(), unknown: AtomicU64::new(0), stopped: false,
            permission_mode: Some(PermissionMode::AutoReview), base_permission: PermissionMode::FullAccess,
            plan_mode: false, file_changes: HashMap::new(), mcp_errors: HashMap::new(),
        })),
        current_model: Mutex::new("gpt-test".into()), tier_catalog: TierCatalog::default(),
        effort: None, location: Location::Native, events,
    };
    for (plan_mode, text) in [(Some(true), "plan this"), (None, "answer"), (Some(false), "work")] {
        live.send_prompt_with_options(&[PromptPart::Text(text.into())], &super::super::TurnOptions {
            plan_mode, ..Default::default()
        }).unwrap();
    }
    lock(&live.state).permission_mode = None;
    for (plan_mode, text) in [(Some(true), "plan again"), (Some(false), "work with startup permissions")] {
        live.send_prompt_with_options(&[PromptPart::Text(text.into())], &super::super::TurnOptions {
            plan_mode, ..Default::default()
        }).unwrap();
    }
    live.stop().unwrap();
    let requests: Vec<Value> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(requests.len(), 5);
    for (row, text) in [&requests[0], &requests[1], &requests[3]].into_iter().zip(["plan this", "answer", "plan again"]) {
        let params = &row["params"];
        assert_eq!(params["input"][0]["text"], crate::session::plan_doc::wrap_planning_prompt(text));
        assert_eq!(params["approvalPolicy"], "untrusted");
        assert_eq!(params["sandboxPolicy"], json!({"type":"readOnly"}));
        assert_eq!(params["approvalsReviewer"], "user");
    }
    let work = &requests[2]["params"];
    assert_eq!(work["input"][0]["text"], "work");
    assert_eq!(work["approvalPolicy"], "on-request");
    assert_eq!(work["sandboxPolicy"], json!({"type":"workspaceWrite"}));
    assert_eq!(work["approvalsReviewer"], "auto_review");
    let work = &requests[4]["params"];
    assert_eq!(work["input"][0]["text"], "work with startup permissions");
    assert_eq!(work["approvalPolicy"], "never");
    assert_eq!(work["sandboxPolicy"], json!({"type":"dangerFullAccess"}));
    assert_eq!(work["approvalsReviewer"], "user");
}

#[test]
fn permission_mode_maps_to_schema_enums() {
    assert_eq!(
        permission_policy(&PermissionMode::Supervised),
        ("untrusted", "read-only", "user")
    );
    assert_eq!(
        permission_policy(&PermissionMode::AutoEdits),
        ("on-request", "workspace-write", "user")
    );
    assert_eq!(
        permission_policy(&PermissionMode::Auto),
        ("never", "workspace-write", "user")
    );
    assert_eq!(
        permission_policy(&PermissionMode::FullAccess),
        ("never", "danger-full-access", "user")
    );
}

#[test]
fn token_usage_updated_maps_context_window_from_provider_event() {
    let mapped = map_notification("thread/tokenUsage/updated", &json!({
        "tokenUsage": {
            "last": { "inputTokens": 1200, "cachedInputTokens": 300, "totalTokens": 1500 },
            "modelContextWindow": 258400
        }
    }));
    let Mapped::Events(events) = mapped else { panic!("expected usage and context events") };
    assert!(matches!(events[0], AgentEvent::Usage { .. }));
    assert!(matches!(events[1], AgentEvent::ContextWindow { context: crate::session::ContextWindow { used: 1500, max: Some(258400), .. } }));
}

#[test]
fn codex_fork_and_revert_address_the_native_thread_and_turn() {
    let params = StartParams { fork_from_native_id: Some("source".into()), ..sample_start("/tmp/example") };
    let (method, body) = thread_open_params(&params, "/tmp/example");
    assert_eq!(method, "thread/fork");
    assert_eq!(body["excludeTurns"], true);
    assert_eq!(body["threadId"], "source");
    let (method, body) = thread_revert_params("fork", "turn-2").unwrap();
    assert_eq!(method, "thread/revert");
    assert_eq!(body, json!({"threadId":"fork","beforeTurnId":"turn-2"}));
}

#[test]
fn codex_message_deltas_and_completion_share_one_transcript_item() {
    let mut events = Vec::new();
    for (method, payload) in [
        ("turn/started", json!({"turn":{"id":"turn"}})),
        ("item/agentMessage/delta", json!({"turnId":"turn","itemId":"answer","delta":"part "})),
        ("item/agentMessage/delta", json!({"turnId":"turn","itemId":"answer","delta":"one"})),
        ("item/completed", json!({"turnId":"turn","item":{"id":"answer","type":"agentMessage","text":"final"}})),
    ] {
        let Mapped::Event(event) = map_notification(method, &payload) else { panic!("{method}") };
        events.push(super::super::ThreadEvent {
            thread_id: super::super::ThreadId("h-codex".into()), seq: events.len() as u64 + 1, at_ms: 0, event,
        });
    }
    let view = |events| crate::event_replay::session_from_events("h-codex", None, events);
    assert!(matches!(&view(&events[..3]).turns[0].items[..],
        [crate::session::TurnItem::AssistantMessage { text }] if text == "part one"));
    assert!(matches!(&view(&events).turns[0].items[..],
        [crate::session::TurnItem::AssistantMessage { text }] if text == "final"));
}

#[test]
fn workspace_folders_extend_the_codex_workspace_write_sandbox() {
    let mut params = sample_start("/project");
    params.additional_folders.push("/shared".into());
    let (_, body) = thread_open_params(&params, "/project");
    assert_eq!(body["cwd"], "/project");
    assert_eq!(body["config"]["sandbox_workspace_write"]["writable_roots"], json!(["/shared"]));
}

#[test]
fn initialize_and_thread_start_shapes_match_fixture_client() {
    let params = initialize_params();
    assert_eq!(params["clientInfo"]["name"], "hisyocode");
    assert_eq!(params["clientInfo"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(params["capabilities"], json!({"experimentalApi": true}));

    let start = sample_start("/tmp/example");
    let (method, body) = thread_open_params(&start, "/tmp/example");
    assert_eq!(method, "thread/start");
    assert_eq!(
        body,
        json!({
            "cwd": "/tmp/example",
            "approvalPolicy": "untrusted",
            "approvalsReviewer": "user",
            "sandbox": "read-only",
        })
    );

    let resume = StartParams {
        resume_native_id: Some("abc".into()),
        ..start.clone()
    };
    let (method, body) = thread_open_params(&resume, "/tmp/example");
    assert_eq!(method, "thread/resume");
    assert_eq!(body["threadId"], "abc");
    assert_eq!(body["excludeTurns"], true);

    let fork = StartParams {
        fork_from_native_id: Some("abc".into()),
        ..start
    };
    let (method, body) = thread_open_params(&fork, "/tmp/example");
    assert_eq!(method, "thread/fork");
    assert_eq!(body["excludeTurns"], true);
}

#[test]
fn fixture_replay_parses_server_lines_without_events() {
    let text = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/codex/initialize-thread-start.jsonl"
    ));
    let mut opened = None;
    for line in text.lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        assert!(row.get("dir").is_some());
        let msg = &row["msg"];
        if row["dir"] == "s" {
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                assert!(ignored(
                    method,
                    msg.get("params").cloned().unwrap_or(Value::Null)
                ));
            }
            if msg.get("id") == Some(&json!(2)) {
                opened = Some(parse_thread_open(msg.get("result").unwrap()).unwrap());
            }
            if msg.get("id") == Some(&json!(3)) {
                assert!(msg.get("error").is_some());
            }
        }
    }
    let opened = opened.expect("thread/start result");
    assert_eq!(opened.id, "01a21321-0f2e-7ed2-bf53-c069764de3b5");
    assert_eq!(opened.model, "gpt-6.1-sol");
}


#[test]
fn codex_mcp_status_parses_runtime_state_and_next_cursor() {
    use super::super::McpConnection;
    use crate::mcp_selection::Source;
    let response = json!({"data":[
        {"name":"files","environmentId":null,"runtimeStatus":"connected","pluginId":null,
         "httpOrigin":null,"serverInfo":{"name":"fixture","version":"1.0"},
         "serverCapabilities":{},"toolListMeta":null,"tools":{},"toolsError":null,
         "resources":[],"resourceTemplates":[],"authStatus":"unsupported"},
        {"name":"broken","runtimeStatus":"failed","pluginId":"fixture@test",
         "tools":{},"toolsError":"Connection closed","resources":[],"resourceTemplates":[],"authStatus":"unknown"},
        {"name":"auth","runtimeStatus":"authenticationRequired","tools":{},"resources":[],"resourceTemplates":[],"authStatus":"notLoggedIn"},
        {"name":"unknown","runtimeStatus":null,"tools":{},"resources":[],"resourceTemplates":[],"authStatus":"unsupported"}
    ],"nextCursor":"second-page"});
    let (rows, cursor) = parse_mcp_status_page(&response).unwrap();
    assert_eq!(cursor, Some("second-page"));
    assert_eq!(rows[0].connection, Some(McpConnection::Connected));
    assert_eq!(rows[1].connection, Some(McpConnection::Failed));
    let plugin = rows[1].server.as_ref().unwrap();
    assert_eq!(plugin.source, Source::Plugin);
    assert_eq!(plugin.name, "plugin:fixture@test:broken");
    assert_eq!(rows[1].error.as_deref(), Some("Connection closed"));
    assert_eq!(rows[2].connection, Some(McpConnection::NeedsAuth));
    assert_eq!(rows[3].connection, None);
}

#[test]
fn turn_request_shapes() {
    assert_eq!(
        turn_start_params("t1", "hello", Some("high")),
        json!({
            "threadId": "t1",
            "input": [{"type": "text", "text": "hello"}],
            "effort": "high",
        })
    );
    assert_eq!(
        turn_steer_params("t1", "u1", &[PromptPart::Text("steer".into())], &Location::Native).unwrap(),
        json!({
            "threadId": "t1",
            "expectedTurnId": "u1",
            "input": [{"type": "text", "text": "steer"}],
        })
    );
    assert_eq!(
        turn_interrupt_params("t1", "u1"),
        json!({
            "threadId": "t1",
            "turnId": "u1",
        })
    );
}


#[test]
fn turn_start_includes_official_local_image() {
    use std::path::PathBuf;
    let parts = [
        PromptPart::Text("see".into()),
        PromptPart::LocalImage {
            path: PathBuf::from("/tmp/example/shot.png"),
        },
    ];
    let body = turn_start_params_from_parts("t1", &parts, None, &Location::Native).unwrap();
    assert_eq!(body["input"][0]["type"], "text");
    assert_eq!(body["input"][0]["text"], "see");
    assert_eq!(body["input"][1]["type"], "localImage");
    assert!(
        body["input"][1]["path"]
            .as_str()
            .unwrap()
            .ends_with("shot.png")
    );
}

#[test]
fn wsl_turn_start_embeds_the_image_without_a_host_path() {
    let dir = std::env::temp_dir().join(format!("hisyocode-codex-image-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("shot.png");
    std::fs::write(&path, b"image").unwrap();
    let location = Location::Wsl { distro: "Ubuntu".into() };
    let body = turn_start_params_from_parts("t1", &[PromptPart::LocalImage { path }], None, &location).unwrap();
    assert_eq!(body["input"], json!([{"type": "image", "url": "data:image/png;base64,aW1hZ2U="}]));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn maps_turn_and_item_notifications() {
    let started = ev(
        "turn/started",
        json!({"threadId": "t", "turn": {"id": "u1", "items": [], "status": "inProgress"}}),
    );
    assert_eq!(
        started,
        AgentEvent::TurnStarted {
            turn_id: "u1".into()
        }
    );

    let done = ev(
        "turn/completed",
        json!({"threadId": "t", "turn": {"id": "u1", "items": [], "status": "interrupted"}}),
    );
    assert_eq!(
        done,
        AgentEvent::TurnCompleted {
            turn_id: "u1".into(),
            outcome: TurnOutcome::Interrupted,
        }
    );

    let failed = ev(
        "turn/completed",
        json!({"threadId": "t", "turn": {"id": "u2", "items": [], "status": "failed", "error": {"message": "boom"}}}),
    );
    match failed {
        AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { message },
            ..
        } => assert_eq!(message, "boom"),
        other => panic!("{other:?}"),
    }

    let item = ev(
        "item/started",
        json!({
            "threadId": "t",
            "turnId": "u1",
            "startedAtMs": 1,
            "item": {"type": "agentMessage", "id": "i1", "text": "hi"}
        }),
    );
    assert_eq!(
        item,
        AgentEvent::Item {
            turn_id: "u1".into(),
            item_id: "i1".into(),
            phase: ItemPhase::Started,
            kind: ItemKind::AgentMessage,
            text: "hi".into(),
                exit_code: None,
                outcome: None,
            }
    );

    let cmd = ev(
        "item/completed",
        json!({
            "threadId": "t",
            "turnId": "u1",
            "completedAtMs": 2,
            "item": {"type": "commandExecution", "id": "i2", "command": "ls", "status": "completed", "cwd": "/tmp"}
        }),
    );
    match cmd {
        AgentEvent::Item { kind: ItemKind::CommandIn { cwd }, text, .. } => {
            assert_eq!(cwd, std::path::Path::new("/tmp"));
            assert_eq!(text, "ls");
        },
        other => panic!("{other:?}"),
    }

    let files = ev(
        "item/started",
        json!({
            "threadId": "t",
            "turnId": "u1",
            "startedAtMs": 1,
            "item": {"type": "fileChange", "id": "i3", "status": "inProgress", "changes": [{"path": "a.rs", "diff": "", "kind": "update"}]}
        }),
    );
    match files {
        AgentEvent::Item { kind: ItemKind::FileChange, text, .. } => assert_eq!(text, "a.rs"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn file_change_approval_shows_the_diff_of_the_started_item() {
    let changes = json!([{"path": "a.rs", "diff": "@@ -1 +1 @@\n-old\n+new\n", "kind": {"type": "update"}}]);
    let request = approval_request(
        "1", "item/fileChange/requestApproval",
        &json!({"itemId": "i3", "reason": "書き換え"}), Some(&changes),
    );
    assert_eq!(request.diff.as_deref(), Some("@@ a.rs\n-old\n+new"));
    assert_eq!(request.reason, None);
}

#[test]
fn rate_limit_without_used_percent_leaves_the_window_unknown() {
    let snapshot = rate_limits_from_value(&json!({
        "planType": "plus",
        "primary": {"resetsAt": 42},
        "secondary": {"usedPercent": 0, "resetsAt": 50}
    })).unwrap();
    assert_eq!(snapshot.windows.len(), 1);
    assert_eq!(snapshot.windows[0].used_percent, 0.0);
    assert_eq!(snapshot.windows[0].window_minutes, Some(10_080));
}

#[test]
fn maps_deltas_usage_rate_limits_title_and_status() {
    assert_eq!(
        ev(
            "item/agentMessage/delta",
            json!({"threadId": "t", "turnId": "u", "itemId": "i", "delta": "he"})
        ),
        AgentEvent::Delta {
            turn_id: "u".into(),
            item_id: "i".into(),
            stream: DeltaStream::Message,
            text: "he".into(),
        }
    );
    assert_eq!(
        ev(
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "t", "turnId": "u", "itemId": "i", "summaryIndex": 0, "delta": "th"})
        ),
        AgentEvent::Delta {
            turn_id: "u".into(),
            item_id: "i".into(),
            stream: DeltaStream::Reasoning,
            text: "th".into(),
        }
    );

    let usage = ev(
        "thread/tokenUsage/updated",
        json!({
            "threadId": "t",
            "turnId": "u",
            "tokenUsage": {
                "last": {
                    "inputTokens": 10,
                    "cachedInputTokens": 2,
                    "cacheWriteInputTokens": 1,
                    "outputTokens": 5,
                    "reasoningOutputTokens": 3,
                    "totalTokens": 21
                },
                "total": {
                    "inputTokens": 10,
                    "cachedInputTokens": 2,
                    "outputTokens": 5,
                    "reasoningOutputTokens": 3,
                    "totalTokens": 21
                }
            }
        }),
    );
    match usage {
        AgentEvent::Usage { usage } => {
            assert_eq!(usage.input, 10);
            assert_eq!(usage.cached_input, 2);
            assert_eq!(usage.cache_write, 1);
            assert_eq!(usage.output, 5);
            assert_eq!(usage.reasoning, 3);
        }
        other => panic!("{other:?}"),
    }

    let limits = ev(
        "account/rateLimits/updated",
        json!({
            "rateLimits": {
                "planType": "plus",
                "primary": {"usedPercent": 40, "windowDurationMins": 300, "resetsAt": 1000},
                "secondary": {"usedPercent": 10, "windowDurationMins": 10080, "resetsAt": null}
            }
        }),
    );
    match limits {
        AgentEvent::RateLimits { snapshot } => {
            assert_eq!(snapshot.plan.as_deref(), Some("plus"));
            assert_eq!(snapshot.windows[0].label, "Session");
            assert_eq!(snapshot.windows[0].used_percent, 40.0);
            assert_eq!(snapshot.windows[0].window_minutes, Some(300));
            assert_eq!(snapshot.windows[0].resets_at_ms, Some(1_000_000));
            assert_eq!(snapshot.windows[1].label, "Weekly");
        }
        other => panic!("{other:?}"),
    }

    assert_eq!(
        ev("thread/name/updated", json!({"threadId": "t", "threadName": "Hi"})),
        AgentEvent::Title { title: "Hi".into() }
    );
    assert_eq!(
        ev(
            "thread/status/changed",
            json!({"threadId": "t", "status": {"type": "idle"}})
        ),
        AgentEvent::Status {
            status: RunStatus::Idle
        }
    );
    assert!(ignored(
        "remoteControl/status/changed",
        json!({"status": "disabled"})
    ));
    assert!(ignored("unknown/method", json!({})));
}

#[test]
fn approval_payloads_match_schema() {
    let cmd = "item/commandExecution/requestApproval";
    assert_eq!(
        decision_payload(cmd, ApprovalDecision::Accept, &json!({})),
        json!({"decision": "accept"})
    );
    assert_eq!(
        decision_payload(cmd, ApprovalDecision::AcceptForSession, &json!({})),
        json!({"decision": "acceptForSession"})
    );
    assert_eq!(
        decision_payload(cmd, ApprovalDecision::Decline, &json!({})),
        json!({"decision": "decline"})
    );
    assert_eq!(
        decision_payload(cmd, ApprovalDecision::Cancel, &json!({})),
        json!({"decision": "cancel"})
    );
    assert_eq!(
        decision_payload("execCommandApproval", ApprovalDecision::Accept, &json!({})),
        json!({"decision": "approved"})
    );
    assert_eq!(
        decision_payload(
            "execCommandApproval",
            ApprovalDecision::AcceptForSession,
            &json!({})
        ),
        json!({"decision": "approved_for_session"})
    );
    assert_eq!(
        decision_payload("execCommandApproval", ApprovalDecision::Decline, &json!({})),
        json!({"decision": {"denied": {"rejection": "declined"}}})
    );
    assert_eq!(
        decision_payload("applyPatchApproval", ApprovalDecision::Cancel, &json!({})),
        json!({"decision": "abort"})
    );

    let perms = json!({"permissions": {"network": {"enabled": true}}});
    assert_eq!(
        decision_payload(
            "item/permissions/requestApproval",
            ApprovalDecision::Accept,
            &perms
        ),
        json!({"permissions": {"network": {"enabled": true}}, "scope": "turn"})
    );
    assert_eq!(
        decision_payload(
            "item/permissions/requestApproval",
            ApprovalDecision::AcceptForSession,
            &perms
        ),
        json!({"permissions": {"network": {"enabled": true}}, "scope": "session"})
    );
    assert_eq!(
        decision_payload(
            "item/permissions/requestApproval",
            ApprovalDecision::Decline,
            &perms
        ),
        json!({"permissions": {}, "scope": "turn"})
    );
    assert_eq!(
        decision_payload(
            "item/tool/requestUserInput",
            ApprovalDecision::Decline,
            &json!({})
        ),
        json!({"answers": {}})
    );
    let mut answers = std::collections::BTreeMap::new();
    answers.insert("q1".into(), vec!["ship it".into()]);
    assert_eq!(
        user_input_response(&answers),
        json!({"answers": {"q1": {"answers": ["ship it"]}}})
    );
    let params = json!({
        "questions": [{
            "id": "q1",
            "header": "Pick",
            "question": "Ship the recap?",
            "options": [{"label": "yes", "description": "do it"}],
            "isSecret": false
        }]
    });
    let qs = parse_user_input_questions(&params);
    assert_eq!(qs[0].id, "q1");
    assert_eq!(qs[0].question, "Ship the recap?");
    assert_eq!(qs[0].options[0].label, "yes");
}

#[test]
fn question_answers_records_answers_and_hides_secrets() {
    let params = json!({"questions": [
        {"id": "q1", "question": "Which sections?"},
        {"id": "q2", "question": "Password?", "isSecret": true},
        {"id": "q3", "question": "Empty?"}
    ]});
    let answers = BTreeMap::from([
        ("q1".into(), vec![" Introduction ".into(), " ".into(), "Conclusion".into()]),
        ("q2".into(), vec!["private-value".into()]),
        ("q3".into(), vec![" ".into()]),
        ("unknown".into(), vec!["yes".into()]),
    ]);
    assert_eq!(question_answers(&params, &answers), vec![
        QuestionAnswer { question: "Which sections?".into(), answer: "Introduction, Conclusion".into() },
        QuestionAnswer { question: "Password?".into(), answer: "（伏せました）".into() },
        QuestionAnswer { question: "unknown".into(), answer: "yes".into() },
    ]);
}

fn auto_review_notification(review_id: &str, status: &str, action: Value) -> AgentEvent {
    ev(if status == "inProgress" { "item/autoApprovalReview/started" }
        else { "item/autoApprovalReview/completed" }, json!({
        "threadId": "thread-1", "turnId": "turn-1", "reviewId": review_id,
        "targetItemId": "item-1", "startedAtMs": 100, "completedAtMs": 200, "decisionSource": "agent",
        "action": action,
        "review": { "status": status, "riskLevel": "high", "rationale": "outside the workspace",
            "userAuthorization": "low" },
    }))
}

#[test]
fn auto_review_notifications_survive_full_and_windowed_replay() {
    use crate::event_replay::{self, History, MetaHint};
    use crate::session::{ApprovalReviewDecision, TurnItem};
    use super::super::{ThreadEvent, ThreadId};

    let home = tempfile::tempdir().unwrap();
    let id = ThreadId("local-1".into());
    let action = json!({"type":"command","source":"unifiedExec","command":"printf review","cwd":"/tmp"});
    let network = json!({"type":"networkAccess","host":"example.test","target":"https://example.test",
        "port":443,"protocol":"https"});
    let events = [
        AgentEvent::Started { native_session_id: "thread-1".into(), model: "gpt-test".into() },
        AgentEvent::TurnStarted { turn_id: "turn-1".into() },
        auto_review_notification("r1", "inProgress", action.clone()),
        auto_review_notification("r2", "approved", network.clone()),
        auto_review_notification("r1", "denied", action.clone()),
        ev("guardianWarning", json!({"threadId": "thread-1", "message": "guardian warning"})),
        AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome: TurnOutcome::Completed },
        AgentEvent::TurnStarted { turn_id: "turn-2".into() },
        auto_review_notification("r1", "inProgress", action.clone()),
    ];
    for (index, event) in events.into_iter().enumerate() {
        event_replay::persist(home.path(), &ThreadEvent {
            thread_id: id.clone(), seq: index as u64 + 1, at_ms: index as u64, event,
        }, Some(&MetaHint { agent: "codex".into(), ..Default::default() })).unwrap();
    }
    let full = event_replay::replay(home.path(), &id.0).unwrap();
    let [TurnItem::ApprovalReview(denied), TurnItem::ApprovalReview(approved), TurnItem::Notice { text }] =
        full.turns[0].items.as_slice() else { panic!("{:?}", full.turns[0].items) };
    assert_eq!(denied.decision, ApprovalReviewDecision::Denied);
    assert_eq!(denied.reason.as_deref(), Some("outside the workspace"));
    assert_eq!(denied.risk_level.as_deref(), Some("high"));
    assert_eq!(denied.action, action);
    assert_eq!(denied.denied_event.as_ref().unwrap()["action"]["source"], "unified_exec");
    assert_eq!(approved.decision, ApprovalReviewDecision::Approved);
    assert_eq!(approved.reason.as_deref(), Some("outside the workspace"));
    assert_eq!(approved.action, network);
    assert!(!approved.can_retry());
    assert_eq!(text, "guardian warning");
    let mut history = History::new(home.path(), &id.0);
    history.refresh().unwrap();
    history.set_window(0..1).unwrap();
    assert_eq!(history.snapshot(None).0.turns[0].items, full.turns[0].items);
}

#[cfg(unix)]
#[test]
fn auto_review_retry_confirms_only_the_denied_action_then_starts_a_turn() {
    use crate::session::ApprovalReviewDecision;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wire.jsonl");
    let mut spec = launch_mock();
    spec.env.push(("MOCK_LOG".into(), path.to_string_lossy().into()));
    spec.env.push(("MOCK_REVIEW_ONLY".into(), "1".into()));
    let rpc = Arc::new(RpcClient::spawn(&spec, WireStyle::Lite).unwrap());
    handshake(&rpc).unwrap();
    let (events, _rx) = mpsc::channel();
    let live = CodexLive {
        rpc,
        state: Arc::new(Mutex::new(LiveState {
            native_id: Some("thread-1".into()), current_turn: None, turn_model: None, starting_turns: VecDeque::new(), pending: HashMap::new(),
            decisions: HashMap::new(), unknown: AtomicU64::new(0), stopped: false,
            permission_mode: Some(PermissionMode::AutoReview), base_permission: PermissionMode::AutoReview,
            plan_mode: false, file_changes: HashMap::new(), mcp_errors: HashMap::new(),
        })),
        current_model: Mutex::new("gpt-test".into()), tier_catalog: TierCatalog::default(),
        effort: None, location: Location::Native, events,
    };
    let AgentEvent::ApprovalReview { review, .. } = auto_review_notification("r1", "denied",
        json!({"type":"command","source":"unifiedExec","command":"printf review","cwd":"/tmp"}))
    else { panic!() };
    let mut invalid = review.clone();
    invalid.thread_id = "another-thread".into();
    assert!(live.retry_approval_review(&invalid).is_err());
    invalid.thread_id = review.thread_id.clone();
    invalid.decision = ApprovalReviewDecision::Approved;
    assert!(live.retry_approval_review(&invalid).is_err());
    assert!(!path.exists());
    live.retry_approval_review(&review).unwrap();
    let raw = std::fs::read_to_string(path).unwrap();
    let wire = raw.lines().map(|line| serde_json::from_str(line).unwrap()).collect::<Vec<Value>>();
    assert_eq!(wire.len(), 2);
    assert_eq!(wire[0]["method"], "thread/approveGuardianDeniedAction");
    assert_eq!(wire[0]["params"]["threadId"], "thread-1");
    assert_eq!(wire[0]["params"]["event"]["id"], "r1");
    assert_eq!(wire[0]["params"]["event"]["action"],
        json!({"type":"command","source":"unified_exec","command":"printf review","cwd":"/tmp"}));
    assert_eq!(wire[1]["method"], "turn/start");
    assert_eq!(wire[1]["params"]["approvalsReviewer"], "auto_review");
    assert!(wire[1]["params"]["input"][0]["text"].as_str().unwrap().contains("printf review"));
    live.stop().unwrap();
}

#[test]
fn render_id_keeps_number_and_string() {
    assert_eq!(render_id(&json!(7)), "7");
    assert_eq!(render_id(&json!("req-1")), "req-1");
}

#[test]
fn parse_version_reads_codex_cli_prefix() {
    assert_eq!(parse_version("codex-cli 0.160.1\n"), Some("0.160.1".into()));
    assert_eq!(parse_version("other\n"), Some("other".into()));
    assert_eq!(parse_version("   \n"), None);
}

#[test]
fn long_item_text_is_bounded() {
    let long = "あ".repeat(ITEM_TEXT_MAX_BYTES);
    let event = ev(
        "item/started",
        json!({
            "turnId": "u",
            "startedAtMs": 1,
            "item": {"type": "agentMessage", "id": "i", "text": long}
        }),
    );
    match event {
        AgentEvent::Item { text, .. } => {
            assert!(text.len() <= ITEM_TEXT_MAX_BYTES);
            assert!(text.ends_with(super::super::BOUND_MARKER));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn launch_spec_uses_codex_app_server() {
    let spec = build_launch(
        &Default::default(),
        &CommandSpec {
            program: "codex".into(),
            args: vec!["app-server".into()],
            cwd: Some("/tmp/example".into()),
            env: Vec::new(),
        },
        HostOs::Unix,
    )
    .unwrap();
    assert_eq!(spec.program, "codex");
    assert_eq!(spec.args, vec!["app-server"]);
    assert_eq!(
        spec.cwd.as_deref(),
        Some(std::path::Path::new("/tmp/example"))
    );
}
#[cfg(unix)]
fn launch_mock() -> super::super::location::LaunchSpec {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/codex/mock-app-server.py"
    );
    super::super::location::LaunchSpec {
        program: "python3".into(),
        args: vec!["-u".into(), script.to_string()],
        cwd: None,
        env: Vec::new(),
    }
}

#[cfg(unix)]
fn recv_until(
    rx: &std::sync::mpsc::Receiver<AgentEvent>,
    timeout: Duration,
    pred: impl Fn(&AgentEvent) -> bool,
) -> AgentEvent {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let event = rx.recv_timeout(left).expect("event");
        if pred(&event) {
            return event;
        }
    }
}

#[test]
fn goal_notifications_decode_status_and_progress() {
    use crate::session::{GoalStatus, ThreadGoal};
    let body = json!({ "threadId": "thread-1", "goal": {
        "objective": "ship the recap", "status": "budgetLimited", "tokensUsed": 250,
        "tokenBudget": 1000, "timeUsedSeconds": 20, "createdAt": 1, "updatedAt": 2
    } });
    assert!(matches!(map_notification("thread/goal/updated", &body), Mapped::Event(AgentEvent::GoalUpdated {
        goal: ThreadGoal { objective, status: GoalStatus::BudgetLimited, tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20 },
    }) if objective == "ship the recap"));
    assert!(matches!(map_notification("thread/goal/cleared", &json!({"threadId": "thread-1"})), Mapped::Event(AgentEvent::GoalCleared)));
}

#[cfg(unix)]
#[test]
fn goal_operations_send_user_origin_and_publish_results() {
    use crate::session::GoalStatus;
    let dir = tempfile::tempdir().unwrap();
    let mut spec = launch_mock();
    spec.env.push(("MOCK_LOG".into(), dir.path().join("wire.jsonl").to_string_lossy().into()));
    spec.env.push(("MOCK_GOAL_ONLY".into(), "1".into()));
    let rpc = Arc::new(RpcClient::spawn(&spec, WireStyle::Lite).unwrap());
    handshake(&rpc).unwrap();
    let (tx, rx) = mpsc::channel();
    let live = CodexLive {
        rpc,
        state: Arc::new(Mutex::new(LiveState {
            native_id: Some("thread-1".into()), current_turn: None, turn_model: None, starting_turns: VecDeque::new(), pending: HashMap::new(),
            decisions: HashMap::new(), unknown: AtomicU64::new(0), stopped: false,
            permission_mode: None, base_permission: PermissionMode::Supervised, plan_mode: false, file_changes: HashMap::new(), mcp_errors: HashMap::new(),
        })),
        current_model: Mutex::new("gpt-test".into()), tier_catalog: TierCatalog::default(),
        effort: None, location: Location::Native, events: tx,
    };
    for (op, expected) in [
        (live.set_goal("ship the recap"), GoalStatus::Active),
        (live.pause_goal(), GoalStatus::Paused),
        (live.resume_goal(), GoalStatus::Active),
    ] {
        op.unwrap();
        let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(event, AgentEvent::GoalUpdated { goal }
            if goal.objective == "ship the recap" && goal.status == expected && goal.tokens_used == 250));
    }
    live.clear_goal().unwrap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), AgentEvent::GoalCleared);
    live.stop().unwrap();
}

#[cfg(unix)]
fn mock_live(spec: super::super::location::LaunchSpec) -> (CodexLive, Receiver<AgentEvent>) {
    let (tx, rx) = mpsc::channel();
    let rpc = Arc::new(RpcClient::spawn(&spec, WireStyle::Lite).unwrap());
    let incoming = rpc.take_incoming().unwrap();
    let start = sample_start("/tmp");
    handshake(&rpc).unwrap();
    let opened = handshake_thread(&rpc, &start, "/tmp", &TierCatalog::default()).unwrap();
    assert_eq!(opened.id, "thread-1");
    let _ = tx.send(AgentEvent::Started {
        native_session_id: opened.id.clone(),
        model: opened.model.clone(),
    });
    let state = Arc::new(Mutex::new(LiveState {
        native_id: Some(opened.id),
        current_turn: None, turn_model: None,
        starting_turns: VecDeque::new(),
        pending: HashMap::new(),
        decisions: HashMap::new(),
        unknown: AtomicU64::new(0),
        stopped: false,
        permission_mode: None, base_permission: PermissionMode::Supervised, plan_mode: false,
        file_changes: HashMap::new(), mcp_errors: HashMap::new(),
    }));
    let pump_rpc = Arc::clone(&rpc);
    let pump_state = Arc::clone(&state);
    let pump_tx = tx.clone();
    thread::spawn(move || pump(incoming, pump_rpc, pump_state, pump_tx));
    let live = CodexLive {
        tier_catalog: TierCatalog::default(),
        current_model: Mutex::new(opened.model),
        rpc,
        state,
        effort: None,
        location: Location::Native,
        events: tx,
    };
    (live, rx)
}

#[cfg(unix)]
#[test]
fn a_failed_mcp_server_shows_why_it_did_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut spec = launch_mock();
    spec.env.push(("MOCK_LOG".into(), dir.path().join("wire.jsonl").to_string_lossy().into()));
    let (live, _rx) = mock_live(spec);
    // 通知は一覧の応答とは別のスレッドで読むので、届くまで繰り返す。
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let rows = loop {
        let rows = live.mcp_status().unwrap();
        if rows[0].error.is_some() || std::time::Instant::now() >= deadline { break rows; }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(rows[0].error.as_deref(), Some("spawn fixture-mcp ENOENT"));
    assert_eq!(rows[1].error.as_deref(), Some("tools/list failed"));
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn model_switch_applies_to_next_codex_request_and_usage() {
    use crate::agent::{ThreadEvent, ThreadId, TurnOptions};
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let mut spec = launch_mock();
    spec.env.push(("MOCK_LOG".into(), log.to_string_lossy().into()));
    spec.env.push(("MOCK_MODELS".into(), "1".into()));
    let (live, rx) = mock_live(spec);
    let mut events = Vec::new();
    for model in [None, Some("astra"), None] {
        live.send_prompt_with_options(&[PromptPart::Text("hello".into())], &TurnOptions {
            model: model.map(str::to_owned), ..Default::default()
        }).unwrap();
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let done = matches!(event, AgentEvent::TurnCompleted { .. });
            let seq = events.len() as u64 + 1;
            events.push(ThreadEvent { thread_id: ThreadId("local".into()), seq, at_ms: seq, event });
            if done { break; }
        }
    }
    live.stop().unwrap();
    let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(wire[1]["params"]["model"], "astra");
    // A resume can repeat the previous usage before the next turn starts.
    let repeated = events.iter().rev().find(|e| matches!(e.event, AgentEvent::Usage { .. })).unwrap().event.clone();
    for event in [AgentEvent::Started { native_session_id: "thread-1".into(), model: "other".into() }, repeated] {
        let seq = events.len() as u64 + 1;
        events.push(ThreadEvent { thread_id: ThreadId("local".into()), seq, at_ms: seq, event });
    }
    let (session, history) = crate::usage::usage_history::from_events("local", None, &events, 0);
    for usage in [history, crate::usage::usage_history::ThreadUsage::from_session(&session)] {
        let totals = usage.breakdown("codex", None, &Default::default(), None);
        assert_eq!(totals.total.tokens.input, 60);
        assert_eq!(totals.models[&Some("gpt-test".into())].tokens.input, 10);
        assert_eq!(totals.models[&Some("astra".into())].tokens.input, 50);
    }
}

#[cfg(unix)]
#[test]
fn mock_app_server_full_flow_and_approval_wire() {
    let dir = std::env::temp_dir().join(format!("hisyocode-codex-mock-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let log = dir.join("approvals.jsonl");
    let mut spec = launch_mock();
    spec.env.push(("MOCK_LOG".into(), log.to_string_lossy().into()));
    let (live, rx) = mock_live(spec);
    live.send("hello").unwrap();
    let approval = recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(e, AgentEvent::Approval { request } if request.id == "99")
    });
    match approval {
        AgentEvent::Approval { request } => {
            assert_eq!(request.id, "99");
            match request.kind {
                ApprovalKind::Command { command, cwd } => {
                    assert_eq!(command, "ls");
                    assert_eq!(cwd, "/tmp");
                }
                other => panic!("{other:?}"),
            }
        }
        other => panic!("{other:?}"),
    }
    live.steer("change direction").unwrap();
    live.respond("99", ApprovalDecision::Accept).unwrap();
    let approval = recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(e, AgentEvent::Approval { request } if request.id == "req-s")
    });
    match &approval {
        AgentEvent::Approval { request } => assert_eq!(request.id, "req-s"),
        other => panic!("{other:?}"),
    }
    live.respond("req-s", ApprovalDecision::Decline).unwrap();
    let completed = recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(
            e,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
                ..
            }
        )
    });
    match completed {
        AgentEvent::TurnCompleted { turn_id, .. } => assert_eq!(turn_id, "turn-1"),
        other => panic!("{other:?}"),
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let lines = loop {
        let text = fs::read_to_string(&log).unwrap_or_default();
        let lines: Vec<Value> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        if lines.len() >= 3 || std::time::Instant::now() >= deadline {
            break lines;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(lines[0], json!({"id": 99, "result": {"decision": "accept"}}));
    assert_eq!(
        lines[1],
        json!({"id": "req-s", "result": {"decision": "decline"}})
    );
    assert_eq!(lines[2]["id"], 100);
    assert_eq!(lines[2]["error"]["code"], -32601);
    assert_eq!(lines[2]["error"]["message"], "unsupported");
    live.stop().unwrap();
    live.stop().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn real_codex_unauthenticated_initialize_and_thread_start() {
    if find_in_path("codex").is_none() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("hisyocode-codex-real-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let old = env::var_os("HOME");
    env::set_var("HOME", &dir);
    let (tx, rx) = mpsc::channel();
    let result = CodexAdapter::new().start(
        StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: dir.clone(),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: None,
            fork_from_native_id: None,
            effort: None,
            location: Default::default(),
        },
        tx,
    );
    if let Some(old) = old {
        env::set_var("HOME", old);
    } else {
        env::remove_var("HOME");
    }
    let live = result.expect("start");
    #[cfg(unix)]
    {
        let started = recv_until(&rx, Duration::from_secs(20), |e| {
            matches!(e, AgentEvent::Started { .. })
        });
        match started {
            AgentEvent::Started {
                native_session_id,
                model,
            } => {
                assert!(!native_session_id.is_empty());
                assert!(!model.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }
    #[cfg(not(unix))]
    {
        let started = rx.recv_timeout(Duration::from_secs(20)).expect("started");
        match started {
            AgentEvent::Started {
                native_session_id,
                model,
            } => {
                assert!(!native_session_id.is_empty());
                assert!(!model.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }
    live.stop().unwrap();
    let _ = fs::remove_dir_all(&dir);
}
