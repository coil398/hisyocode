use super::*;

#[test]
fn mcp_tool_approval_is_not_shown_as_a_command() {
    let request = approval_from_tool("1".into(), "s".into(), &json!({
        "kind": "execute", "title": "MCP Tool notion-search"
    }));
    assert!(matches!(request.kind, ApprovalKind::Other { ref summary } if summary == "MCP Tool notion-search"));
    let shell = approval_from_tool("1".into(), "s".into(), &json!({
        "kind": "execute", "title": "MCP Tool fake", "rawInput": {"command": "echo hi"}
    }));
    assert!(matches!(shell.kind, ApprovalKind::Command { ref command, .. } if command == "echo hi"));
    let agy = approval_from_tool("1".into(), "s".into(), &json!({
        "name": "run_command", "kind": "execute", "title": "MCP Tool x",
        "rawInput": {"CommandLine": "rm -rf /tmp/x", "Cwd": "/tmp"}
    }));
    assert!(matches!(&agy.kind, ApprovalKind::Command { command, cwd }
        if command == "rm -rf /tmp/x" && cwd == "/tmp"));
    assert_eq!(agy.detail.as_deref(), Some("rm -rf /tmp/x"));
}

#[cfg(unix)]
fn start_permission_mock_as(
    profile: AcpProfile, mode: PermissionMode, prompt: &str, log: &Path,
) -> (Box<AcpLive>, Receiver<AgentEvent>) {
    let cwd = log.parent().unwrap().to_str().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut params = sample_start(cwd);
    params.permission_mode = mode;
    params.initial_prompt = Some(prompt.into());
    let live = start_live_for_test(launch_mock(false, Some(log)), params, cwd.into(), profile, tx).unwrap();
    (live, rx)
}

#[cfg(unix)]
fn start_permission_mock(
    mode: PermissionMode, prompt: &str, log: &Path,
) -> (Box<AcpLive>, Receiver<AgentEvent>) {
    start_permission_mock_as(test_profile(false), mode, prompt, log)
}

#[cfg(unix)]
pub(super) fn agy_profile() -> AcpProfile {
    AcpProfile { id: "agy", ..test_profile(false) }
}

#[cfg(unix)]
fn expect_turn_without_card(rx: &Receiver<AgentEvent>) {
    recv_until(rx, Duration::from_secs(5), |event| {
        assert!(!matches!(event, AgentEvent::Approval { .. }
            | AgentEvent::Status { status: RunStatus::WaitingApproval }));
        matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. })
    });
}

#[cfg(unix)]
fn expect_card(rx: &Receiver<AgentEvent>) -> ApprovalRequest {
    let event = recv_until(rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
    let AgentEvent::Approval { request } = event else { unreachable!() };
    request
}

#[cfg(unix)]
#[test]
fn auto_mode_approves_mcp_tool_requests_of_agy_but_not_real_commands() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock_as(agy_profile(), PermissionMode::Auto, "request mcp permission", &log);
    expect_turn_without_card(&rx);
    live.send("request mcp command permission").unwrap();
    let request = expect_card(&rx);
    assert!(matches!(request.kind, ApprovalKind::Command { ref command, .. } if command == "echo hi"));
    live.respond(&request.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
    let replies: Vec<String> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["id"] == "perm-1")
        .map(|row| row["result"]["outcome"]["optionId"].as_str().unwrap().to_owned()).collect();
    assert_eq!(replies, ["once", "once"]);
}

#[cfg(unix)]
#[test]
fn auto_mode_broadly_approves_non_command_tools_and_keeps_commands_deletes_and_escalations() {
    for profile in [agy_profile(), test_profile(false)] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock_as(
            profile.clone(),
            PermissionMode::Auto,
            "request mcp permission",
            &log,
        );
        expect_turn_without_card(&rx);

        for prompt in [
            "request agy enter plan mode",
            "request agy exit plan mode",
            "request internal other tool",
            "request child non-command tool",
        ] {
            live.send(prompt).unwrap();
            expect_turn_without_card(&rx);
        }

        for prompt in [
            "request agy fake plan mode command",
            "request escalated edit",
            "request delete file",
        ] {
            live.send(prompt).unwrap();
            let request = expect_card(&rx);
            live.respond(&request.id, ApprovalDecision::Accept).unwrap();
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        }
        live.stop().unwrap();
    }

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock_as(
        agy_profile(),
        PermissionMode::Supervised,
        "request agy enter plan mode",
        &log,
    );
    expect_turn_without_card(&rx);
    live.send("request agy exit plan mode").unwrap();
    expect_turn_without_card(&rx);
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn agy_run_command_is_a_command_card_even_with_an_mcp_looking_title() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock_as(
        agy_profile(), PermissionMode::Auto, "request agy command permission", &log,
    );
    let request = expect_card(&rx);
    assert!(matches!(&request.kind, ApprovalKind::Command { command, cwd }
        if command == "rm -rf /tmp/x" && cwd == "/tmp"));
    live.respond(&request.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    // A non-string CommandLine still marks a shell request, never an MCP tool.
    live.send("request agy non-string command permission").unwrap();
    let request = expect_card(&rx);
    assert!(matches!(request.kind, ApprovalKind::Command { .. }));
    live.respond(&request.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn supervised_mode_shows_mcp_tool_requests_as_other_cards() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request mcp permission", &log);
    let request = expect_card(&rx);
    match request.kind {
        ApprovalKind::Other { summary } => assert_eq!(summary, "MCP Tool notion-search"),
        other => panic!("{other:?}"),
    }
    live.respond(&request.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn accept_for_session_leaves_allow_always_servers_to_manage_their_own_scope() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request command permission", &log);
    let request = expect_card(&rx);
    live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    assert!(lock(&live.connection().state).session_allowed.is_empty());
    live.send("request command permission").unwrap();
    let again = expect_card(&rx);
    live.respond(&again.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
    let replies: Vec<String> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["id"] == "perm-1")
        .map(|row| row["result"]["outcome"]["optionId"].as_str().unwrap().to_owned()).collect();
    assert_eq!(replies, ["always", "once"]);
}

#[cfg(unix)]
#[test]
fn accept_for_session_resolves_identical_pending_requests_only() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request batch permission", &log);
    let ids: Vec<String> = (0..3).map(|_| expect_card(&rx).id).collect();
    assert_eq!(ids, ["perm-a1", "perm-a2", "perm-b"]);
    live.respond("perm-a1", ApprovalDecision::AcceptForSession).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::ApprovalResolved {
        approval_id, decision: Some(ApprovalDecision::Accept),
    } if approval_id == "perm-a2"));
    let remaining: Vec<String> = lock(&live.connection().state).pending.keys().cloned().collect();
    assert_eq!(remaining, ["perm-b"]);
    live.respond("perm-b", ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Running }));
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
    let replies: Vec<(String, String)> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["result"]["outcome"]["optionId"].is_string())
        .map(|row| (row["id"].as_str().unwrap().to_owned(), row["result"]["outcome"]["optionId"].as_str().unwrap().to_owned()))
        .collect();
    assert_eq!(replies, [
        ("perm-a1".to_owned(), "once".to_owned()),
        ("perm-a2".to_owned(), "once".to_owned()),
        ("perm-b".to_owned(), "once".to_owned()),
    ]);
}

