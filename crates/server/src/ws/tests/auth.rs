use super::*;

#[test]
fn upgrade_lists_seeded_session_and_queues_send() {
    let mut backend = MemoryBackend::new();
    backend.insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
    let (server, _) = started_with(backend);
    let ticket = ticket_for(&server);
    let mut socket = match dial(server.local_addr().port(), "/", Some(bearer_header(&ticket)))
    {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };
    send_text(
        &mut socket,
        r#"{"id":"list-1","method":"sessions.list","body":null}"#,
    );
    let listed = read_response(&mut socket);
    assert_eq!(listed.id, "list-1");
    assert_eq!(listed.error, None);
    let sessions = sessions_of(&listed);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, SessionId("s1".to_string()));
    assert_eq!(sessions[0].title.as_deref(), Some("Alpha"));
    assert_eq!(sessions[0].agent, AgentKind::Codex);
    let send_req = SendReq {
        runtime: "codex".to_string(),
        session_id: "s1".to_string(),
        cwd: "/work".to_string(),
        text: "hello".to_string(),
        mode: "queue".to_string(),
        client_id: String::new(),
    };
    send_text(
        &mut socket,
        &frame("send-1", "send", json_of(&send_req)),
    );
    let queued = read_response(&mut socket);
    assert_eq!(queued.id, "send-1");
    assert_eq!(queued.error, None);
    assert_eq!(
        queued.body,
        Some(serde_json::Value::String("queued".to_string()))
    );
}

#[test]
fn read_scope_lists_and_rejects_send() {
    let mut backend = MemoryBackend::new();
    backend.insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
    let (server, _) = started_with(backend);
    let ticket = read_ticket_for(&server);
    let mut socket = match dial(server.local_addr().port(), "/", Some(bearer_header(&ticket))) {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };
    send_text(
        &mut socket,
        r#"{"id":"list-1","method":"sessions.list","body":null}"#,
    );
    let listed = read_response(&mut socket);
    assert_eq!(listed.id, "list-1");
    assert_eq!(listed.error, None);

    let send_req = SendReq {
        runtime: "codex".to_string(),
        session_id: "s1".to_string(),
        cwd: "/work".to_string(),
        text: "hello".to_string(),
        mode: "queue".to_string(),
        client_id: String::new(),
    };
    send_text(&mut socket, &frame("send-1", "send", json_of(&send_req)));
    let refused = read_response(&mut socket);
    assert_eq!(refused.id, "send-1");
    assert_eq!(refused.body, None);
    assert_eq!(refused.error.as_deref(), Some("read only"));
}

#[test]
fn agent_first_reply_accepts_read_scope() {
    use hisyocode_core::agent::{AgentEvent, Supervisor, ThreadEvent, ThreadId, TurnOutcome, delegate::FirstReplyResult};
    let _isolation = crate::backend::IsolatedHome::new();
    let thread = ThreadId("h-0000000000000045".into());
    hisyocode_core::events::append(&hisyocode_core::sys::home_dir(), &ThreadEvent {
        thread_id: thread.clone(), seq: 1, at_ms: 0,
        event: AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Interrupted },
    }).unwrap();
    let (server, _) = started_with(MemoryBackend::with_supervisor(Supervisor::new(Vec::new())));
    let ticket = read_ticket_for(&server);
    let mut socket = dial(server.local_addr().port(), "/", Some(bearer_header(&ticket))).unwrap();
    send_text(&mut socket, &frame("first", "agent.firstReply", serde_json::json!({"threadId": thread})));
    let response = read_response(&mut socket);
    assert_eq!(response.id, "first");
    assert_eq!(response.error, None);
    assert_eq!(serde_json::from_value::<FirstReplyResult>(response.body.unwrap()).unwrap(), FirstReplyResult::Interrupted);
}

