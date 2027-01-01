use super::*;
use gpui::AppContext;
use hisyocode_core::agent::{
    AgentEvent, ApprovalKind, DeltaStream, RateLimitSnapshot, SessionStatus, TurnOutcome,
};
use hisyocode_core::session::{ReportedUsage, TokenUsage};

#[test]
fn desktop_update_decision_covers_versions_and_rpc_outcomes() {
    use DesktopUpdate::{Keep, Replace, RequestShutdown};

    let shutdown = [
        None,
        Some(Ok(())),
        Some(Err(RemoteStartError::Rejected("unknown method".into()))),
        Some(Err(RemoteStartError::Rejected("read only".into()))),
        Some(Err(RemoteStartError::Uncertain("unknown method".into()))),
    ];
    let cases = [
        (Some(true), [RequestShutdown, Keep, Replace, Keep, Keep]),
        (Some(false), [Replace, Replace, Replace, Replace, Replace]),
        (None, [Keep, Keep, Replace, Keep, Keep]),
    ];
    for (supervisor, mismatched) in cases {
        for (result, expected) in shutdown.iter().zip(mismatched) {
            assert_eq!(desktop_update("new", "new", result.as_ref(), supervisor), Keep);
            assert_eq!(
                desktop_update("new", "old", result.as_ref(), supervisor),
                expected,
                "shutdown={result:?}, supervisor={supervisor:?}",
            );
        }
    }
}

#[test]
fn desktop_replaces_server_missing_supervisor_even_with_idle_shutdown() {
    use hisyocode_core::{agent::supervisor_rpc::{METHOD, SupervisorCall}, text::links};
    use hisyocode_server::{DESKTOP_SHUTDOWN_WHEN_IDLE, http, link_identity::{Challenge, PATH}};

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (link, token) = links::background_credential().unwrap();
    links::publish_background_remote(home.path(), listener.local_addr().unwrap(), token).unwrap();
    let worker = std::thread::spawn(move || {
        let accept = || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            stream
        };
        let mut stream = accept();
        let identity = http::read_request(&mut stream).unwrap();
        assert_eq!(identity.path, PATH);
        let challenge: Challenge = serde_json::from_slice(&identity.body).unwrap();
        let proof = serde_json::to_vec(&challenge.prove(&[link]).unwrap()).unwrap();
        http::write_response(&mut stream, 200, "OK", "application/json", &proof).unwrap();
        drop(stream);

        let mut methods = Vec::new();
        for _ in 0..2 {
            let mut stream = accept();
            let request = http::read_request(&mut stream).unwrap();
            let rpc: hisyocode_server::RpcRequest = serde_json::from_slice(&request.body).unwrap();
            let reply = match rpc.method.as_str() {
                "app.version" => json!({"id": rpc.id, "body": {"version": "0.11.24"}}),
                "server.capabilities" => json!({"id": rpc.id, "body": {
                    "methods": ["app.version", "server.capabilities", DESKTOP_SHUTDOWN_WHEN_IDLE],
                }}),
                DESKTOP_SHUTDOWN_WHEN_IDLE => json!({"id": rpc.id, "body": {"ok": true}}),
                METHOD => json!({"id": rpc.id, "error": "unknown method"}),
                method => panic!("unexpected RPC: {method}"),
            }.to_string();
            http::write_response(&mut stream, 200, "OK", "application/json", reply.as_bytes()).unwrap();
            methods.push(rpc.method);
        }
        methods
    });
    let background = Mutex::new(DesktopBackground::default());
    let call = || DesktopBackground::call(
        &background, home.path(), SupervisorCall::List, IO_TIMEOUT,
    );
    assert!(matches!(
        call(),
        Err(hisyocode_core::agent::AgentError::SupervisorUnavailable { message })
            if message == DESKTOP_REPLACING
    ));
    assert_eq!(worker.join().unwrap(), ["app.version", "server.capabilities"]);
    assert!(links::background_endpoint_at(home.path()).unwrap().is_none());
    // The fake endpoint advertises this process, so the next call still has to wait.
    assert!(matches!(
        call(),
        Err(hisyocode_core::agent::AgentError::SupervisorUnavailable { message })
            if message == DESKTOP_REPLACING
    ));
}

#[test]
fn local_send_supervisor_calls_wait_for_a_delayed_single_reply() {
    use hisyocode_core::agent::supervisor_rpc::SupervisorCall;
    delayed_supervisor_reply(SupervisorCall::SteerPrompt {
        thread: ThreadId("local".into()),
        parts: vec![PromptPart::Text("continue".into())],
    }, "steerPrompt");
}

#[test]
fn local_provider_scan_waits_for_a_delayed_single_reply() {
    use hisyocode_core::agent::supervisor_rpc::SupervisorCall;
    delayed_supervisor_reply(SupervisorCall::Snapshot { probe_providers: true }, "snapshot");
    assert!(!super::agent::supervisor_call_waits_until_closed(&SupervisorCall::Snapshot { probe_providers: false }));
}

fn delayed_supervisor_reply(call: hisyocode_core::agent::supervisor_rpc::SupervisorCall, op: &'static str) {
    use hisyocode_server::http;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let agent = RemoteAgent::new(format!("http://{}", listener.local_addr().unwrap()), "test");
    let (checked, check) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let request = http::read_request(&mut stream).unwrap();
        let rpc: hisyocode_server::RpcRequest = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(rpc.method, "supervisor.call");
        assert_eq!(rpc.body["op"], op);
        std::thread::sleep(Duration::from_millis(180));
        let body = json!({"id": rpc.id, "body": {"ok": true}}).to_string();
        http::write_response(&mut stream, 200, "OK", "application/json", body.as_bytes()).unwrap();
        check.recv_timeout(Duration::from_secs(2)).unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    });
    let result = agent.supervisor_call(call, Duration::from_millis(60));
    assert_eq!(result.unwrap(), json!({"ok": true}));
    checked.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn local_send_supervisor_call_disconnect_is_uncertain_without_retry() {
    use hisyocode_core::agent::supervisor_rpc::SupervisorCall;
    use hisyocode_server::http;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let agent = RemoteAgent::new(format!("http://{}", listener.local_addr().unwrap()), "test");
    let (checked, check) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let request = http::read_request(&mut stream).unwrap();
        let rpc: hisyocode_server::RpcRequest = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(rpc.method, "supervisor.call");
        assert_eq!(rpc.body["op"], "send");
        drop(stream);
        check.recv_timeout(Duration::from_secs(2)).unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    });
    let result = agent.supervisor_call(
        SupervisorCall::Send { thread: ThreadId("local".into()), text: "once".into() },
        Duration::from_millis(60),
    );
    assert!(matches!(result, Err(hisyocode_core::agent::AgentError::SupervisorOutcomeUnknown { .. })));
    checked.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn local_prompt_delivery_waits_but_listing_and_polling_keep_their_timeouts() {
    use hisyocode_core::agent::{QueuedTurnAction, supervisor_rpc::SupervisorCall};

    let thread = ThreadId("local".into());
    let calls = [
        SupervisorCall::Steer { thread: thread.clone(), text: String::new() },
        SupervisorCall::SteerPrompt { thread: thread.clone(), parts: Vec::new() },
        SupervisorCall::ActOnQueuedTurn { thread: thread.clone(), action: QueuedTurnAction::SendWhileBusy, parts: Vec::new() },
        SupervisorCall::Send { thread: thread.clone(), text: String::new() },
        SupervisorCall::SendPrompt { thread: thread.clone(), parts: Vec::new(), options: Default::default() },
        SupervisorCall::SendPromptResumingDelegated { thread: thread.clone(), parts: Vec::new(), options: Default::default() },
    ];
    assert!(calls.iter().all(super::agent::supervisor_call_waits_until_closed));
    assert!(!super::agent::supervisor_call_waits_until_closed(&SupervisorCall::ActOnQueuedTurn {
        thread: thread.clone(), action: QueuedTurnAction::Wait, parts: Vec::new(),
    }));
    assert!(!super::agent::supervisor_call_waits_until_closed(&SupervisorCall::List));
}