#[cfg(unix)]
#[test]
fn remembered_session_permissions_are_not_applied_while_planning() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
    let request = expect_card(&rx);
    live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.send("request once-only permission a").unwrap();
    expect_turn_without_card(&rx);
    live.send_prompt_with_options(
        &[PromptPart::Text("request once-only permission a".into())],
        &super::super::super::TurnOptions { plan_mode: Some(true), ..Default::default() },
    ).unwrap();
    let planning = expect_card(&rx);
    live.respond(&planning.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn accept_for_session_is_remembered_when_the_server_only_offers_allow_once() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
    let request = expect_card(&rx);
    live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.send("request once-only permission a").unwrap();
    expect_turn_without_card(&rx);
    live.send("request once-only permission b").unwrap();
    let other = expect_card(&rx);
    live.respond(&other.id, ApprovalDecision::Decline).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
    let replies: Vec<String> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["id"] == "perm-1")
        .map(|row| row["result"]["outcome"]["optionId"].as_str().unwrap().to_owned()).collect();
    assert_eq!(replies, ["once", "once", "reject"]);
}

#[cfg(unix)]
#[test]
fn agy_session_approval_generalizes_script_args_and_shows_auto_review_reason() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock_as(
        agy_profile(),
        PermissionMode::Auto,
        "request agy script a",
        &log,
    );
    let first = expect_card(&rx);
    assert_eq!(first.reason.as_deref(), Some("Command runs outside the terminal sandbox"));
    live.respond(&first.id, ApprovalDecision::AcceptForSession).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));

    // Different args to the same script in the same session are auto-approved.
    live.send("request agy script b").unwrap();
    expect_turn_without_card(&rx);

    // Different script still requires approval.
    live.send("request agy script other").unwrap();
    let other = expect_card(&rx);
    live.respond(&other.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));

    // Shell-chained command falls back to exact match and asks again.
    live.send("request agy script chained").unwrap();
    let chained = expect_card(&rx);
    live.respond(&chained.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));

    // Planning mode still re-confirms remembered scripts.
    live.send_prompt_with_options(
        &[PromptPart::Text("request agy script a".into())],
        &super::super::super::TurnOptions { plan_mode: Some(true), ..Default::default() },
    ).unwrap();
    let planning = expect_card(&rx);
    live.respond(&planning.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn agy_session_approval_resolves_pending_requests_with_same_script_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock_as(
        agy_profile(),
        PermissionMode::Auto,
        "request agy script batch",
        &log,
    );
    let ids: Vec<String> = (0..3).map(|_| expect_card(&rx).id).collect();
    assert_eq!(ids, ["perm-s1", "perm-s2", "perm-s3"]);
    live.respond("perm-s1", ApprovalDecision::AcceptForSession).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::ApprovalResolved {
        approval_id, decision: Some(ApprovalDecision::Accept),
    } if approval_id == "perm-s2"));
    let remaining: Vec<String> = lock(&live.connection().state).pending.keys().cloned().collect();
    assert_eq!(remaining, ["perm-s3"]);
    live.respond("perm-s3", ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn acp_plan_prompts_apply_native_or_supervised_mode_and_restore_work() {
    for style in [Some("config"), Some("legacy"), None] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let cwd = dir.path().to_str().unwrap();
        let mut params = sample_start(cwd);
        params.permission_mode = if style.is_some() { PermissionMode::Auto } else { PermissionMode::FullAccess };
        let mut launch = launch_mock(false, Some(&log));
        if let Some(style) = style {
            launch.env.push(("ACP_PERMISSION_STYLE".into(), style.into()));
        }
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(launch, params, cwd.into(), test_profile(false), tx).unwrap();
        for (planning, input) in [(Some(true), "plan this"), (None, "clarification"), (Some(false), "work")] {
            live.send_prompt_with_options(&[PromptPart::Text(input.into())], &super::super::super::TurnOptions {
                plan_mode: planning, ..Default::default()
            }).unwrap();
            let expect_approval = style.is_some() || planning != Some(false);
            if expect_approval {
                let event = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
                let AgentEvent::Approval { request } = event else { unreachable!() };
                live.respond(&request.id, ApprovalDecision::Accept).unwrap();
            }
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        }
        live.stop().unwrap();
        let rows: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        let prompts: Vec<_> = rows.iter().filter(|row| row["method"] == "session/prompt")
            .map(|row| row["params"]["prompt"][0]["text"].as_str().unwrap()).collect();
        let wrapped: Vec<_> = ["plan this", "clarification"].map(crate::session::plan_doc::wrap_planning_prompt).to_vec();
        if style.is_some() {
            assert_eq!(prompts, ["plan this", "clarification", "work"]);
            let modes: Vec<_> = rows.iter().filter_map(|row| {
                if row["method"] == "session/set_mode" { row["params"]["modeId"].as_str() }
                else if row["params"]["configId"] == "mode" { row["params"]["value"].as_str() }
                else { None }
            }).collect();
            assert_eq!(modes, ["auto", "plan", "auto"]);
        } else {
            assert_eq!(prompts, [wrapped[0].as_str(), wrapped[1].as_str(), "work"]);
        }
    }
}