#[test]
fn client_delegates_list_send_and_decide() {
    let mut backend = MemoryBackend::new();
    backend.insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
    backend.insert_session(fixture_session("s2", "Beta", AgentKind::Claude));
    backend.set_send_result(Ok("from-memory".to_string()));
    backend.set_decide_result(Ok("from-decide".to_string()));
    let (server, _) = started_with(backend);
    let ticket = ticket_for(&server);
    let mut socket = match dial(server.local_addr().port(), "/", Some(bearer_header(&ticket)))
    {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };

    send_text(
        &mut socket,
        r#"{"id":"list-1","method":"sessions.list","body":null}"#,
    );
    let listed = read_response(&mut socket);
    assert_eq!(listed.id, "list-1");
    assert_eq!(listed.error, None);
    let sessions = sessions_of(&listed);
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].id, SessionId("s1".to_string()));
    assert_eq!(sessions[0].title.as_deref(), Some("Alpha"));
    assert_eq!(sessions[0].agent, AgentKind::Codex);
    assert_eq!(sessions[1].id, SessionId("s2".to_string()));
    assert_eq!(sessions[1].title.as_deref(), Some("Beta"));
    assert_eq!(sessions[1].agent, AgentKind::Claude);

    let send_req = SendReq {
        runtime: "codex".to_string(),
        session_id: "s1".to_string(),
        cwd: "/work".to_string(),
        text: "hello".to_string(),
        mode: "queue".to_string(),
        client_id: "c1".to_string(),
    };
    send_text(
        &mut socket,
        &frame("send-1", "send", json_of(&send_req)),
    );
    let sent = read_response(&mut socket);
    assert_eq!(sent.id, "send-1");
    assert_eq!(sent.error, None);
    assert_eq!(
        sent.body,
        Some(serde_json::Value::String("from-memory".to_string()))
    );
    server.with_backend(|backend| {
        let recorded = backend.recorded_sends();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].runtime, "codex");
        assert_eq!(recorded[0].session_id, "s1");
        assert_eq!(recorded[0].cwd, "/work");
        assert_eq!(recorded[0].text, "hello");
        assert_eq!(recorded[0].mode, "queue");
        assert_eq!(recorded[0].client_id, "c1");
    });

    server.with_backend(|backend| backend.set_send_result(Err("backend-down".to_string())));
    send_text(
        &mut socket,
        &frame("send-2", "send", json_of(&send_req)),
    );
    let failed = read_response(&mut socket);
    assert_eq!(failed.id, "send-2");
    assert_eq!(failed.body, None);
    assert_eq!(failed.error.as_deref(), Some("backend-down"));

    let decide_req = DecideReq {
        runtime: "claude".to_string(),
        session_id: "s2".to_string(),
        cwd: "/work".to_string(),
        action: "deny".to_string(),
        call_id: "call-9".to_string(),
    };
    send_text(
        &mut socket,
        &frame("decide-1", "permit.decide", json_of(&decide_req)),
    );
    let decided = read_response(&mut socket);
    assert_eq!(decided.id, "decide-1");
    assert_eq!(decided.error, None);
    assert_eq!(
        decided.body,
        Some(serde_json::Value::String("from-decide".to_string()))
    );
    server.with_backend(|backend| {
        let recorded = backend.recorded_decides();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].runtime, "claude");
        assert_eq!(recorded[0].session_id, "s2");
        assert_eq!(recorded[0].cwd, "/work");
        assert_eq!(recorded[0].action, "deny");
        assert_eq!(recorded[0].call_id, "call-9");
    });

    let sends_before = server.with_backend(|backend| backend.recorded_sends().len());
    let decides_before = server.with_backend(|backend| backend.recorded_decides().len());
    send_text(
        &mut socket,
        &frame(
            "send-bad",
            "send",
            serde_json::json!({"sessionId": "s1", "text": "hello"}),
        ),
    );
    let bad_send = read_response(&mut socket);
    assert_eq!(bad_send.id, "send-bad");
    assert_eq!(bad_send.body, None);
    assert_eq!(bad_send.error.as_deref(), Some("invalid send"));
    send_text(
        &mut socket,
        &frame("decide-bad", "permit.decide", serde_json::json!(1)),
    );
    let bad_decide = read_response(&mut socket);
    assert_eq!(bad_decide.id, "decide-bad");
    assert_eq!(bad_decide.body, None);
    assert_eq!(bad_decide.error.as_deref(), Some("invalid decide"));
    server.with_backend(move |backend| {
        assert_eq!(backend.recorded_sends().len(), sends_before);
        assert_eq!(backend.recorded_decides().len(), decides_before);
    });
}

#[test]
fn second_upgrade_with_same_ticket_is_unauthorized() {
    let (server, _) = started();
    let ticket = ticket_for(&server);
    let port = server.local_addr().port();
    let socket = match dial(port, "/", Some(bearer_header(&ticket))) {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };
    drop(socket);
    expect_reject(
        dial(port, "/", Some(bearer_header(&ticket))),
        401,
        UNAUTHORIZED,
        Some(ticket.as_wire()),
    );
}