#[test]
fn remote_cache_compaction_with_truncated_history_still_sends_the_prompt() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let agent = RemoteAgent::new(format!("http://{}", listener.local_addr().unwrap()), "test");
    let thread_name = "remote-claude";
    let thread = ThreadId(thread_name.into());
    let started = AgentEventsResult::Window(EventWindow {
        events: vec![ThreadEvent {
            thread_id: thread.clone(), seq: 8, at_ms: 1,
            event: AgentEvent::TurnStarted { turn_id: "compact".into() },
        }],
        truncated: false,
    });
    let replaced = AgentEventsResult::Window(EventWindow { events: Vec::new(), truncated: true });
    let expected = [
        ("agent.list", json!({}), json!([])),
        ("agent.compactAfterCacheExpiry", json!({"threadId": thread, "idleCutoffMs": 40}), json!({"cursor": 7})),
        ("agent.eventsBatch", json!({"threads": [{"threadId": thread, "sinceSeq": 7}]}), json!({(thread_name): started})),
        ("agent.eventsBatch", json!({"threads": [{"threadId": thread, "sinceSeq": 8}]}), json!({(thread_name): replaced})),
        ("agent.sendPrompt", json!({"threadId": thread, "parts": [{"type": "text", "text": "続きの質問"}]}), json!({})),
    ];
    let server = std::thread::spawn(move || {
        for (method, body, result) in expected {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let request = hisyocode_server::http::read_request(&mut stream).unwrap();
            let rpc: hisyocode_server::RpcRequest = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(rpc.method, method);
            assert_eq!(rpc.body, body);
            let reply = json!({"id": rpc.id, "body": result}).to_string();
            hisyocode_server::http::write_response(&mut stream, 200, "OK", "application/json", reply.as_bytes()).unwrap();
        }
    });

    let result = LivePanel::send_existing_input(&agent, &thread, "続きの質問", &[], &Default::default(), Some(40), None);
    assert_eq!(result, Ok(Some(format!("圧縮できませんでした（{CACHE_COMPACTION_HISTORY_CHANGED}）"))));
    server.join().unwrap();
}

#[test]
fn remote_claude_composer_sends_an_id_with_an_image_only_prompt() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut panel = RemotePanel::new(Remote {
        id: "pc".into(),
        name: "PC".into(),
        origin: format!("http://{}", listener.local_addr().unwrap()),
        token: "test".into(),
        routes: Vec::new(),
    });
    let thread = ThreadId("remote-claude".into());
    let mut row = window(&thread.0, 0, false, vec![(1, turn("running"))]);
    row.0.provider = ProviderId("claude".into());
    row.0.status = SessionStatus::Running;
    row.0.supports_images = true;
    let history = panel.history_worker.lock().unwrap().apply("pc", vec![row]);
    assert!(panel.finish_poll(panel.generation, Ok(RemoteSnapshot {
        agent: None, app_version: None, catalog: None, models: None, history, usage: None,
    }), 0, false));
    let key = panel.key(&thread);
    let mut root = crate::root::RootView::with_sessions(Vec::new());
    root.remotes.push(panel);
    root.select_key(&key);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("photo.png");
    std::fs::write(&path, b"image").unwrap();
    root.composer.attachments.push(crate::composer::Attachment { path, bytes: 5, is_dir: false });
    root.dispatch("composer.send").unwrap();
    let send = root.take_remote_job().expect("composer queued a remote send");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let request = hisyocode_server::http::read_request(&mut stream).unwrap();
        let rpc: hisyocode_server::RpcRequest = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(rpc.method, "agent.sendPrompt");
        assert_eq!(rpc.body["threadId"], thread.0);
        assert_eq!(rpc.body["parts"], json!([
            {"type": "image", "name": "photo.png", "dataBase64": STANDARD.encode(b"image")},
        ]));
        uuid::Uuid::parse_str(rpc.body["options"]["sendId"].as_str().unwrap()).unwrap();
        let reply = json!({"id": rpc.id, "body": {}}).to_string();
        hisyocode_server::http::write_response(&mut stream, 200, "OK", "application/json", reply.as_bytes()).unwrap();
    });
    send().unwrap()(&mut root).unwrap();
    assert!(root.thread_errors.is_empty(), "{:?}", root.thread_errors);
    server.join().unwrap();
}

#[test]
fn remote_ssh_command_uses_alias_config_and_requires_forward_setup() {
    let log = Path::new("ssh.log");
    let command = ssh_command("lab", 31001, 17475, log).unwrap();
    let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
    assert!(!args.contains(&"-J"));
    assert!(args.windows(2).any(|pair| pair == ["-o", "BatchMode=yes"]));
    assert!(args.windows(2).any(|pair| pair == ["-o", "ExitOnForwardFailure=yes"]));
    assert!(args.ends_with(&["-L", "127.0.0.1:31001:127.0.0.1:17475", "--", "lab"]));
    assert!(ssh_command("-lab", 31001, 17475, log).is_err());
}

#[cfg(unix)]
#[test]
fn remote_ssh_waits_for_its_own_forward_and_rejects_an_exited_child() {
    let unrelated = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = unrelated.local_addr().unwrap();
    let logs = tempfile::tempdir().unwrap();
    let log = logs.path().join("ssh.log");
    let child = hisyocode_core::sys::cmd("sleep").arg("30").spawn().unwrap();
    let tunnel = Arc::new(SshTunnel { child: Mutex::new(child), _logs: logs });
    std::fs::write(&log, format!("debug1: Local forwarding listening on 127.0.0.1 port {}.\r\n", addr.port())).unwrap();
    assert!(tunnel.wait_ready(&log, addr.port(), Duration::ZERO).is_err());
    std::fs::OpenOptions::new().append(true).open(&log).unwrap()
        .write_all(b"debug1: Entering interactive session.\r\n").unwrap();
    assert!(tunnel.wait_ready(&log, addr.port(), IO_TIMEOUT).is_ok());
    tunnel.close();
    assert!(tunnel.wait_ready(&log, addr.port(), IO_TIMEOUT).is_err());

    let mut agent = RemoteAgent::new(format!("http://{addr}"), "existing-token");
    agent.tunnel = Some(tunnel);
    assert!(agent.connect(IO_TIMEOUT).is_err());
    unrelated.set_nonblocking(true).unwrap();
    assert_eq!(unrelated.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}

#[cfg(unix)]
#[test]
fn remote_ssh_switch_and_disconnect_reap_the_old_tunnel_even_with_agent_clones() {
    let ssh = Route::Ssh {
        alias: "lab".into(), hostname: "lab".into(), proxy_jump: None, server_port: 17475,
    };
    let lan = Route::direct("http://127.0.0.1:17475".into());
    let make_panel = || {
        let mut panel = RemotePanel::new(Remote {
            id: "lab".into(), name: "Lab".into(), origin: String::new(),
            token: "token".into(), routes: vec![ssh.clone(), lan.clone()],
        });
        let child = hisyocode_core::sys::cmd("sleep").arg("30").spawn().unwrap();
        let tunnel = Arc::new(SshTunnel { child: Mutex::new(child), _logs: tempfile::tempdir().unwrap() });
        let mut agent = RemoteAgent::new("http://127.0.0.1:12345", "token");
        agent.tunnel = Some(tunnel.clone());
        panel.set_agent(agent);
        panel.state = RemoteState::Connected;
        (panel, tunnel)
    };
    let (mut panel, tunnel) = make_panel();
    let pid = tunnel.check_alive().unwrap();
    let agent = panel.agent();
    panel.switch_route(lan.clone());
    assert!(!panel.uses_route(&ssh));
    assert!(!hisyocode_core::sys::pid_alive(pid));
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(tunnel.child.lock().unwrap().try_wait().unwrap().unwrap().signal(), Some(9));
    assert!(agent.tunnel.is_some());

    let (panel, tunnel) = make_panel();
    let pid = tunnel.check_alive().unwrap();
    drop(panel);
    assert!(!hisyocode_core::sys::pid_alive(pid));
    assert_eq!(tunnel.child.lock().unwrap().try_wait().unwrap().unwrap().signal(), Some(9));
}

#[test]
fn remote_alternate_route_does_not_send_bearer_to_a_different_pc() {
    use hisyocode_server::link_identity::{Challenge, PATH};
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let route = Route::direct(format!("http://{}", listener.local_addr().unwrap()));
    let other_home = tempfile::tempdir().unwrap();
    hisyocode_core::text::links::issue_at(&other_home.path().join(".hisyocode/links.json"), "other link").unwrap();
    let links = hisyocode_core::text::links::list_at_home(other_home.path()).unwrap();
    let worker = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut head = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" { break; }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap();
                }
                head.push_str(&line);
            }
            assert!(head.starts_with(&format!("POST {PATH} ")));
            assert!(!head.to_ascii_lowercase().contains("authorization:"));
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            assert!(!body.windows("existing-token".len()).any(|part| part == b"existing-token"));
            let challenge: Challenge = serde_json::from_slice(&body).unwrap();
            assert!(challenge.prove(&links).is_none());
            stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").unwrap();
        }
    });
    let remote = Remote {
        id: "lab".into(), name: "Lab".into(), origin: String::new(),
        token: "existing-token".into(), routes: vec![route.clone()],
    };
    assert!(RemoteAgent::verify_route(&route, &remote.token).is_err());
    let mut panel = RemotePanel::new(remote);
    let poll = panel.begin_poll(0, false).unwrap();
    assert!(poll.fetch().snapshot.is_err());
    worker.join().unwrap();
}