#[cfg(unix)]
#[test]
fn acp_catalog_probes_effort_per_model_without_prompting() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("rpc.jsonl");
    let rpc = RpcClient::spawn(&launch_mock(false, Some(&log)), WireStyle::JsonRpc2).unwrap();
    initialize(&rpc, false).unwrap();
    let opened = rpc.request("session/new", session_open_params(dir.path().to_str().unwrap()), SESSION_TIMEOUT).unwrap();
    let mut config = SessionConfig::default();
    config.update(&opened);

    let models = discover_efforts(&rpc, "sess-1", config, "mock");
    rpc.stop(STOP_GRACE).unwrap();
    assert_eq!(models.len(), 3);
    assert!(models[0].is_default);
    assert_eq!(models[0].efforts, ["low", "high"]);
    assert_eq!(models[0].default_effort.as_deref(), Some("low"));
    assert_eq!(models[1].efforts, ["budget=200", "budget=600"]);
    assert_eq!(models[1].effort_label("budget=600"), "Long");
    assert_eq!(models[1].default_effort.as_deref(), Some("budget=200"));
    assert!(models[2].efforts.is_empty());
    let log = fs::read_to_string(log).unwrap();
    assert!(!log.contains("session/prompt"));
}

#[cfg(unix)]
#[test]
fn agy_sends_project_instructions_when_opening_a_session() {
    for (profile, resume, method, expected) in [
        (super::super::super::agy::profile(), None, "session/new", Some("共通の指示")),
        (super::super::super::agy::profile(), Some("sess-resume"), "session/resume", Some("共通の指示")),
        (AcpAdapter::devin().profile, None, "session/new", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let cwd = dir.path().to_str().unwrap();
        let mut params = sample_start(cwd);
        params.resume_native_id = resume.map(str::to_owned);
        params.project = Some(super::super::super::ProjectLaunch { id: "project".into(), instructions: Some("共通の指示".into()), coordinator: false });
        let (tx, _rx) = mpsc::channel();
        let live = start_live_for_test(launch_mock(false, Some(&log)), params, cwd.into(), profile, tx).unwrap();
        live.stop().unwrap();

        let opened = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|request| request["method"] == method)
            .unwrap();
        assert_eq!(opened.pointer("/params/_meta/antigravity/systemPrompt/append").and_then(Value::as_str), expected);
    }
}

#[cfg(unix)]
#[test]
fn acp_passes_workspace_folders_only_when_advertised() {
    use super::super::super::opencode;
    for (profile, advertises, no_resume, resume, expected_methods) in [
        (opencode::profile(), true, false, None, &["session/new"][..]),
        (opencode::profile(), true, false, Some("sess-resume"), &["session/resume"][..]),
        (opencode::profile(), true, false, Some("sess-load-only"), &["session/resume", "session/load"][..]),
        (opencode::profile(), true, true, Some("sess-load"), &["session/load"][..]),
        (opencode::profile(), true, true, Some("sess-resume-only"), &["session/load", "session/resume"][..]),
        (opencode::profile(), false, false, None, &["session/new"][..]),
        (AcpAdapter::devin().profile, true, false, None, &["session/new"][..]),
        (AcpAdapter::devin().profile, true, false, Some("sess-load"), &["session/load"][..]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let cwd = dir.path().to_str().unwrap();
        let folders = [dir.path().join("shared data"), dir.path().join("docs")];
        let mut params = sample_start(cwd);
        params.additional_folders = folders.iter().map(|path| path.to_str().unwrap().to_owned()).collect();
        params.resume_native_id = resume.map(str::to_owned);
        let mut launch = launch_mock(false, Some(&log));
        launch.env.push(("ACP_ADDITIONAL_DIRECTORIES".into(), u8::from(advertises).to_string()));
        if no_resume {
            launch.env.push(("ACP_NO_RESUME".into(), "1".into()));
        }
        let (tx, _rx) = mpsc::channel();
        let live = start_live_for_test(launch, params, cwd.into(), profile, tx).unwrap();
        live.stop().unwrap();

        let requests: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|row: &Value| matches!(row["method"].as_str(),
                Some("session/new" | "session/load" | "session/resume")))
            .collect();
        assert_eq!(requests.iter().map(|row| row["method"].as_str().unwrap()).collect::<Vec<_>>(), expected_methods);
        let expected = advertises.then(|| json!(folders));
        for request in requests {
            assert_eq!(request["params"].get("additionalDirectories"), expected.as_ref());
        }
    }
}