#[test]
fn expired_ticket_is_unauthorized_before_use() {
    let (server, secs) = started();
    let ticket = ticket_for(&server);
    secs.fetch_add(TICKET_TTL.as_secs() + 1, Ordering::SeqCst);
    expect_reject(
        dial(
            server.local_addr().port(),
            "/",
            Some(bearer_header(&ticket)),
        ),
        401,
        UNAUTHORIZED,
        Some(ticket.as_wire()),
    );
}

#[test]
fn missing_and_unknown_bearer_are_unauthorized() {
    let (server, _) = started();
    let port = server.local_addr().port();
    expect_reject(dial(port, "/", None), 401, UNAUTHORIZED, None);
    let mut unknown = match HeaderValue::from_str("Bearer nope") {
        Ok(value) => value,
        Err(_) => panic!("mismatch"),
    };
    unknown.set_sensitive(true);
    expect_reject(
        dial(port, "/", Some(unknown)),
        401,
        UNAUTHORIZED,
        Some("nope"),
    );
}

#[test]
fn query_string_is_rejected_and_ticket_stays_usable() {
    let (server, _) = started();
    let ticket = ticket_for(&server);
    let port = server.local_addr().port();
    expect_reject(
        dial(port, "/?k=x", Some(bearer_header(&ticket))),
        400,
        BAD_REQUEST,
        Some(ticket.as_wire()),
    );
    let mut socket = match dial(port, "/", Some(bearer_header(&ticket))) {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };
    send_text(
        &mut socket,
        r#"{"id":"list-q","method":"sessions.list","body":null}"#,
    );
    let response = read_response(&mut socket);
    assert_eq!(response.id, "list-q");
    assert_eq!(response.error, None);
}

#[test]
fn bind_refuses_unspecified_and_public_and_accepts_loopback() {
    let clock: Arc<dyn Fn() -> SystemTime + Send + Sync> = Arc::new(SystemTime::now);
    match Server::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        OsIssuer,
        MemoryBackend::new(),
        Arc::clone(&clock),
    ) {
        Err(err) => assert_eq!(err, REFUSED_ADDRESS),
        Ok(_) => panic!("mismatch"),
    }
    match Server::bind(
        SocketAddr::from(([8, 8, 8, 8], 0)),
        OsIssuer,
        MemoryBackend::new(),
        Arc::clone(&clock),
    ) {
        Err(err) => assert_eq!(err, REFUSED_ADDRESS),
        Ok(_) => panic!("mismatch"),
    }
    match Server::bind(
        SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0)),
        OsIssuer,
        MemoryBackend::new(),
        Arc::clone(&clock),
    ) {
        Err(err) => assert_eq!(err, REFUSED_ADDRESS),
        Ok(_) => panic!("mismatch"),
    }
    let server = match Server::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        OsIssuer,
        MemoryBackend::new(),
        clock,
    ) {
        Ok(server) => server,
        Err(_) => panic!("mismatch"),
    };
    assert!(server.local_addr().ip().is_loopback());
    assert_ne!(server.local_addr().port(), 0);
}

#[test]
fn invalid_json_frame_returns_fixed_error() {
    let (server, _) = started();
    let ticket = ticket_for(&server);
    let mut socket = match dial(
        server.local_addr().port(),
        "/",
        Some(bearer_header(&ticket)),
    ) {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };
    send_text(&mut socket, "not-json");
    let response = read_response(&mut socket);
    assert_eq!(response.id, "");
    assert_eq!(response.body, None);
    assert_eq!(response.error.as_deref(), Some("invalid request"));
}

#[test]
fn pair_header_yields_ticket_that_upgrades_once() {
    let (server, _) = started();
    let code = server.issue_code(Duration::from_secs(120));
    let port = server.local_addr().port();
    let (mut paired, upgrade) = match dial_with(port, PAIR_PATH, None, Some(pair_header(&code)))
    {
        Ok(opened) => opened,
        Err(_) => panic!("mismatch"),
    };
    let upgrade_debug = format!("{upgrade:?}");
    rejects_secret(&upgrade_debug, code_text(&code));
    let ticket = take_pair(&mut paired, &code);
    rejects_secret(&upgrade_debug, ticket.as_wire());
    drop(paired);
    let socket = match dial(port, "/", Some(bearer_header(&ticket))) {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };
    drop(socket);
    expect_reject(
        dial(port, "/", Some(bearer_header(&ticket))),
        401,
        UNAUTHORIZED,
        Some(ticket.as_wire()),
    );
}