#[test]
fn remote_verified_route_sends_only_signed_requests_after_identity_check() {
    use hisyocode_server::{http, link_identity::{Challenge, PATH}};
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let route = Route::direct(format!("http://{}", listener.local_addr().unwrap()));
    let home = tempfile::tempdir().unwrap();
    let (_, token) = hisyocode_core::text::links::issue_at(&home.path().join(".hisyocode/links.json"), "linked").unwrap();
    let links = hisyocode_core::text::links::list_at_home(home.path()).unwrap();
    let secret = token.clone();
    let worker = std::thread::spawn(move || {
        let accepted = || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            stream
        };
        let mut identity = accepted();
        let request = http::read_request(&mut identity).unwrap();
        assert_eq!(request.path, PATH);
        let challenge: Challenge = serde_json::from_slice(&request.body).unwrap();
        let proof = serde_json::to_vec(&challenge.prove(&links).unwrap()).unwrap();
        http::write_response(&mut identity, 200, "OK", "application/json", &proof).unwrap();
        drop(identity);
        for path in ["/rpc", "/project-terminal", "/dev-port"] {
            let mut stream = accepted();
            let request = http::read_request(&mut stream).unwrap();
            assert_eq!(request.path, path);
            assert!(request.header("authorization").unwrap().starts_with("LinkHmac "));
            assert!(!request.raw.windows(secret.len()).any(|bytes| bytes == secret.as_bytes()));
            http::write_response(&mut stream, 401, "Unauthorized", "application/json", b"{}").unwrap();
        }
    });
    let agent = RemoteAgent::for_route(&route, &token, true).unwrap();
    assert!(agent.host_and_locations().is_err());
    let project = RemoteDirectory { cwd: home.path().into(), location: Location::Native };
    assert!(agent.open_terminal(&project).is_err());
    let browser = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let socket = TcpStream::connect(browser.local_addr().unwrap()).unwrap();
    assert!(agent.forward_port(socket, &ThreadId("test".into()), 8333, &AtomicBool::new(false)).is_err());
    worker.join().unwrap();
}

#[test]
fn connects_to_the_next_resolved_address_after_a_refusal() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let listening = listener.local_addr().unwrap();
    let refused = SocketAddr::new(listening.ip(), 0);
    let stream = connect_resolved([refused, listening].into_iter()).unwrap();
    assert_eq!(stream.peer_addr().unwrap(), listening);
}

fn transfer_start_params(cwd: std::path::PathBuf) -> StartParams {
    StartParams {
        project: None,
        cwd,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        side_session: false,
        account_profile: None,
        additional_folders: Vec::new(),
        model: None,
        initial_prompt: None,
        resume_native_id: None,
        fork_from_native_id: None,
        effort: None,
        service_tier: None,
        location: Location::Native,
    }
}

#[test]
fn transfer_rpc_rejects_a_connection_failure_before_sending() {
    let agent = RemoteAgent::new("http://127.0.0.1:0", "test");
    let cwd = std::env::temp_dir();
    let start = agent.start_for_transfer(
        &ProviderId("codex".into()), transfer_start_params(cwd.clone()),
    );
    let create = agent.create_worktree(
        &RemoteDirectory { cwd, location: Location::Native }, "test", None, None,
    );
    assert!(matches!(start, Err(RemoteStartError::Rejected(_))));
    assert!(matches!(create, Err(RemoteStartError::Rejected(_))));
}

#[cfg(unix)]
#[test]
fn transfer_rpc_rejects_a_path_that_cannot_be_serialized() {
    use std::os::unix::ffi::OsStringExt;

    let agent = RemoteAgent::new("invalid-origin", "test");
    let cwd = std::path::PathBuf::from(std::ffi::OsString::from_vec(vec![0xff]));
    let start = agent.start_for_transfer(
        &ProviderId("codex".into()), transfer_start_params(cwd.clone()),
    );
    let create = agent.create_worktree(
        &RemoteDirectory { cwd, location: Location::Native }, "test", None, None,
    );
    assert!(matches!(start, Err(RemoteStartError::Rejected(error)) if error.contains("UTF-8")));
    assert!(matches!(create, Err(RemoteStartError::Rejected(error)) if error.contains("UTF-8")));
}

#[test]
fn transfer_ui_rpc_read_timeout_leaves_start_outcome_uncertain() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let agent = RemoteAgent::new(format!("http://{}", listener.local_addr().unwrap()), "test");
    std::thread::scope(|scope| {
        let (done, finished) = std::sync::mpsc::channel();
        let server = scope.spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut request = [0; 64];
            assert!(stream.read(&mut request).unwrap() > 0);
            finished.recv().unwrap();
        });
        let result = agent.rpc_with_timeout::<Value>(
            "agent.start", json!({}), Duration::from_millis(100), Some(MAX_RPC_RESPONSE),
        );
        done.send(()).unwrap();
        server.join().unwrap();
        assert!(matches!(result, Err(RemoteStartError::Uncertain(_))));
    });
}

#[test]
fn delegate_rpc_waits_past_normal_timeout_and_marks_missing_response_uncertain() {
    use hisyocode_core::agent::delegate::DelegateRequest;
    use std::io::BufRead;

    for delay in [Some(IO_TIMEOUT + Duration::from_millis(150)), None] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let agent = RemoteAgent::new(format!("http://{}", listener.local_addr().unwrap()), "test");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" { break; }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut request = vec![0; length];
            reader.read_exact(&mut request).unwrap();
            let request: hisyocode_server::RpcRequest = serde_json::from_slice(&request).unwrap();
            assert_eq!(request.method, "agent.delegate");
            if let Some(delay) = delay {
                std::thread::sleep(delay);
                let body = json!({"id": request.id, "body": {"threadId": "child", "cwd": ".", "branch": null}}).to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let result = agent.delegate_child(DelegateRequest {
            parent: ThreadId("parent".into()), provider: ProviderId("codex".into()), task: "task".into(),
            model: None, location: Location::Native, cwd: std::path::PathBuf::from("."), worktree: None,
        });
        server.join().unwrap();
        if delay.is_some() {
            assert_eq!(result.unwrap().child, ThreadId("child".into()));
        } else {
            let error = result.unwrap_err();
            assert!(matches!(error, RemoteStartError::Uncertain(_)));
            assert!(error.into_delegation_error().to_string().contains("子スレッドの起動を確認できませんでした"));
        }
    }
}

#[test]
fn https_origin_uses_port_443_by_default() {
    assert_eq!(origin_parts("https://h").unwrap(), ("https", "h", "h", 443));
}

#[test]
fn transfer_ui_rejects_oversize_rpc_responses() {
    let oversized = MAX_RPC_RESPONSE + 1;
    let responses = [
        format!("HTTP/1.1 200 OK\r\nContent-Length: {oversized}\r\n\r\n").into_bytes(),
        format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n{MAX_RPC_RESPONSE:x}\r\n").into_bytes(),
        [b"HTTP/1.1 200 OK\r\n\r\n".as_slice(), &vec![b' '; oversized as usize]].concat(),
    ];
    for response in responses {
        let mut stream = std::io::Cursor::new(response);
        assert_eq!(read_response(&mut stream, Some(MAX_RPC_RESPONSE)).unwrap_err(), HttpResponseError::Other(RPC_RESPONSE_TOO_LARGE.into()));
    }
}

#[test]
fn normal_rpc_can_read_responses_larger_than_the_transfer_limit() {
    let length = MAX_RPC_RESPONSE + 1;
    let mut bytes = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{{}}").into_bytes();
    bytes.resize(bytes.len() + length as usize - 2, b' ');
    let mut response = std::io::Cursor::new(bytes);
    assert_eq!(read_response(&mut response, None).unwrap(), json!({}));
}

#[test]
fn reads_chunked_proxy_response() {
    let bytes = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"ok\r\n7\r\n\":true}\r\n0\r\n\r\n";
    let mut response = std::io::Cursor::new(bytes.to_vec());
    assert_eq!(read_response(&mut response, None).unwrap(), json!({"ok":true}));
}