#[cfg(unix)]
#[test]
fn acp_new_load_resume_and_turn_apply_model_before_effort() {
    for (resume, no_resume, expected_open_methods) in [
        (None, false, &["session/new"][..]),
        (Some("sess-resume"), false, &["session/resume"][..]),
        (Some("sess-load-only"), false, &["session/resume", "session/load"][..]),
        (Some("sess-load"), true, &["session/load"][..]),
        (Some("sess-resume-only"), true, &["session/load", "session/resume"][..]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("rpc.jsonl");
        let (tx, rx) = mpsc::channel();
        let cwd = dir.path().to_str().unwrap();
        let mut params = sample_start(cwd);
        params.resume_native_id = resume.map(str::to_owned);
        params.model = Some("reasoning-model".into());
        params.effort = Some("budget=600".into());
        let mut launch = launch_mock(false, Some(&log));
        if no_resume {
            launch.env.push(("ACP_NO_RESUME".into(), "1".into()));
        }
        let live = start_live_for_test(
            launch, params, cwd.into(), test_profile(false), tx,
        ).unwrap();
        assert_eq!(rx.recv().unwrap(), AgentEvent::Started {
            native_session_id: resume.unwrap_or("sess-1").into(),
            model: "reasoning-model".into(),
        });
        live.send_prompt_with_options(&[PromptPart::Text("hello".into())], &super::super::super::TurnOptions {
            model: Some("default-model".into()), effort: Some("high".into()),
            ..super::super::super::TurnOptions::default()
        }).unwrap();
        let approval = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        if let AgentEvent::Approval { request } = approval {
            live.respond(&request.id, ApprovalDecision::Accept).unwrap();
        }
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
        let rows: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        let open_methods: Vec<_> = rows.iter().filter_map(|row| row["method"].as_str())
            .filter(|method| matches!(*method, "session/new" | "session/load" | "session/resume"))
            .collect();
        assert_eq!(open_methods, expected_open_methods);
        let sent: Vec<_> = rows.iter().filter(|row| row["method"] == "session/set_config_option")
            .map(|row| (row["params"]["configId"].as_str().unwrap(), row["params"]["value"].as_str().unwrap()))
            .collect();
        assert_eq!(sent, [
            ("model", "reasoning-model"), ("budget", "budget=600"),
            ("model", "default-model"), ("effort", "high"),
        ]);
    }
}

#[cfg(unix)]
#[test]
fn mock_acp_loads_without_duplicating_history_then_can_send_and_cancel() {
    use crate::agent::{ThreadEvent, ThreadId};
    use crate::session::{TurnItem, TurnStatus};

    let mut records: Vec<ThreadEvent> = include_str!("../../../../tests/fixtures/acp/resume-history.jsonl")
        .lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let base = tempfile::tempdir().unwrap();
    let log = base.path().join("wire.jsonl");
    let thread = ThreadId("h-acp-resume".into());
    let (tx, rx) = mpsc::channel();
    let mut params = sample_start("/tmp/example");
    params.resume_native_id = Some("sess-resume".into());
    let mut launch = launch_mock(true, Some(&log));
    launch.env.push(("ACP_NO_RESUME".into(), "1".into()));
    let live = start_live_for_test(
        launch,
        params,
        "/tmp/example".into(),
        test_profile(false),
        tx,
    )
    .unwrap();
    let started = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    match &started {
        AgentEvent::Started {
            native_session_id, ..
        } => assert_eq!(native_session_id, "sess-resume"),
        other => panic!("{other:?}"),
    }
    let mut record = |event| records.push(ThreadEvent {
        thread_id: thread.clone(), seq: records.len() as u64 + 1, at_ms: 3000, event,
    });
    record(started);
    live.send("hello").unwrap();
    loop {
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let waiting = matches!(event, AgentEvent::Approval { .. });
        record(event);
        if waiting {
            break;
        }
    }
    let live_session = crate::event_replay::session_from_events(&thread.0, None, &records);
    assert_eq!(live_session.turns.len(), 2);
    assert_eq!(live_session.turns[0].status, TurnStatus::Completed);
    assert_eq!(live_session.turns[0].items, [TurnItem::UserMessage { text: "previous prompt".into() }]);
    let turn = &live_session.turns[1];
    assert_eq!(turn.status, TurnStatus::WaitingApproval);
    assert_eq!(turn.items.first(), Some(&TurnItem::UserMessage { text: "hello".into() }));
    assert_eq!(turn.items.iter().filter(|item| matches!(item, TurnItem::UserMessage { .. })).count(), 1);
    for event in &records {
        crate::event_replay::append(base.path(), event).unwrap();
    }
    let replay = crate::events::load(base.path(), &thread.0).unwrap();
    assert_eq!(crate::event_replay::session_from_events(&thread.0, None, &replay), live_session);
    live.interrupt().unwrap();
    recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(
            e,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Interrupted,
                ..
            }
        )
    });
    live.stop().unwrap();
    let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(wire.iter().filter(|row| row["method"] == "initialize").count(), 1);
    assert!(wire.iter().any(|row| row["method"] == "session/cancel"
        && row["params"]["sessionId"] == "sess-resume"));
}