#[test]
fn pair_rejects_wrong_missing_and_query() {
    let (server, _) = started();
    let code = server.issue_code(Duration::from_secs(120));
    let port = server.local_addr().port();
    let wrong = "not-a-valid-pairing-code";
    expect_reject(
        dial_pair(port, PAIR_PATH, Some(wrong)),
        401,
        UNAUTHORIZED,
        Some(wrong),
    );
    expect_reject(dial_pair(port, PAIR_PATH, None), 401, UNAUTHORIZED, None);
    expect_reject(
        dial_pair(port, PAIR_PATH, Some("")),
        401,
        UNAUTHORIZED,
        None,
    );
    let mut query = String::from("/pair?code=");
    query.push_str(code_text(&code));
    expect_reject(
        dial_pair(port, &query, None),
        400,
        BAD_REQUEST,
        Some(code_text(&code)),
    );
    let mut paired = match dial_pair(port, PAIR_PATH, Some(code_text(&code))) {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };
    let _ticket = take_pair(&mut paired, &code);
}

#[test]
fn pair_rejects_used_and_expired_code() {
    let (server, _) = started();
    let code = server.issue_code(Duration::from_secs(120));
    let port = server.local_addr().port();
    let mut paired = match dial_pair(port, PAIR_PATH, Some(code_text(&code))) {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };
    let _ticket = take_pair(&mut paired, &code);
    drop(paired);
    expect_reject(
        dial_pair(port, PAIR_PATH, Some(code_text(&code))),
        401,
        UNAUTHORIZED,
        Some(code_text(&code)),
    );

    let (server, secs) = started();
    let code = server.issue_code(Duration::from_secs(30));
    secs.fetch_add(31, Ordering::SeqCst);
    expect_reject(
        dial_pair(
            server.local_addr().port(),
            PAIR_PATH,
            Some(code_text(&code)),
        ),
        401,
        UNAUTHORIZED,
        Some(code_text(&code)),
    );
}

#[test]
fn pair_throttle_blocks_until_window_passes() {
    let (server, secs) = started();
    let port = server.local_addr().port();
    let wrong = "not-a-valid-pairing-code";
    for _ in 0..PAIR_FAIL_LIMIT {
        expect_reject(
            dial_pair(port, PAIR_PATH, Some(wrong)),
            401,
            UNAUTHORIZED,
            Some(wrong),
        );
    }
    let code = server.issue_code(Duration::from_secs(120));
    expect_reject(
        dial_pair(port, PAIR_PATH, Some(code_text(&code))),
        429,
        TOO_MANY,
        Some(code_text(&code)),
    );
    secs.fetch_add(PAIR_FAIL_WINDOW.as_secs() + 1, Ordering::SeqCst);
    let mut paired = match dial_pair(port, PAIR_PATH, Some(code_text(&code))) {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };
    let ticket = take_pair(&mut paired, &code);
    let socket = match dial(port, "/", Some(bearer_header(&ticket))) {
        Ok(socket) => socket,
        Err(_) => panic!("mismatch"),
    };
    drop(socket);
}

#[test]
fn pair_responses_do_not_debug_secrets() {
    let (server, _) = started();
    let code = server.issue_code(Duration::from_secs(120));
    let port = server.local_addr().port();
    let wrong = "not-a-valid-pairing-code";
    let failed = dial_pair(port, PAIR_PATH, Some(wrong));
    let rendered = match &failed {
        Err(err) => format!("{err:?}{err}"),
        Ok(_) => panic!("mismatch"),
    };
    rejects_secret(&rendered, wrong);
    expect_reject(failed, 401, UNAUTHORIZED, Some(wrong));

    let (mut paired, upgrade) = match dial_with(port, PAIR_PATH, None, Some(pair_header(&code)))
    {
        Ok(opened) => opened,
        Err(_) => panic!("mismatch"),
    };
    let upgrade_debug = format!("{upgrade:?}");
    let ticket = take_pair(&mut paired, &code);
    rejects_secret(&upgrade_debug, code_text(&code));
    rejects_secret(&upgrade_debug, ticket.as_wire());
    rejects_secret(&format!("{code:?}{code}"), code_text(&code));
    rejects_secret(&format!("{ticket:?}{ticket}"), ticket.as_wire());
}

#[test]
fn phone_writes_are_classified_and_read_ticket_cannot_call_them() {
    let (server, _) = started();
    let ticket = read_ticket_for(&server);
    let mut socket = dial(server.local_addr().port(), "/", Some(bearer_header(&ticket))).unwrap();
    for method in crate::phone::phone_rpc::PHONE_WRITES {
        assert!(write_method(method));
        send_text(&mut socket, &frame("write", method, serde_json::json!({})));
        assert_eq!(read_response(&mut socket).error.as_deref(), Some("read only"));
    }
}