#[cfg(target_os = "linux")]
#[test]
fn remote_dev_port_skips_conflicting_client_listener() {
    use super::panel::RemotePortQuery;
    use hisyocode_core::agent::{FakeAdapter, FakeScript, Supervisor};
    use hisyocode_core::session::PermissionMode;
    use hisyocode_server::{backend::MemoryBackend, pairing::OsIssuer, ws::Server};
    use std::net::Ipv6Addr;
    use std::process::{Child, Stdio};
    use std::time::SystemTime;

    // The fixture needs its own process and working directory for /proc attribution.
    if let Ok(port) = std::env::var("HISYOCODE_TEST_DEV_PORT") {
        let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, port.parse::<u16>().unwrap())).unwrap();
        println!("dev-port-fixture-ready");
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut request = BufReader::new(&mut socket);
        let mut line = String::new();
        request.read_line(&mut line).unwrap();
        assert_eq!(line, "GET /from-bridge HTTP/1.1\r\n");
        while line != "\r\n" {
            line.clear();
            assert_ne!(request.read_line(&mut line).unwrap(), 0);
        }
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nremote hello").unwrap();
        return;
    }

    struct Fixture(Child);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            self.0.wait().expect("reap dev port fixture");
        }
    }

    let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = local.local_addr().unwrap().port();
    let project = tempfile::tempdir().unwrap();
    let mut fixture = Fixture(hisyocode_core::sys::cmd(std::env::current_exe().unwrap())
        .args(["--exact", concat!(module_path!(), "::remote_dev_port_skips_conflicting_client_listener").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::")), "--nocapture"])
        .env("HISYOCODE_TEST_DEV_PORT", port.to_string())
        .current_dir(project.path()).stdout(Stdio::piped()).spawn().unwrap());
    let mut output = BufReader::new(fixture.0.stdout.take().unwrap());
    assert!(output.by_ref().lines().map(Result::unwrap).any(|line| line.contains("dev-port-fixture-ready")));

    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("remote-dev-port")))]);
    let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
        project: None,
        cwd: project.path().to_path_buf(), additional_folders: Vec::new(), model: None,
        permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
        fork_from_native_id: None, effort: None, location: Location::Native,
        side_session: false,
        account_profile: None, service_tier: None,
    }).unwrap();
    let server = Server::bind((Ipv4Addr::LOCALHOST, 0).into(), OsIssuer,
        MemoryBackend::with_supervisor(supervisor), Arc::new(SystemTime::now)).unwrap();
    let (_, token) = {
        let _links = LINK_FIXTURES.lock().unwrap();
        hisyocode_core::text::links::issue("dev port test").unwrap()
    };
    let authority = server.local_addr().to_string();
    let socket = TcpStream::connect(server.local_addr()).unwrap();
    assert!(port_tunnel::connect_client(socket, &authority, "invalid-token", &thread.0, port, true).is_err());
    let route = Route::direct(format!("http://{authority}"));
    let query = RemotePortQuery {
        agent: RemoteAgent::for_route(&route, &token, true).unwrap(),
        thread, forwards: Arc::default(),
    };
    let forwards = query.forwards.clone();
    let ports = query.read().unwrap();
    let local_url = &ports[&port];
    assert_ne!(local_url, &format!("http://127.0.0.1:{port}"));
    let mut browser = TcpStream::connect(local_url.strip_prefix("http://").unwrap()).unwrap();
    browser.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    browser.write_all(b"GET /from-bridge HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    let mut response = String::new();
    browser.read_to_string(&mut response).unwrap();
    assert!(response.ends_with("\r\n\r\nremote hello"), "{response:?}");
    assert!(fixture.0.wait().unwrap().success());
    local.set_nonblocking(true).unwrap();
    assert_eq!(local.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    drop(forwards);
}

#[test]
fn remote_sidebar_keeps_one_row_for_a_switched_pin() {
    let mut old = window("old", 0, false, Vec::new()).0;
    let mut current = window("current", 0, false, Vec::new()).0;
    let anchor = ThreadKey::of_agent(&old);
    let mut meta = hisyocode_core::threads::MetaStore::default();
    meta.pin(anchor.clone(), 1);
    old.sidebar = Some(ThreadSidebarState::new(anchor.clone(), &meta, &Default::default(), None, 0));
    current.sidebar = Some(ThreadSidebarState::new(anchor, &meta, &Default::default(), None, 0));
    let other = window("other", 0, false, Vec::new()).0;
    let rows = [old, other, current];
    assert_eq!(sidebar_threads(&rows).map(|info| info.thread_id.0.as_str()).collect::<Vec<_>>(), ["other", "current"]);
}

#[gpui::test]
fn remote_pin_and_read_state_drives_sidebar_and_retries_disconnected_edits(cx: &mut gpui::TestAppContext) {
    use std::io::{BufRead, BufReader};
    use hisyocode_core::threads::MetaStore;
    use hisyocode_core::ui_prefs::ThreadReads;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let remote = Remote { id: "pc".into(), name: "PC".into(),
        origin: format!("http://{address}"), token: "test".into(), routes: Vec::new() };
    let make_info = |id: &str, pin, unread| {
        let mut info = window(id, 0, false, Vec::new()).0;
        let key = ThreadKey::of_agent(&info);
        let mut store = MetaStore::default();
        let mut reads = ThreadReads::default();
        let read = reads.0.entry(key.clone()).or_default();
        read.observed = Some((30, 2));
        read.mark(unread);
        if let Some(pin) = pin {
            store.threads.entry(key.clone()).or_default().pin = Some(pin);
        }
        info.sidebar = Some(ThreadSidebarState::new(key, &store, &reads, None, 0));
        info
    };
    let first = ThreadKey("@pc:a".into());
    let second = ThreadKey("@pc:b".into());
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = crate::root::RootView::with_sessions(Vec::new());
        let mut panel = RemotePanel::new(remote);
        panel.panel.threads = vec![make_info("a", Some(1), true), make_info("b", Some(0), false)];
        panel.panel.locations = vec![Location::Native];
        panel.state = RemoteState::Connected;
        panel.next_version_ms = 100;
        root.remotes.push(panel);
        root.sync_remote_sidebar_reads("pc");
        root
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("thread-unread-@pc:a").is_some());
    view.update(cx, |root, _| {
        assert_eq!(root.visible_sidebar_keys(), [second.clone(), first.clone()]);
        root.move_thread_pin(&first, -1).unwrap();
        root.set_thread_pin(&second, false).unwrap();
        root.mark_thread_unread(&second, true);
        root.select_key(&first);
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let failed_poll = view.update(cx, |root, _| root.remotes[0].begin_poll(0, false).unwrap());
    let generation = failed_poll.generation;
    // Keep the test's port reserved while forcing the first RPC to lose its connection.
    let disconnect = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket.shutdown(std::net::Shutdown::Both).unwrap();
        listener
    });
    let mut failed = failed_poll.fetch();
    let listener = disconnect.join().unwrap();
    assert!(failed.snapshot.is_err());
    view.update(cx, |root, _| {
        let panel = &mut root.remotes[0];
        assert_eq!(failed.retry.len(), 4);
        panel.queue_sidebar_change(ThreadId("missing".into()), SidebarChange::Pin(ThreadPin::Pin));
        assert!(panel.restore_sidebar_changes(&mut failed).is_none());
        assert!(panel.finish_poll(generation, failed.snapshot, 0, false));
        assert!(!panel.connected());
        // A stale sidebar cannot overwrite local marks waiting for a retry.
        root.sync_remote_sidebar_reads("pc");
        assert!(!root.thread_unread(&first));
        assert!(root.thread_unread(&second));
    });
    let poll = view.update(cx, |root, _| root.remotes[0].begin_poll(1_000, false).unwrap());
    let expected = [
        ("agent.pinThread", json!({ "threadId": "a", "pin": { "action": "relative", "target": "codex/b", "after": false } }), json!({})),
        ("agent.pinThread", json!({ "threadId": "b", "pin": { "action": "unpin" } }), json!({})),
        ("agent.setThreadRead", json!({ "threadId": "b", "observed": [30, 2], "unread": true }), json!({})),
        ("agent.setThreadRead", json!({ "threadId": "a", "observed": [30, 2], "unread": false }), json!({})),
        ("agent.pinThread", json!({ "threadId": "missing", "pin": { "action": "pin" } }), json!({"error": "corrupt threads file"})),
        ("agent.list", json!({}), json!([make_info("a", Some(0), false), make_info("b", None, true)])),
        ("agent.providers", json!({}), json!([])),
        ("agent.locations", json!({}), json!({ "locations": [Location::Native] })),
        ("agent.eventsBatch", json!(null), json!({})),
        ("agent.usage", json!({}), json!([])),
        ("app.version", json!({}), json!({ "version": "0.9.119", "updatable": false })),
    ];
    let listener_thread = std::thread::spawn(move || {
        for (method, body, result) in expected {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap();
                }
                if line == "\r\n" { break; }
            }
            let mut payload = vec![0; length];
            reader.read_exact(&mut payload).unwrap();
            let request: hisyocode_server::RpcRequest = serde_json::from_slice(&payload).unwrap();
            assert_eq!(request.method, method);
            if !body.is_null() { assert_eq!(request.body, body); }
            let reply = if let Some(error) = result.get("error") {
                json!({ "id": request.id, "error": error })
            } else {
                json!({ "id": request.id, "body": result })
            }.to_string();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).unwrap();
        }
    });
    let generation = poll.generation;
    let mut result = poll.fetch();
    listener_thread.join().unwrap();
    view.update(cx, |root, cx| {
        assert_eq!(root.remotes[0].restore_sidebar_changes(&mut result).as_deref(), Some("corrupt threads file"));
        assert!(root.remotes[0].sidebar_changes.is_empty());
        assert!(root.remotes[0].finish_poll(generation, result.snapshot, 1_000, false));
        root.sync_remote_sidebar_reads("pc");
        assert_eq!(root.remote_sidebar_state(&first).unwrap().pin, Some(0));
        assert_eq!(root.remote_sidebar_state(&second).unwrap().pin, None);
        assert!(!root.thread_unread(&first));
        assert!(root.thread_unread(&second));
        cx.notify();
    });
}