#[cfg(unix)]
pub(super) fn mock_live(steer: bool) -> (Box<dyn Live>, Receiver<AgentEvent>) {
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(
        launch_mock(!steer, None),
        sample_start("/tmp/example"),
        "/tmp/example".into(),
        test_profile(steer),
        tx,
    ).unwrap();
    (live, rx)
}

/// OpenCode の記録（opencode.db）は HOME の一つしかないので、これを使うテストは直列にする。
#[cfg(unix)]
static OPENCODE_DB_TESTS: Mutex<()> = Mutex::new(());

#[cfg(unix)]
pub(super) fn opencode_db(rows: &[(&str, &str, i64, &str)]) -> PathBuf {
    let path = crate::providers::provider_paths::ProviderPaths::native(&crate::sys::home_dir())
        .opencode_databases().remove(0);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = fs::remove_file(&path);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);",
    ).unwrap();
    for (id, session, at, data) in rows {
        insert_opencode_message(&conn, id, session, *at, data);
    }
    path
}

#[cfg(unix)]
fn insert_opencode_message(conn: &rusqlite::Connection, id: &str, session: &str, at: i64, data: &str) {
    conn.execute(
        "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?3, ?4)",
        rusqlite::params![id, session, at, data],
    ).unwrap();
}

#[cfg(unix)]
fn opencode_assistant(input: u64, output: u64) -> String {
    json!({"role": "assistant", "modelID": "m", "cost": 0.5,
        "tokens": {"input": input, "output": output, "reasoning": 0, "cache": {"read": 0, "write": 0}}}).to_string()
}

#[cfg(unix)]
fn resume_opencode(session: &str) -> (Box<dyn Live>, Receiver<AgentEvent>) {
    let (tx, rx) = mpsc::channel();
    let mut params = sample_start("/tmp/example");
    params.resume_native_id = Some(session.into());
    let live = start_live_for_test(
        launch_mock(false, None), params, "/tmp/example".into(), test_profile(true), tx,
    ).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Started { .. }));
    (live, rx)
}

#[cfg(unix)]
#[test]
fn opencode_usage_is_sent_before_the_turn_completes() {
    let _db = OPENCODE_DB_TESTS.lock().unwrap_or_else(|error| error.into_inner());
    let session = "ses_usage_order";
    let path = opencode_db(&[("m1", session, 100, &opencode_assistant(999, 999))]);
    let (live, rx) = resume_opencode(session);
    // 記録側の時計は hisyocode の時計と無関係で、区切りより後のものだけがこのターンの分になる。
    let conn = rusqlite::Connection::open(&path).unwrap();
    insert_opencode_message(&conn, "m2", session, 100, &opencode_assistant(7, 3));
    insert_opencode_message(&conn, "m3", session, 101, &opencode_assistant(5, 2));
    live.send("finish immediately").unwrap();
    let mut seen = Vec::new();
    loop {
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let done = matches!(event, AgentEvent::TurnCompleted { .. });
        seen.push(event);
        if done {
            break;
        }
    }
    let usage = seen.iter().position(|event| matches!(event, AgentEvent::Usage { .. })).unwrap();
    let reported = seen.iter().position(|event| matches!(event, AgentEvent::ReportedUsage { .. })).unwrap();
    assert!(usage < reported && reported < seen.len() - 1);
    let AgentEvent::Usage { usage } = &seen[usage] else { unreachable!() };
    assert_eq!((usage.input, usage.output), (5, 2));
    let AgentEvent::ReportedUsage { records } = &seen[reported] else { unreachable!() };
    assert_eq!(records.len(), 1);

    // 次のターンの区切りは前のターンの終わりに読んだ時刻になり、同じ分を二度数えない。
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Idle }));
    insert_opencode_message(&conn, "m4", session, 102, &opencode_assistant(11, 1));
    live.send("finish immediately").unwrap();
    let usage = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Usage { .. }));
    assert!(matches!(usage, AgentEvent::Usage { usage } if (usage.input, usage.output) == (11, 1)));
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
    let _ = fs::remove_file(path);
}

#[cfg(unix)]
#[test]
fn opencode_usage_is_skipped_when_the_boundary_cannot_be_read() {
    let _db = OPENCODE_DB_TESTS.lock().unwrap_or_else(|error| error.into_inner());
    let session = "ses_usage_unreadable";
    let path = opencode_db(&[]);
    fs::write(&path, "not a sqlite database").unwrap();
    let (live, rx) = resume_opencode(session);
    let _ = fs::remove_file(&path);
    let path = opencode_db(&[("m1", session, 1, &opencode_assistant(5, 5))]);
    live.send("finish immediately").unwrap();
    let mut seen = Vec::new();
    loop {
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let done = matches!(event, AgentEvent::TurnCompleted { .. });
        seen.push(event);
        if done {
            break;
        }
    }
    assert!(!seen.iter().any(|event| matches!(event, AgentEvent::Usage { .. } | AgentEvent::ReportedUsage { .. })));

    // そのターンの終わりに区切りが読み直され、次のターンからは使用量が出る。
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Idle }));
    let conn = rusqlite::Connection::open(&path).unwrap();
    insert_opencode_message(&conn, "m2", session, 2, &opencode_assistant(4, 1));
    live.send("finish immediately").unwrap();
    let usage = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Usage { .. }));
    assert!(matches!(usage, AgentEvent::Usage { usage } if (usage.input, usage.output) == (4, 1)));
    live.stop().unwrap();
    let _ = fs::remove_file(path);
}