fn http_mcp(port: u16, ticket: &str, rpc: &str) -> (u16, serde_json::Value) {
    let raw = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {ticket}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{rpc}",
        rpc.len()
    );
    let (status, body) = http_exchange(port, &raw);
    if status == 202 && body.is_empty() {
        return (status, serde_json::Value::Null);
    }
    let value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => panic!("mismatch status={status} body={}", String::from_utf8_lossy(&body)),
    };
    (status, value)
}

#[test]
fn http_pair_requires_explicit_scope() {
    let (server, _) = started();
    let port = server.local_addr().port();
    let code = server.issue_code(Duration::from_secs(120));
    let raw = format!(
        "GET /pair HTTP/1.1\r\nHost: 127.0.0.1\r\n{PAIR_HEADER}: {}\r\n\r\n",
        code_text(&code)
    );
    let (status, body) = http_exchange(port, &raw);
    assert_eq!(status, 400);
    assert_eq!(body, br#"{"error":"bad request"}"#);
}

#[test]
fn http_mcp_read_token_lists_and_rejects_write() {
    use crate::mcp::mcp_auth::Scope;
    let _home = crate::backend::IsolatedHome::new();
    let (server, _) = started();
    let port = server.local_addr().port();
    let shared = &server.shared;
    let ticket = shared.mcp_auth.issue_bearer("test", Scope::Read, (shared.clock)()).unwrap();
    let (status, listed) = http_mcp(port, &ticket, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
    assert_eq!(status, 200);
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 10);
    for name in ["hisyocode_project_status", "hisyocode_project_task_start", "hisyocode_project_task_send", "hisyocode_project_task_close"] {
        assert!(!tools.iter().any(|tool| tool["name"] == name));
    }
    assert!(tools.iter().any(|tool| tool["name"] == "hisyocode_project_memory_read"));
    assert!(!tools.iter().any(|tool| tool["name"] == "hisyocode_project_memory_save"));
    assert!(!tools.iter().any(|tool| tool["name"] == "hisyocode_project_memory_delete"));
    assert!(tools.iter().any(|tool| tool["name"] == "hisyocode_settings_list"));
    assert!(!tools.iter().any(|tool| tool["name"] == "hisyocode_settings_set"));
    let (status, denied) = http_mcp(port, &ticket,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"hisyocode_thread_send","arguments":{}}}"#);
    assert_eq!(status, 200);
    assert_eq!(denied["result"]["isError"], true);
}

#[test]
fn http_ticket_cannot_upgrade_websocket_and_ws_ticket_cannot_call_mcp() {
    let (server, _) = started();
    let port = server.local_addr().port();
    let code = server.issue_code(Duration::from_secs(120));
    let (status, pair) = http_pair(port, &code, "write");
    assert_eq!(status, 200);
    let http_ticket = pair["ticket"].as_str().expect("ticket").to_string();
    let header = match HeaderValue::from_str(&format!("Bearer {http_ticket}")) {
        Ok(header) => header,
        Err(_) => panic!("mismatch"),
    };
    expect_reject(dial(port, "/", Some(header)), 401, UNAUTHORIZED, Some(&http_ticket));

    let ws_ticket = ticket_for(&server);
    let (status, body) = http_mcp(
        port,
        ws_ticket.as_wire(),
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
    );
    assert_eq!(status, 401);
    assert_eq!(body, serde_json::json!({"error":"unauthorized"}));
}

#[test]
fn http_mcp_rejects_query_and_get() {
    let (server, _) = started();
    let port = server.local_addr().port();
    let shared = &server.shared;
    let token = shared.mcp_auth.issue_bearer("test", crate::mcp::mcp_auth::Scope::Read, (shared.clock)()).unwrap();
    let get = |path| http_exchange(port, &format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
    )).0;
    assert_eq!(get("/mcp?k=1"), 400);
    assert_eq!(get("/mcp"), 405);
}

#[test]
fn tailnet_addresses_are_allowed() {
    assert!(address_allowed(SocketAddr::from(([100, 64, 0, 1], 17475))));
    assert!(address_allowed(SocketAddr::from(([100, 127, 255, 254], 17475))));
    assert!(!address_allowed(SocketAddr::from(([100, 63, 0, 1], 17475))));
    assert!(!address_allowed(SocketAddr::from(([100, 128, 0, 1], 17475))));
}