#[test]
fn remote_pin_moves_replay_in_flight_and_queued_edits() {
    let mut root = crate::root::RootView::with_sessions(Vec::new());
    let mut panel = RemotePanel::new(Remote {
        id: "pc".into(), name: "PC".into(), origin: "http://127.0.0.1:0".into(), token: "test".into(),
        routes: Vec::new(),
    });
    for (rank, id) in ["a", "b", "c", "d"].into_iter().enumerate() {
        let mut info = window(id, 0, false, Vec::new()).0;
        let key = ThreadKey::of_agent(&info);
        let mut store = hisyocode_core::threads::MetaStore::default();
        store.pin(key.clone(), rank as u64);
        store.threads.get_mut(&key).unwrap().pin = Some(rank as u32);
        info.sidebar = Some(ThreadSidebarState::new(key, &store, &Default::default(), None, 0));
        panel.panel.threads.push(info);
    }
    let keys = panel.effective_pins();
    root.remotes.push(panel);
    root.move_thread_pin(&keys[3], -1).unwrap();
    let mut poll = root.remotes[0].begin_poll(0, false).unwrap();
    root.move_thread_pin(&keys[3], -1).unwrap();
    // The host saved the first move, then the list request failed.
    let panel = &mut root.remotes[0];
    let mut failed = RemotePollResult {
        snapshot: Err("list failed".into()), retry: Vec::new(), rejection: None,
        saved_pin_changes: std::mem::take(&mut poll.sidebar_changes),
    };
    panel.restore_sidebar_changes(&mut failed);
    panel.finish_poll(poll.generation, failed.snapshot, 0, false);
    root.move_thread_pin(&keys[3], -1).unwrap();
    assert_eq!(root.remotes[0].effective_pins(), [keys[3].clone(), keys[0].clone(), keys[1].clone(), keys[2].clone()]);
    assert!(matches!(&root.remotes[0].sidebar_changes[..],
        [(_, SidebarChange::Pin(ThreadPin::Relative { target: b, after: false })),
         (_, SidebarChange::Pin(ThreadPin::Relative { target: a, after: false }))]
         if b.0 == "codex/b" && a.0 == "codex/a"));
}

#[gpui::test]
fn remote_visible_already_read_marker_does_not_clear_manual_unread(cx: &mut gpui::TestAppContext) {
    let id = ThreadId("seen".into());
    let key = ThreadKey("@pc:seen".into());
    let info = |marker, unread| {
        let mut info = window("seen", 0, false, Vec::new()).0;
        let host_key = ThreadKey::of_agent(&info);
        let mut reads = hisyocode_core::ui_prefs::ThreadReads::default();
        let read = reads.0.entry(host_key.clone()).or_default();
        read.observed = Some(marker);
        read.mark(unread);
        info.sidebar = Some(ThreadSidebarState::new(host_key, &Default::default(), &reads, None, 0));
        info
    };
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = crate::root::RootView::with_sessions(Vec::new());
        let mut panel = RemotePanel::new(Remote {
            id: "pc".into(), name: "PC".into(), origin: "http://127.0.0.1:0".into(), token: "test".into(),
            routes: Vec::new(),
        });
        panel.panel.threads.push(info((30, 1), false));
        root.remotes.push(panel);
        root.select_key(&key);
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.update(cx, |root, cx| {
        root.sync_remote_sidebar_reads("pc");
        assert!(root.remotes[0].last_sidebar_read(&id).is_none());
        root.remotes[0].panel.threads[0] = info((30, 1), true);
        root.sync_remote_sidebar_reads("pc");
        assert!(root.thread_unread(&key));
        assert!(root.remotes[0].sidebar_changes.is_empty());
        use hisyocode_core::desktop::notify::{Activity, Kind};
        let activity = Activity { at: 31, seq: 1, kind: Kind::Completed };
        root.observe_thread_activity([(key.clone(), Some(activity), "会話".into())], false, cx);
        root.sync_remote_sidebar_reads("pc");
        assert!(!root.thread_unread(&key));
        root.remotes[0].panel.threads[0] = info((31, 1), true);
        root.sync_remote_sidebar_reads("pc");
        assert!(root.thread_unread(&key));
        assert!(root.remotes[0].sidebar_changes.is_empty());
    });
}

#[gpui::test]
fn remote_visible_unread_acknowledges_new_poll_and_reconnect_but_keeps_manual_unread(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::threads::MetaStore;
    use hisyocode_core::ui_prefs::ThreadReads;

    let id = ThreadId("opened".into());
    let key = ThreadKey("@pc:opened".into());
    let make_info = |seen, observed, manual| {
        let mut info = window(&id.0, 0, false, Vec::new()).0;
        let key = ThreadKey::of_agent(&info);
        let mut reads = ThreadReads::default();
        let read = reads.0.entry(key.clone()).or_default();
        read.observed = seen;
        read.mark(manual);
        read.observed = observed;
        info.sidebar = Some(ThreadSidebarState::new(key, &MetaStore::default(), &reads, None, 0));
        info
    };
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = crate::root::RootView::with_sessions(Vec::new());
        let mut panel = RemotePanel::new(Remote {
            id: "pc".into(), name: "PC".into(), origin: "http://127.0.0.1:0".into(), token: "test".into(),
            routes: Vec::new(),
        });
        panel.panel.threads.push(window(&id.0, 0, false, Vec::new()).0);
        root.remotes.push(panel);
        root.select_key(&key);
        root
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.update(cx, |root, cx| {
        use hisyocode_core::desktop::notify::{Activity, Kind};
        root.sync_remote_sidebar_reads("pc");
        assert!(root.remotes[0].sidebar_changes.is_empty());
        let first = Activity { at: 30, seq: 2, kind: Kind::Completed };
        let first_marker = Some(first.marker());
        root.remotes[0].panel.threads[0] = make_info(None, first_marker, false);
        root.observe_thread_activity([(key.clone(), Some(first), "会話".into())], false, cx);
        root.sync_remote_sidebar_reads("pc");
        root.sync_remote_sidebar_reads("pc");
        assert!(!root.thread_unread(&key));
        assert_eq!(root.remotes[0].sidebar_changes.len(), 1);
        assert_eq!(root.remotes[0].last_sidebar_read(&id), Some((false, first_marker)));

        root.remotes[0].sidebar_changes.clear();
        let second = Activity { at: 31, seq: 1, kind: Kind::Completed };
        let second_marker = Some(second.marker());
        root.remotes[0].panel.threads[0] = make_info(second_marker, second_marker, true);
        root.observe_thread_activity([(key.clone(), Some(second), "会話".into())], false, cx);
        root.sync_remote_sidebar_reads("pc");
        assert!(root.thread_unread(&key));
        assert!(root.remotes[0].sidebar_changes.is_empty());
    });
}

#[gpui::test]
fn remote_unread_keeps_client_activity_when_host_marker_is_older(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::desktop::notify::{Activity, Kind};
    let key = ThreadKey("@pc:response".into());
    let view = cx.new(|_| {
        let mut root = crate::root::RootView::with_sessions(Vec::new());
        let mut panel = RemotePanel::new(Remote {
            id: "pc".into(), name: "PC".into(), origin: "http://127.0.0.1:0".into(), token: "test".into(),
            routes: Vec::new(),
        });
        let mut info = window("response", 0, false, Vec::new()).0;
        info.sidebar = Some(ThreadSidebarState::new(ThreadKey::of_agent(&info), &Default::default(), &Default::default(), None, 0));
        panel.panel.threads.push(info);
        root.remotes.push(panel);
        root
    });
    view.update(cx, |root, cx| {
        root.observe_thread_activity([(key.clone(), None, "会話".into())], true, cx);
        let activity = Activity { at: u64::MAX, seq: 1, kind: Kind::Completed };
        root.observe_thread_activity([(key.clone(), Some(activity), "会話".into())], false, cx);
        root.sync_remote_sidebar_reads("pc");
        assert!(root.thread_unread(&key));
        assert!(!root.remote_sidebar_state(&key).unwrap().unread);
        assert!(root.remotes[0].sidebar_changes.is_empty());
    });
}