#[cfg(unix)]
#[test]
fn opencode_steer_is_accepted_while_the_turn_reads_its_usage() {
    let _db = OPENCODE_DB_TESTS.lock().unwrap_or_else(|error| error.into_inner());
    let session = "ses_usage_steer";
    let path = opencode_db(&[("m1", session, 100, &opencode_assistant(1, 1))]);
    let (live, rx) = resume_opencode(session);
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    *USAGE_READ_GATE.lock().unwrap() = Some((session.into(), started_tx, release_rx));
    live.send("finish immediately").unwrap();
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // 記録を読んでいるあいだも画面は実行中のままで、割り込み送信は断られず同じターンに入る。
    live.steer("keep going").unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    insert_opencode_message(&conn, "m2", session, 101, &opencode_assistant(6, 2));
    release_tx.send(()).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(
        event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "keep going"
    ));
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    live.interrupt().unwrap();
    let usage = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Usage { .. }));
    assert!(matches!(usage, AgentEvent::Usage { usage } if (usage.input, usage.output) == (6, 2)));
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
    let _ = fs::remove_file(path);
}

#[cfg(unix)]
#[test]
fn mock_acp_ignored_cancel_ends_the_turn_and_accepts_the_next_prompt() {
    let (live, rx) = mock_live(false);
    live.send("ignore cancel").unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Delta { .. }));
    live.interrupt().unwrap();
    recv_until(&rx, Duration::from_secs(6), |event| matches!(event, AgentEvent::TurnCompleted {
        outcome: TurnOutcome::Interrupted, ..
    }));
    assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), AgentEvent::Status { status: RunStatus::Idle });
    live.send("finish immediately").unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted {
        outcome: TurnOutcome::Completed, ..
    }));
}

#[cfg(unix)]
fn interrupt_ignored_cancel(live: &AcpLive, rx: &Receiver<AgentEvent>, prompt: &str) {
    live.send(prompt).unwrap();
    recv_until(rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Delta { .. }));
    live.interrupt().unwrap();
    recv_until(rx, Duration::from_secs(6), |event| matches!(event, AgentEvent::TurnCompleted {
        outcome: TurnOutcome::Interrupted, ..
    }));
    recv_until(rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Idle }));
}