#[test]
fn remote_sidebar_drops_auth_rejections_and_keeps_saved_moves_when_list_fails() {
    use std::io::BufRead;
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut panel = RemotePanel::new(Remote {
        id: "pc".into(), name: "PC".into(), origin: format!("http://{}", listener.local_addr().unwrap()),
        token: "test".into(),
        routes: Vec::new(),
    });
    panel.queue_sidebar_change(ThreadId("a".into()), SidebarChange::Pin(ThreadPin::Unpin));
    panel.queue_sidebar_change(ThreadId("b".into()), SidebarChange::Pin(ThreadPin::Relative {
        target: ThreadKey("codex/a".into()), after: false,
    }));
    let poll = panel.begin_poll(0, false).unwrap();
    let server = std::thread::spawn(move || {
        for (method, status, response) in [
            ("agent.pinThread", 401, r#"{"error":"unauthorized"}"#),
            ("agent.pinThread", 200, r#"{"id":"1","body":{}}"#),
            ("agent.list", 502, "<h1>Bad Gateway</h1>"),
        ] {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap();
                }
                if line == "\r\n" { break; }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["method"], method);
            if let Err(error) = write!(socket, "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\n\r\n{response}", response.len()) {
                assert!(matches!(error.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted), "unexpected socket write error: {error}");
            }
        }
    });
    let mut result = poll.fetch();
    assert!(result.snapshot.is_err());
    let rejection = panel.restore_sidebar_changes(&mut result).unwrap();
    assert!(rejection.contains("HTTP 401"));
    assert!(panel.sidebar_changes.is_empty());
    assert_eq!(panel.saved_pin_changes.len(), 1);
    server.join().unwrap();
}

fn window(
    id: &str,
    pending: usize,
    truncated: bool,
    events: Vec<(u64, AgentEvent)>,
) -> (ThreadInfo, Result<EventWindow, String>) {
    let thread_id = ThreadId(id.into());
    let info = ThreadInfo {
        parent: None,
        delegated: false,
        account_profile: None,
        thread_id: thread_id.clone(),
        provider: ProviderId("codex".into()),
        native_session_id: None,
        status: SessionStatus::Idle,
        pending_approvals_count: pending,
        started_at_ms: 0,
        location: Location::Native,
        supports_images: false,
        prompt_title: None,
        available_commands: None, sidebar: None,
        last_outcome: None,
    };
    let events = events
        .into_iter()
        .map(|(seq, event)| ThreadEvent {
            thread_id: thread_id.clone(),
            seq,
            at_ms: seq,
            event,
        })
        .collect();
    (info, Ok(EventWindow { events, truncated }))
}

fn turn(id: &str) -> AgentEvent {
    AgentEvent::TurnStarted { turn_id: id.into() }
}

#[gpui::test]
fn remote_transcript_find_navigates_and_highlights(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{ItemKind, ItemPhase};
    let mut panel = RemotePanel::new(Remote {
        id: "pc".into(),
        name: "PC".into(),
        origin: "http://localhost".into(),
        token: String::new(),
        routes: Vec::new(),
    });
    let mut events = vec![(1, turn("turn"))];
    for index in 0..40 {
        let (kind, text) = match index {
            0 => (ItemKind::Reasoning, "最初の検索対象"),
            25 => (ItemKind::AgentMessage, "次の検索対象"),
            _ => (ItemKind::AgentMessage, "別の発言"),
        };
        events.push((index + 2, AgentEvent::Item {
            turn_id: "turn".into(), item_id: index.to_string(), phase: ItemPhase::Completed,
            kind, text: text.into(), exit_code: None, outcome: None,
        }));
    }
    let history = panel.history_worker.lock().unwrap()
        .apply("pc", vec![window("remote-find", 0, false, events)]);
    assert!(panel.finish_poll(panel.generation, Ok(RemoteSnapshot {
        agent: None,
        app_version: None,
        catalog: None, models: None, history, usage: None,
    }), 0, false));
    let thread = ThreadId("remote-find".into());
    let turn = panel.session(&thread).unwrap().turns[0].index;
    let key = panel.key(&thread);
    let mut root = crate::root::RootView::with_sessions(Vec::new());
    root.remotes.push(panel);
    root.select_key(&key);
    crate::root::assert_displayed_transcript_find(cx, root, (turn, 0), (turn, 25));
}

fn approval(id: &str) -> AgentEvent {
    AgentEvent::Approval {
        request: ApprovalRequest {
            id: id.into(),
            turn_id: "turn".into(),
            item_id: None,
            kind: ApprovalKind::Command {
                command: "test".into(),
                cwd: String::new(),
            },
            detail: None, reason: None, diff: None,
        },
    }
}

fn poll_snapshot(history: RemoteHistoryDiff) -> RemoteSnapshot {
    RemoteSnapshot { agent: None, app_version: None, catalog: None, models: None, usage: None, history }
}

fn empty_snapshot() -> RemoteSnapshot {
    poll_snapshot(RemoteHistoryWorker::default().apply("pc", Vec::new()))
}

fn poll_panel(routes: Vec<Route>) -> RemotePanel {
    let mut panel = RemotePanel::new(Remote {
        id: "pc".into(), name: "PC".into(), origin: "http://localhost:1".into(), token: "token".into(), routes,
    });
    panel.state = RemoteState::Connected;
    panel
}

#[test]
fn an_unchanged_poll_does_not_invalidate_the_sidebar() {
    let mut panel = poll_panel(Vec::new());
    let mut worker = RemoteHistoryWorker::default();
    let first = worker.apply("pc", vec![window("a", 0, false, vec![(1, turn("turn"))])]);
    assert!(panel.finish_poll(panel.generation, Ok(poll_snapshot(first)), 0, false));
    let revision = panel.sidebar_revision;
    let same = worker.apply("pc", vec![window("a", 0, false, Vec::new())]);
    panel.finish_poll(panel.generation, Ok(poll_snapshot(same)), 1_000, false);
    assert_eq!(panel.sidebar_revision, revision);
    let mut running = window("a", 0, false, Vec::new());
    running.0.status = SessionStatus::Running;
    let running = worker.apply("pc", vec![running]);
    panel.finish_poll(panel.generation, Ok(poll_snapshot(running)), 2_000, false);
    assert_ne!(panel.sidebar_revision, revision);
}

#[test]
fn a_failed_model_read_keeps_the_previous_catalog() {
    let mut panel = poll_panel(Vec::new());
    panel.models.revision = 3;
    panel.models.refreshing = false;
    let models = panel.models.clone();
    let mut snapshot = empty_snapshot();
    snapshot.models = Some(Err("一時的な失敗".into()));
    panel.finish_poll(panel.generation, Ok(snapshot), 0, false);
    assert_eq!(panel.models, models);
}

#[test]
fn a_pc_is_disconnected_only_after_every_route_failed() {
    let route = |port: u16| Route::Url { kind: hisyocode_core::text::links::UrlRouteKind::Lan, origin: format!("http://127.0.0.1:{port}") };
    let mut panel = poll_panel(vec![route(1), route(2)]);
    let revision = panel.sidebar_revision;
    let first = panel.begin_poll(0, false).unwrap();
    assert!(first.route == route(1));
    panel.finish_poll(panel.generation, Err("切断".into()), 0, false);
    assert!(panel.connected());
    assert_eq!(panel.sidebar_revision, revision);
    assert!(panel.connected_route() == Some(&route(1)));

    let second = panel.begin_poll(0, false).expect("次の経路をすぐ試す");
    assert!(second.route == route(2) && second.reconnect);
    panel.finish_poll(panel.generation, Err("切断".into()), 0, false);
    assert!(!panel.connected());
    assert_ne!(panel.sidebar_revision, revision);

    let mut panel = poll_panel(vec![route(1), route(2)]);
    panel.begin_poll(0, false).unwrap();
    panel.finish_poll(panel.generation, Err("切断".into()), 0, false);
    panel.begin_poll(0, false).unwrap();
    panel.finish_poll(panel.generation, Ok(empty_snapshot()), 0, false);
    assert!(panel.connected() && panel.uses_route(&route(2)));
    assert!(!panel.begin_poll(1_000, false).unwrap().reconnect);
}

#[test]
fn announce_remote_turns_and_confirmation_ids_after_reconnect() {
    use hisyocode_core::agent::TurnOutcome;
    let mut root = crate::root::RootView::with_sessions(Vec::new());
    root.fill.prefs.screen_reader_announce = true;
    root.remotes.push(RemotePanel::new(Remote {
        id: "pc".into(), name: "PC".into(), origin: "http://localhost".into(), token: String::new(),
        routes: Vec::new(),
    }));
    let mut worker = RemoteHistoryWorker::default();
    let mut apply = |root: &mut crate::root::RootView, windows: Vec<(ThreadInfo, _)>| {
        if root.remotes[0].has_history && !root.remotes[0].connected() {
            let threads = windows.iter().map(|(info, _)| info.clone()).collect::<Vec<_>>();
            assert!(worker.cursors(&threads, true).iter().all(|cursor| cursor.since_seq == 0));
        }
        let mut history = worker.apply("pc", windows);
        let notices = std::mem::take(&mut history.turn_notices);
        let panel = &mut root.remotes[0];
        assert!(panel.finish_poll(panel.generation, Ok(RemoteSnapshot {
            agent: None,
            app_version: None, catalog: None, models: None, history, usage: None,
        }), 0, false));
        root.sync_turn_announcements(notices);
    };
    let status = |mut window: (ThreadInfo, Result<EventWindow, String>), status| {
        window.0.status = status;
        window.0.prompt_title = Some(window.0.thread_id.0.clone());
        window
    };
    apply(&mut root, vec![
        status(window("done", 0, false, vec![(1, turn("turn"))]), SessionStatus::Running),
        status(window("failed", 0, false, vec![(1, turn("turn"))]), SessionStatus::Running),
        status(window("same", 1, false, vec![(1, turn("turn")), (2, approval("a"))]), SessionStatus::WaitingApproval),
        status(window("changed", 1, false, vec![(1, turn("turn")), (2, approval("a"))]), SessionStatus::WaitingApproval),
    ]);
    assert!(root.fill.screen_reader.sent.is_empty());

    let panel = &mut root.remotes[0];
    assert!(panel.finish_poll(panel.generation, Err("disconnected".into()), 1, false));
    root.sync_announce();
    assert!(root.fill.screen_reader.sent.is_empty());

    let finish = |outcome| AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome };
    apply(&mut root, vec![
        status(window("done", 0, false, vec![(1, turn("turn")), (2, finish(TurnOutcome::Completed))]), SessionStatus::Idle),
        status(window("failed", 0, false, vec![(1, turn("turn")), (3, finish(TurnOutcome::Failed { message: "test".into() }))]), SessionStatus::Idle),
        status(window("same", 1, false, vec![(1, turn("turn")), (2, approval("a"))]), SessionStatus::WaitingApproval),
        status(window("changed", 1, false, vec![
            (1, turn("turn")), (2, approval("a")),
            (3, AgentEvent::ApprovalResolved { approval_id: "a".into(), decision: None }),
            (4, approval("b")),
        ]), SessionStatus::WaitingApproval),
        status(window("new", 0, false, vec![(4, turn("turn"))]), SessionStatus::Running),
    ]);
    assert_eq!(root.fill.screen_reader.sent, [
        "done、終わりました", "failed、失敗しました",
        "changed、確認が必要です", "new、作業を始めました",
    ]);
}

#[test]
fn announce_first_running_remote_thread_after_empty_listing() {
    let mut root = crate::root::RootView::with_sessions(Vec::new());
    root.fill.prefs.screen_reader_announce = true;
    root.remotes.push(RemotePanel::new(Remote {
        id: "pc".into(), name: "PC".into(), origin: "http://localhost".into(), token: String::new(),
        routes: Vec::new(),
    }));
    root.sync_announce();

    let mut first_thread = window("first", 0, false, vec![(1, turn("t1"))]);
    first_thread.0.status = SessionStatus::Running;
    first_thread.0.prompt_title = Some("最初の会話".into());
    let mut worker = RemoteHistoryWorker::default();
    for (now, windows) in [vec![], vec![first_thread]].into_iter().enumerate() {
        let mut snapshot = RemoteSnapshot {
            agent: None,
            app_version: None, catalog: None, models: None, usage: None,
            history: worker.apply("pc", windows),
        };
        let notices = RemotePanel::take_turn_notices(&mut snapshot);
        let panel = &mut root.remotes[0];
        assert!(panel.finish_poll(panel.generation, Ok(snapshot), now as u64, false));
        root.sync_turn_announcements(notices);
    }
    assert_eq!(root.fill.screen_reader.sent, ["最初の会話、作業を始めました"]);
}

#[test]
fn history_diffs_keep_thread_and_approval_order_and_replace_truncated_windows() {
    let mut worker = RemoteHistoryWorker::default();
    let a = ThreadId("a".into());
    let b = ThreadId("b".into());
    let initial = worker.apply(
        "pc",
        vec![
            window(
                "b",
                2,
                false,
                vec![(1, turn("turn")), (2, approval("z")), (3, approval("a"))],
            ),
            window("a", 1, false, vec![(1, approval("middle"))]),
        ],
    );
    assert_eq!(
        initial
            .threads
            .iter()
            .map(|info| &info.thread_id)
            .collect::<Vec<_>>(),
        [&b, &a]
    );
    assert_eq!(
        initial
            .pending
            .iter()
            .map(|(_, request)| request.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "z", "middle"]
    );
    assert_eq!(initial.changed[&b].latest_turn_id.as_deref(), Some("turn"));
    assert_eq!(initial.changed[&b].session.id.0, "@pc:b");
    let activity = initial.changed[&b].activity.unwrap();
    assert_eq!(activity.seq, 3);
    assert_eq!(activity.kind, hisyocode_core::desktop::notify::Kind::Approval);
    assert_eq!(worker.cursor(&b), 3);

    let unchanged = worker.apply(
        "pc",
        vec![window("b", 2, false, vec![]), window("a", 1, false, vec![])],
    );
    assert!(unchanged.changed.is_empty());
    assert_eq!(unchanged.pending, initial.pending);

    let appended = worker.apply(
        "pc",
        vec![window(
            "b",
            1,
            false,
            vec![(
                4,
                AgentEvent::ApprovalResolved {
                    approval_id: "a".into(),
                    decision: None,
                },
            )],
        )],
    );
    assert_eq!(appended.removed, [a]);
    assert_eq!(appended.pending[0].1.id, "z");
    assert_eq!(appended.changed[&b].latest_turn_id.as_deref(), Some("turn"));
    assert_eq!(worker.cursor(&b), 4);

    let truncated = worker.apply("pc", vec![window("b", 1, true, vec![(9, turn("tail"))])]);
    assert!(truncated.pending.is_empty());
    assert_eq!(
        truncated.changed[&b].latest_turn_id.as_deref(),
        Some("tail")
    );
    assert_eq!(worker.cursor(&b), 9);
    assert_eq!(truncated.changed[&b].session.turns.len(), 1);

    let mut renamed = window("b", 0, false, vec![]);
    renamed.0.prompt_title = Some("名前を変更".into());
    let renamed = worker.apply("pc", vec![renamed]);
    assert_eq!(
        renamed.changed[&b].session.title.as_deref(),
        Some("名前を変更")
    );
    assert_eq!(renamed.changed[&b].latest_turn_id.as_deref(), Some("tail"));

    let empty_window = worker.apply("pc", vec![window("b", 0, true, vec![])]);
    assert!(empty_window.changed[&b].latest_turn_id.is_none());
    assert_eq!(worker.cursor(&b), 0);
}

#[test]
fn reconnect_replays_full_windows_and_relink_rejects_old_poll() {
    let remote = Remote {
        id: "pc".into(),
        name: "PC".into(),
        origin: "http://localhost".into(),
        token: String::new(),
        routes: Vec::new(),
    };
    let mut panel = RemotePanel::new(remote.clone());
    let generation = panel.generation;
    let thread = ThreadId("b".into());
    let poll = panel.begin_poll(0, false).unwrap();
    let history = poll.history_worker.lock().unwrap().apply(
        "pc",
        vec![window(
            "b",
            1,
            false,
            vec![
                (1, turn("turn")),
                (2, AgentEvent::Usage { usage: TokenUsage { input: 8, ..TokenUsage::default() } }),
                (3, approval("a")),
            ],
        )],
    );
    assert!(panel.finish_poll(
        generation,
        Ok(RemoteSnapshot {
            agent: None,
            app_version: None,
            catalog: None,
            models: None,
            history,
            usage: None,
        }),
        0,
        false
    ));
    assert!(panel.begin_poll(1_000, false).is_some());
    assert!(panel.finish_poll(generation, Err("切断".into()), 1_000, false));
    assert!(!panel.connected());
    assert_eq!(panel.panel.last_error.as_deref(), Some("切断"));
    let cached = panel.session_ref(&thread).unwrap();
    assert_eq!(panel.usage_history(&thread).unwrap().tokens().input, 8);
    assert_eq!(panel.panel.pending[0].1.id, "a");
    assert!(panel.begin_poll(1_999, false).is_none());
    let reconnect = panel.begin_poll(2_000, false).unwrap();
    let history = {
        let mut worker = reconnect.history_worker.lock().unwrap();
        assert_eq!(worker.cursor(&thread), 3);
        let replacement = window("b", 0, false, vec![(1, turn("new"))]);
        let cursors = worker.cursors(std::slice::from_ref(&replacement.0), reconnect.reconnect);
        assert_eq!(cursors[0].since_seq, 0);
        worker.apply("pc", vec![replacement])
    };
    let snapshot = RemoteSnapshot {
        agent: None,
        app_version: None,
        catalog: None,
        models: None,
        history,
        usage: None,
    };
    assert!(panel.finish_poll(generation, Ok(snapshot), 2_000, false));
    assert!(panel.connected());
    assert!(panel.panel.last_error.is_none());
    assert!(!Arc::ptr_eq(&cached, &panel.session_ref(&thread).unwrap()));
    assert!(panel.panel.pending.is_empty());
    assert_eq!(panel.usage_history(&thread).unwrap().tokens().input, 0);
    assert_eq!(panel.latest_turn_id(&thread).as_deref(), Some("new"));

    let mut relinked = RemotePanel::new(remote);
    let current = relinked.begin_poll(0, false).unwrap();
    let stale = poll
        .history_worker
        .lock()
        .unwrap()
        .apply("pc", vec![window("b", 0, false, vec![(2, turn("old"))])]);
    assert!(!relinked.finish_poll(
        generation,
        Ok(RemoteSnapshot {
            agent: None,
            app_version: None,
            catalog: None,
            models: None,
            history: stale,
            usage: None,
        }),
        3_000,
        false
    ));
    assert!(!relinked.finish_poll(generation, Err("old".into()), 3_000, false));
    assert!(relinked.refreshing);
    assert!(relinked.session(&thread).is_none());
    assert!(relinked.panel.last_error.is_none());
    assert_eq!(current.history_worker.lock().unwrap().cursor(&thread), 0);
}