#[cfg(unix)]
#[test]
fn forced_reconnect_keeps_remembered_session_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
    let request = expect_card(&rx);
    live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Idle }));
    let before = live.connection();
    interrupt_ignored_cancel(&live, &rx, "ignore cancel");
    assert!(!Arc::ptr_eq(&before, &live.connection()));
    live.send("request once-only permission a").unwrap();
    expect_turn_without_card(&rx);
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn forced_reconnect_keeps_plan_mode_and_base_permission() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
    let request = expect_card(&rx);
    live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.send_prompt_with_options(
        &[PromptPart::Text("request once-only permission b".into())],
        &super::super::super::TurnOptions { plan_mode: Some(true), ..Default::default() },
    ).unwrap();
    let planning = expect_card(&rx);
    live.respond(&planning.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Idle }));
    live.set_permission_mode(&PermissionMode::FullAccess).unwrap();
    interrupt_ignored_cancel(&live, &rx, "ignore cancel");
    {
        let connection = live.connection();
        let state = lock(&connection.state);
        assert!(state.plan_mode);
        assert_eq!(state.base_permission, PermissionMode::FullAccess);
    }
    // 引き継いだ計画モードでは、記憶済みの許可があっても承認カードが出る。
    live.send("request once-only permission a").unwrap();
    let planning = expect_card(&rx);
    live.respond(&planning.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn session_permissions_are_kept_per_session_and_never_bypassed_for_other_sessions() {
    // 主セッションで記憶した許可は、別セッションの同じ操作には使わない。
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
    let request = expect_card(&rx);
    live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.send("request child permission a").unwrap();
    let child = expect_card(&rx);
    live.respond(&child.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();

    // 別セッションで記憶した許可は、そのセッションだけで使い、主セッションには影響しない。
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request child permission a", &log);
    let child = expect_card(&rx);
    live.respond(&child.id, ApprovalDecision::AcceptForSession).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.send("request child permission a").unwrap();
    expect_turn_without_card(&rx);
    live.send("request once-only permission a").unwrap();
    let primary = expect_card(&rx);
    live.respond(&primary.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();

    // すべて許可でも、別セッションの未記憶の操作は確認する。
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("wire.jsonl");
    let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
    let primary = expect_card(&rx);
    live.respond(&primary.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.set_permission_mode(&PermissionMode::FullAccess).unwrap();
    live.send("request once-only permission a").unwrap();
    expect_turn_without_card(&rx);
    live.send("request child permission a").unwrap();
    let child = expect_card(&rx);
    live.respond(&child.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn mock_acp_late_response_completes_after_a_wait_times_out() {
    let (live, rx) = mock_live(false);
    live.send("wait for permission").unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));

    // A short observer deadline stands in for the old turn limit. The mock
    // cannot finish until we release its permission request after this deadline.
    let observer_deadline = Duration::from_millis(75);
    assert_eq!(rx.recv_timeout(observer_deadline), Err(mpsc::RecvTimeoutError::Timeout));
    live.respond("perm-1", ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Item {
        phase: ItemPhase::Completed, item_id, ..
    } if item_id == "call-1"));
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::Title { title: "example".into() });
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::TurnCompleted {
        turn_id: "turn-1".into(), outcome: TurnOutcome::Completed,
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::Status { status: RunStatus::Idle });
    live.send("next queued prompt").unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
    live.interrupt().unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn mock_acp_dead_process_or_closed_output_interrupts_the_turn() {
    for (text, expected_code) in [
        ("exit during prompt", Some(17)),
        ("close stdout during prompt", None),
    ] {
        let (live, rx) = mock_live(false);
        live.send(text).unwrap();
        let mut records = Vec::new();
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let exited = matches!(event, AgentEvent::Exited { .. });
            if exited {
                assert_eq!(event, AgentEvent::Exited { code: expected_code });
            }
            records.push(super::super::super::ThreadEvent {
                thread_id: super::super::super::ThreadId("h-test".into()),
                seq: records.len() as u64 + 1, at_ms: 0, event,
            });
            if exited {
                break;
            }
        }
        let session = crate::event_replay::session_from_events("h-test", None, &records);
        let turn = &session.turns[0];
        assert_eq!(turn.status, crate::session::TurnStatus::Interrupted);
        assert!(turn.items.iter().any(|item| matches!(item,
            crate::session::TurnItem::AssistantMessage { text } if text == "hello")));
        assert_eq!(live.send("cannot send").unwrap_err(), AgentError::NotRunning);
        live.stop().unwrap();
    }
}

#[cfg(unix)]
#[test]
fn mock_agy_exit_reads_the_provider_process_log() {
    let dir = tempfile::tempdir().unwrap();
    let rpc_log = dir.path().join("rpc.jsonl");
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(
        launch_mock(true, Some(&rpc_log)),
        sample_start("/tmp/example"),
        "/tmp/example".into(),
        AcpProfile { id: "agy", ..test_profile(false) },
        tx,
    ).unwrap();
    let rpc_records = fs::read_to_string(rpc_log).unwrap();
    let first: Value = serde_json::from_str(rpc_records.lines().next().unwrap()).unwrap();
    let pid = first["mock_pid"].as_u64().unwrap();
    let logs = crate::sys::home_dir().join(".gemini/antigravity-cli/log");
    fs::create_dir_all(&logs).unwrap();
    let log = logs.join(format!("acp-server-test-{pid}.log"));
    fs::write(&log, format!("E1129 12:00:01.000000 {pid} disk.cc:2] no space left on device\n")).unwrap();
    live.send("exit during prompt").unwrap();
    let error = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Error { .. }));
    fs::remove_file(log).unwrap();
    assert_eq!(error, AgentEvent::Error {
        message: "エージェントが終了（コード 17）：ディスクの空きがありません".into(),
        fatal: true,
    });
}

#[cfg(unix)]
#[test]
fn mock_acp_transient_error_stays_in_the_transcript_and_releases_the_turn() {
    use crate::session::{ErrorClass, TurnItem, TurnStatus};
    let (live, rx) = mock_live(false);
    live.send("provider error").unwrap();
    let mut records = Vec::new();
    loop {
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let idle = event == (AgentEvent::Status { status: RunStatus::Idle });
        records.push(super::super::super::ThreadEvent {
            thread_id: super::super::super::ThreadId("h-test".into()),
            seq: records.len() as u64 + 1, at_ms: 0, event,
        });
        if idle {
            break;
        }
    }
    let session = crate::event_replay::session_from_events("h-test", None, &records);
    assert_eq!(session.turns[0].status, TurnStatus::Failed(ErrorClass::UsageLimit));
    assert!(matches!(session.turns[0].items.as_slice(),
        [TurnItem::UserMessage { text }, TurnItem::Error { message, .. }]
            if text == "provider error" && message == "Upstream request failed: 429 rate limit; upstream timeout"));
    live.send("next queued prompt").unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
    live.interrupt().unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn mock_acp_steers_inside_the_same_turn_until_both_responses_arrive() {
    let (live, rx) = mock_live(true);
    live.send("work").unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
    live.steer("steer error").unwrap();
    let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "steer error"));
    let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(event, AgentEvent::Error { message, fatal: false } if message.contains("Provider rejected steering")));
    live.steer("change direction").unwrap();
    let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "change direction"));
    assert!(live.send("ordinary prompt").is_err());
    live.respond("perm-1", ApprovalDecision::Accept).unwrap();
    loop {
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            AgentEvent::Delta { stream: DeltaStream::Message, text, .. } if text == " after steering" => break,
            AgentEvent::Delta { stream: DeltaStream::UserMessage, .. } => panic!("steering prompt was echoed"),
            AgentEvent::TurnStarted { .. } | AgentEvent::TurnCompleted { .. } => panic!("steering changed the turn"),
            _ => {}
        }
    }
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::TurnCompleted {
        turn_id: "turn-1".into(), outcome: TurnOutcome::Completed,
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::Status { status: RunStatus::Idle });
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn mock_acp_send_now_cancels_the_first_response_but_completes_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("rpc.jsonl");
    let (tx, rx) = mpsc::channel();
    let mut profile = test_profile(false);
    profile.steer = AcpSteer::SendNow;
    let live = start_live_for_test(
        launch_steering_mock("send_now", &log), sample_start("/tmp/example"),
        "/tmp/example".into(), profile, tx,
    ).unwrap();
    live.send("work").unwrap();
    live.steer("change direction").unwrap();
    let completed = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    assert_eq!(completed, AgentEvent::TurnCompleted {
        turn_id: "turn-1".into(), outcome: TurnOutcome::Completed,
    });
    let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    let prompts: Vec<_> = wire.iter().filter(|row| row["method"] == "session/prompt").collect();
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[1]["params"]["_meta"]["sendNow"], true);
    live.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn mock_acp_extension_steering_injects_prompt_and_handles_prompt_required() {
    for (mode, expected) in [("injected", Ok(())), ("required", Err(AgentError::NotRunning))] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("rpc.jsonl");
        let (tx, rx) = mpsc::channel();
        let mut profile = test_profile(false);
        profile.steer = AcpSteer::Extension("_session/steering");
        let live = start_live_for_test(
            launch_steering_mock(mode, &log), sample_start("/tmp/example"),
            "/tmp/example".into(), profile, tx,
        ).unwrap();
        live.send("work").unwrap();
        assert_eq!(live.steer("continue with this").map(|_| ()), expected);
        let mut seen = Vec::new();
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let completed = matches!(event, AgentEvent::TurnCompleted { .. });
            seen.push(event);
            if completed { break; }
        }
        seen.extend(rx.try_iter());
        assert!(seen.iter().any(|event| matches!(event,
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "continue with this"
        )) == (mode == "injected"));
        assert!(seen.iter().any(|event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. }
        )));
        let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        let request = wire.iter().find(|row| row["method"] == "_session/steering").unwrap();
        assert_eq!(request["params"]["sessionId"], "sess-steer");
        assert_eq!(request["params"]["prompt"], json!([{"type":"text","text":"continue with this"}]));
        live.stop().unwrap();
    }
}