#[test]
fn remote_plan_resolution_survives_reconnect_and_truncated_history_without_replaying() {
    let thread = ThreadId("plan".into());
    let AgentEvent::Approval { mut request } = approval("exit") else { unreachable!() };
    request.kind = ApprovalKind::Other { summary: "ExitPlanMode".into() };
    let pending = || AgentEvent::Approval { request: request.clone() };
    let accepted = || AgentEvent::ApprovalResolved {
        approval_id: request.id.clone(), decision: Some(ApprovalDecision::AcceptForSession),
    };

    for truncated in [false, true] {
        let mut worker = RemoteHistoryWorker::default();
        let initial = worker.apply("pc", vec![window("plan", 1, false, vec![
            (1, pending()), (2, accepted()), (3, pending()),
        ])]);
        assert!(initial.resolved_exit_plans.is_empty());
        assert_eq!(initial.pending.len(), 1);

        let events = if truncated {
            vec![(5, accepted())]
        } else {
            vec![(1, pending()), (2, accepted()), (3, pending()), (4, accepted())]
        };
        let replay = window("plan", 0, truncated, events);
        assert_eq!(worker.cursors(std::slice::from_ref(&replay.0), true)[0].since_seq, 0);
        let diff = worker.apply("pc", vec![replay.clone()]);
        assert_eq!(diff.resolved_exit_plans, [thread.clone()]);
        assert!(diff.pending.is_empty());
        worker.cursors(std::slice::from_ref(&replay.0), true);
        assert!(worker.apply("pc", vec![replay]).resolved_exit_plans.is_empty());
    }
}

#[test]
fn history_keeps_failed_thread_and_applies_the_other_window() {
    let mut worker = RemoteHistoryWorker::default();
    let a = ThreadId("a".into());
    let b = ThreadId("b".into());
    worker.apply("pc", vec![window("a", 1, false, vec![(1, approval("a1"))])]);
    let mut failed = window("a", 1, false, vec![]);
    failed.1 = Err("履歴を取得できません".into());
    let diff = worker.apply("pc", vec![failed, window("b", 0, false, vec![(1, turn("b1"))])]);
    assert_eq!(diff.threads.iter().map(|info| &info.thread_id).collect::<Vec<_>>(), [&a, &b]);
    assert!(diff.removed.is_empty());
    assert!(!diff.changed.contains_key(&a));
    assert!(diff.changed.contains_key(&b));
    assert_eq!(diff.pending.len(), 1);
    assert_eq!(diff.pending[0].0, a);
    assert_eq!(diff.pending[0].1.id, "a1");
    assert_eq!(worker.cursor(&a), 1);

    let retry = window("a", 0, false, vec![(1, turn("a2"))]);
    assert_eq!(worker.cursors(std::slice::from_ref(&retry.0), true)[0].since_seq, 0);
    let diff = worker.apply("pc", vec![(retry.0.clone(), Err("一時的な失敗".into()))]);
    assert!(diff.changed.is_empty());
    assert_eq!(worker.cursors(std::slice::from_ref(&retry.0), false)[0].since_seq, 0);
    let diff = worker.apply("pc", vec![retry]);
    assert_eq!(diff.changed[&a].latest_turn_id.as_deref(), Some("a2"));
    assert!(diff.pending.is_empty());
}

#[test]
fn history_incremental_append_matches_full_replay() {
    use hisyocode_core::agent::{ApprovalDecision, ItemKind, ItemPhase};

    let cmd = |phase| AgentEvent::Item {
        turn_id: "turn".into(), item_id: "cmd".into(), phase,
        kind: ItemKind::Command, text: "test".into(), exit_code: None, outcome: None,
    };
    let usage = |input| AgentEvent::Usage {
        usage: TokenUsage { input, output: 2, ..TokenUsage::default() },
    };
    let mut request = approval("a");
    if let AgentEvent::Approval { request } = &mut request {
        request.item_id = Some("cmd".into());
    }
    let events = vec![
        AgentEvent::Started { native_session_id: "native".into(), model: "model".into() },
        turn("turn"),
        cmd(ItemPhase::Started),
        AgentEvent::Delta {
            turn_id: "turn".into(), item_id: "cmd".into(),
            stream: DeltaStream::CommandOutput, text: "out".into(),
        },
        usage(5),
        request,
        approval("b"),
        AgentEvent::ApprovalResolved { approval_id: "a".into(), decision: Some(ApprovalDecision::Decline) },
        cmd(ItemPhase::Completed),
        usage(8),
        AgentEvent::ReportedUsage { records: vec![ReportedUsage {
            request: None, model: "reported".into(), usage: TokenUsage { input: 3, ..TokenUsage::default() },
            cost_usd: Some(1.into()), service_tier: None,
        }] },
        AgentEvent::RateLimits { snapshot: RateLimitSnapshot { windows: vec![], plan: Some("plus".into()) } },
        AgentEvent::ApprovalResolved { approval_id: "b".into(), decision: None },
        AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
        turn("next"),
        usage(13),
        AgentEvent::TurnReverted { before_turn_id: "next".into(), native_session_id: None },
        turn("replacement"),
        usage(21),
    ].into_iter().enumerate().map(|(i, event)| (i as u64 + 1, event)).collect::<Vec<_>>();
    let id = ThreadId("a".into());
    let mut worker = RemoteHistoryWorker::default();
    for (index, event) in events.iter().enumerate() {
        let (info, full) = window("a", 2, false, events[..=index].to_vec());
        let full = full.unwrap();
        let (mut expected, usage) = hisyocode_core::usage::usage_history::from_events(
            &id.0, Some(&ThreadMeta {
                side_session: false,
                thread_id: id.0.clone(), agent: info.provider.0.clone(), cwd: None,
                location: Some(info.location), title: None, native_session_id: None, model: None, parent: None, account_profile: None,
            }), &full.events, 0,
        );
        expected.id.0 = "@pc:a".into();
        let diff = worker.apply("pc", vec![window("a", 2, false, vec![event.clone()])]);
        let display = &diff.changed[&id];
        assert_eq!(*display.session, expected, "seq={}", event.0);
        assert!(display.usage.records == usage.records, "seq={}", event.0);
        assert_eq!(display.usage.limits, usage.limits);
        assert_eq!(display.latest_turn_id,
            hisyocode_core::event_replay::visible_turn_ids(&full.events, false).pop());
        assert_eq!(diff.pending.iter().map(|(_, request)| request.clone()).collect::<Vec<_>>(),
            crate::live::pending_approvals(&full.events));
    }

    let tail = vec![(23, turn("tail")), (24, usage(34)), (25, approval("tail"))];
    let mut fresh = RemoteHistoryWorker::default();
    let expected = fresh.apply("pc", vec![window("a", 1, false, tail.clone())]);
    let replaced = worker.apply("pc", vec![window("a", 1, true, tail)]);
    assert_eq!(replaced.changed[&id].session, expected.changed[&id].session);
    assert!(replaced.changed[&id].usage.records == expected.changed[&id].usage.records);
    assert_eq!(replaced.changed[&id].usage.limits, None);
    assert_eq!(replaced.pending, expected.pending);
    assert_eq!(worker.cursor(&id), 25);
}