/// Cursor の ACP の形。モデルごとに項目が違い、値は文字列で受ける。
#[cfg(unix)]
fn launch_cursor_mock(log: &Path) -> LaunchSpec {
    let script = r#"
import json, os, sys
state = {'mode': 'ask', 'model': 'grok-4.7'}
specs = {
    'grok-4.7': [('context','model_config',['256k','500k']), ('reasoning_effort','thought_level',['high','low']), ('fast','model_config',['true','false'])],
    'composer-2.5': [('fast','model_config',['true','false'])],
}
def select(id, category, current, values):
    return {'id':id,'name':id,'category':category,'type':'select','currentValue':current,'options':[{'value':v,'name':v} for v in values]}
def options():
    rows = [select('mode','mode',state['mode'],['agent','plan','ask']), select('model','model',state['model'],list(specs))]
    return rows + [select(id, category, state.get(id, values[0]), values) for id, category, values in specs[state['model']]]
for line in sys.stdin:
    msg = json.loads(line)
    with open(os.environ['MOCK_LOG'], 'a') as f: f.write(line)
    method, params = msg.get('method'), msg.get('params') or {}
    result = {}
    if method == 'initialize': result = {'protocolVersion':1,'agentCapabilities':{'loadSession':True}}
    elif method == 'session/new': result = {'sessionId':'sess-cursor','configOptions':options()}
    elif method == 'session/set_config_option':
        state[params['configId']] = params['value']
        result = {'configOptions':options()}
    elif method == 'session/prompt': result = {'stopReason':'end_turn'}
    if 'id' in msg: print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':result}), flush=True)
"#;
    LaunchSpec {
        program: "python3".into(),
        args: vec!["-u".into(), "-c".into(), script.into()],
        cwd: None,
        env: vec![("MOCK_LOG".into(), log.to_string_lossy().into())],
    }
}

#[cfg(unix)]
#[test]
fn cursor_sends_model_options_at_start_and_on_the_next_turn_without_ask_mode() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("rpc.jsonl");
    let cwd = dir.path().to_str().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut params = sample_start(cwd);
    params.permission_mode = PermissionMode::FullAccess;
    params.model = Some("grok-4.7[context=500k,reasoning_effort=high,fast=true]".into());
    params.effort = Some("low".into());
    let profile = AcpProfile { id: "cursor", ..test_profile(false) };
    let live = start_live_for_test(launch_cursor_mock(&log), params, cwd.into(), profile, tx).unwrap();
    assert_eq!(rx.recv().unwrap(), AgentEvent::Started {
        native_session_id: "sess-cursor".into(), model: "grok-4.7[context=500k,fast=true]".into(),
    });
    live.send_prompt_with_options(&[PromptPart::Text("hello".into())], &super::super::super::TurnOptions {
        model: Some("composer-2.5[fast=false]".into()),
        permission_mode: Some(PermissionMode::Supervised),
        ..super::super::super::TurnOptions::default()
    }).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();

    let rows: Vec<Value> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows[0]["params"]["clientCapabilities"]["_meta"]["parameterizedModelPicker"], true);
    let sent: Vec<_> = rows.iter().filter(|row| row["method"] == "session/set_config_option")
        .map(|row| (row["params"]["configId"].as_str().unwrap(), row["params"]["value"].as_str().unwrap()))
        .collect();
    assert_eq!(sent, [
        ("mode", "agent"), ("context", "500k"), ("reasoning_effort", "low"),
        ("model", "composer-2.5"), ("fast", "false"),
    ]);
}
