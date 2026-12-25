use super::*;
use crate::agent::{ApprovalKind, ThreadEvent, ThreadId, location::Location};
use crate::session::{CommandEnd, Session, ToolOperation, TurnItem};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

const TEST_KEY: &str = "test-only-bearer";
const TIMEOUT: Duration = Duration::from_secs(10);

struct Reply {
    status: &'static str,
    mime: &'static str,
    body: String,
    release: Option<Receiver<()>>,
}

impl Reply {
    fn json(body: Value) -> Self {
        Self {
            status: "200 OK",
            mime: "application/json",
            body: body.to_string(),
            release: None,
        }
    }

    fn text(text: &str) -> Self {
        Self::json(json!({"choices":[{"message":{"content":text},"finish_reason":"stop"}]}))
    }

    fn tools(calls: Vec<Value>) -> Self {
        Self::json(json!({
            "choices":[{"message":{"content":null,"reasoning_content":"plan","tool_calls":calls},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":7,"completion_tokens":2,"prompt_cache_hit_tokens":3}
        }))
    }
}

fn call(id: &str, name: &str, args: Value) -> Value {
    json!({"id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}})
}

fn server(replies: Vec<Reply>) -> (String, Receiver<Value>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let (received, requests) = mpsc::channel();
    let join = thread::spawn(move || {
        for reply in replies {
            let deadline = Instant::now() + TIMEOUT;
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("mock HTTP accept: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(TIMEOUT)).unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim_end(), "POST /v1/chat/completions HTTP/1.1");
            let mut length = None;
            let mut authorized = false;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => length = Some(value.trim().parse::<usize>().unwrap()),
                    "authorization" => {
                        authorized = value.trim() == format!("Bearer {TEST_KEY}")
                    }
                    _ => {}
                }
            }
            assert!(authorized);
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            received
                .send(serde_json::from_slice(&body).unwrap())
                .unwrap();
            let body = reply.body;
            // ストリーム中断を試す応答だけ、本文を送り終える前に接続を保持する。
            let length = body.len() + usize::from(reply.release.is_some());
            write!(stream, "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}", reply.status, reply.mime).unwrap();
            if let Some(release) = reply.release {
                release.recv_timeout(TIMEOUT).unwrap();
                let _ = stream.write_all(b"\n");
            }
        }
    });
    (format!("http://{address}/v1/"), requests, join)
}

fn setup(
    home: &Path,
    base_url: String,
    mode: PermissionMode,
) -> (DeepSeekAdapter, StartParams) {
    let mut cfg = DeepSeekConfig::default();
    cfg.backends.get_mut("deepseek").unwrap().api_key = TEST_KEY.into();
    deepseek_config::save(home, &cfg).unwrap();
    let cwd = home.join("workspace");
    fs::create_dir(&cwd).unwrap();
    let params = StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd,
        additional_folders: Vec::new(),
        model: None,
        permission_mode: mode,
        initial_prompt: None,
        resume_native_id: None,
        fork_from_native_id: None,
        effort: None,
        service_tier: None,
        location: Location::Native,
    };
    (
        DeepSeekAdapter::with_endpoint(home.into(), base_url),
        params,
    )
}

fn start(
    adapter: &DeepSeekAdapter,
    params: StartParams,
) -> (Box<dyn Live>, Receiver<AgentEvent>) {
    let expected_model = params.model.clone().unwrap_or_else(|| "deepseek-chat".into());
    let (send, events) = mpsc::channel();
    let live = adapter.start(params, send).unwrap();
    assert!(
        matches!(events.recv_timeout(TIMEOUT).unwrap(), AgentEvent::Started { model, .. } if model == expected_model)
    );
    assert!(matches!(
        events.recv_timeout(TIMEOUT).unwrap(),
        AgentEvent::Status {
            status: RunStatus::Idle
        }
    ));
    (live, events)
}

fn through(
    events: &Receiver<AgentEvent>,
    done: impl Fn(&AgentEvent) -> bool,
) -> Vec<AgentEvent> {
    let deadline = Instant::now() + TIMEOUT;
    let mut seen = Vec::new();
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| {
                panic!("DeepSeek event timed out: {error}; received {seen:?}")
            });
        let complete = done(&event);
        seen.push(event);
        if complete {
            return seen;
        }
    }
}

fn turn_events(events: &Receiver<AgentEvent>) -> Vec<AgentEvent> {
    through(events, |event| {
        matches!(
            event,
            AgentEvent::Status {
                status: RunStatus::Idle
            }
        )
    })
}

fn assert_completed(events: &[AgentEvent]) {
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
                ..
            }
        )),
        "{events:?}"
    );
}

fn replay(events: &[AgentEvent]) -> Session {
    let thread_id = ThreadId("deepseek/replay-test".into());
    let events: Vec<_> = events
        .iter()
        .enumerate()
        .map(|(index, event)| ThreadEvent {
            thread_id: thread_id.clone(),
            seq: index as u64 + 1,
            at_ms: index as u64 + 1,
            event: event.clone(),
        })
        .collect();
    crate::event_replay::session_from_events(&thread_id.0, None, &events)
}

#[test]
fn routes_in_price_order_and_replays_fallback_not_failed_stream_text() {
    use crate::providers::deepseek_config::{ApiPrice, DeepSeekBackendConfig};

    let home = tempfile::tempdir().unwrap();
    let (first, first_requests, first_http) = server(vec![Reply {
        status: "429 Too Many Requests",
        ..Reply::json(json!({"error":{"message":"slow down"}}))
    }]);
    let (second, second_requests, second_http) = server(vec![Reply {
        status: "200 OK",
        mime: "text/event-stream",
        body: format!("data: {}\n\ndata: {}\n\n",
            json!({"choices":[{"delta":{"content":"partial"}}]}),
            json!({"error":{"code":"insufficient_quota"}}),
        ),
        release: None,
    }]);
    let unavailable = TcpListener::bind("127.0.0.1:0").unwrap();
    let offline_url = format!("http://{}/v1", unavailable.local_addr().unwrap());
    drop(unavailable);
    let (last, last_requests, last_http) = server(vec![
        Reply {
            status: "429 Too Many Requests",
            ..Reply::json(json!({"error":{"message":"single endpoint limit"}}))
        },
        Reply::text("finished"),
    ]);
    let (_, params) = setup(home.path(), last.clone(), PermissionMode::Supervised);
    let mut cfg = deepseek_config::load(home.path()).unwrap();
    cfg.backends.get_mut("deepseek").unwrap().base_url = last;
    for (name, url, price) in [("First", first, 1.0), ("Second", second, 2.0), ("Offline", offline_url, 3.0)] {
        cfg.backends.insert(name.into(), DeepSeekBackendConfig {
            name: name.into(),
            base_url: url,
            api_key: TEST_KEY.into(),
            price: Some(ApiPrice { input: price, output: price, cached_input: None }),
            ..Default::default()
        });
    }
    cfg.routing_enabled = false;
    deepseek_config::save(home.path(), &cfg).unwrap();
    let adapter = DeepSeekAdapter { home: home.path().to_owned(), base_url_override: None };
    let (live, events) = start(&adapter, params);
    live.send("single").unwrap();
    let single_events = turn_events(&events);
    assert!(single_events.iter().any(|event| matches!(event, AgentEvent::TurnCompleted {
        outcome: TurnOutcome::Failed { .. }, ..
    })));
    assert!(!single_events.iter().any(|event| matches!(event, AgentEvent::GuardianWarning { .. })));
    assert!(matches!(first_requests.try_recv(), Err(mpsc::TryRecvError::Empty)));
    let request = last_requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(request["messages"].as_array().unwrap().last().unwrap()["content"], "single");

    cfg.routing_enabled = true;
    deepseek_config::save(home.path(), &cfg).unwrap();
    live.send("hello").unwrap();
    let events = turn_events(&events);
    assert_completed(&events);
    for requests in [first_requests, second_requests, last_requests] {
        let request = requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(request["model"], "deepseek-chat");
        assert_eq!(request["messages"].as_array().unwrap().last().unwrap()["content"], "hello");
    }
    let session = replay(&events);
    let notices: Vec<_> = session.turns.iter().flat_map(|turn| &turn.items)
        .filter_map(|item| if let TurnItem::Notice { text } = item { Some(text.as_str()) } else { None })
        .collect();
    for (actual, expected) in notices.iter().zip(["レート制限", "クォータ切れ", "接続エラー"]) {
        assert!(actual.contains(expected), "{notices:?}");
    }
    assert_eq!(notices.len(), 3, "{notices:?}");
    assert!(!format!("{events:?}").contains("partial"));
    for server in [first_http, second_http, last_http] {
        server.join().unwrap();
    }
}

#[test]
fn fireworks_nexus_routes_by_model_price_falls_back_on_error_and_surfaces_plan_errors() {
    use crate::providers::deepseek_config::{ApiPrice, DeepSeekBackendConfig};
    use std::collections::BTreeMap;
    let home = tempfile::tempdir().unwrap();
    let (nexus, nexus_rx, nexus_http) = server(vec![
        Reply { status: "429 Too Many Requests", ..Reply::json(json!({"error":{"message":"slow down"}})) },
        Reply::text("standard fallback"),
        Reply { status: "403 Forbidden", ..Reply::json(json!({"error":{"message":"Direct model selection requires Enterprise plan"}})) },
        Reply::text("auto response"),
    ]);
    let (middle, middle_rx, middle_http) = server(vec![
        Reply::text("standard fallback"),
        Reply { status: "429 Too Many Requests", ..Reply::json(json!({"error":{"message":"slow down"}})) },
    ]);
    let (_, mut params) = setup(home.path(), nexus.clone(), PermissionMode::Supervised);
    let mut cfg = deepseek_config::load(home.path()).unwrap();
    cfg.backends.get_mut("deepseek").unwrap().api_key.clear();
    cfg.active_backend = "fireworks-nexus".into();
    let ultra = "accounts/fireworks/routers/deepseek-v4p1-flash-1017-ultrafast";
    cfg.backends.insert("fireworks-nexus".into(), DeepSeekBackendConfig {
        base_url: nexus, api_key: TEST_KEY.into(), api_key_env: "FIREWORKS_API_KEY".into(),
        default_model: "deepseek-flash-latest".into(), models: vec!["deepseek-flash-latest".into(), "auto".into(), ultra.into()],
        model_prices: BTreeMap::from([
            ("deepseek-flash-latest".into(), ApiPrice { input: 0.30, output: 1.20, cached_input: Some(0.006) }),
            (ultra.into(), ApiPrice { input: 1.20, output: 4.80, cached_input: None }),
        ]), ..Default::default()
    });
    cfg.backends.insert("middle".into(), DeepSeekBackendConfig {
        base_url: middle, api_key: TEST_KEY.into(), default_model: "deepseek-flash-latest".into(),
        models: vec!["deepseek-flash-latest".into(), ultra.into()],
        price: Some(ApiPrice { input: 0.80, output: 2.20, cached_input: None }), ..Default::default()
    });
    deepseek_config::save(home.path(), &cfg).unwrap();
    let adapter = DeepSeekAdapter { home: home.path().to_owned(), base_url_override: None };
    params.model = Some("deepseek-flash-latest".into());
    let (live, events) = start(&adapter, params.clone());
    live.send("standard").unwrap();
    let events1 = turn_events(&events); assert_completed(&events1);
    assert_eq!(nexus_rx.recv_timeout(TIMEOUT).unwrap()["model"], "deepseek-flash-latest");
    assert_eq!(middle_rx.recv_timeout(TIMEOUT).unwrap()["model"], "deepseek-flash-latest");
    assert!(replay(&events1).turns.last().unwrap().items.iter().any(|item| matches!(item, TurnItem::Notice { text } if text.contains("レート制限"))));

    live.stop().unwrap();
    params.model = Some(ultra.into());
    let (live, events) = start(&adapter, params.clone());
    live.send("ultra").unwrap();
    let events2 = turn_events(&events); assert_completed(&events2);
    assert_eq!(middle_rx.recv_timeout(TIMEOUT).unwrap()["model"], ultra);
    assert_eq!(nexus_rx.recv_timeout(TIMEOUT).unwrap()["model"], ultra);

    live.stop().unwrap();
    params.model = Some("deepseek-v4.1-flash".into());
    let (live, events) = start(&adapter, params.clone());
    live.send("plan error").unwrap();
    let events3 = turn_events(&events);
    assert!(events3.iter().any(|event| matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. } if message.contains("Direct model selection requires Enterprise plan"))));
    assert_eq!(nexus_rx.recv_timeout(TIMEOUT).unwrap()["model"], "deepseek-flash-latest");

    live.stop().unwrap();
    params.model = Some("auto".into());
    let (live, events) = start(&adapter, params.clone());
    live.send("auto").unwrap();
    let events4 = turn_events(&events); assert_completed(&events4);
    assert_eq!(nexus_rx.recv_timeout(TIMEOUT).unwrap()["model"], "auto");
    live.stop().unwrap();
    nexus_http.join().unwrap(); middle_http.join().unwrap();
}

#[test]
fn fireworks_nexus_env_only_non_default_lists_and_routes() {
    struct EnvGuard(&'static str);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(self.0);
        }
    }
    const ENV_KEY: &str = "HISYOCODE_TEST_NEXUS_HTTP_KEY";
    std::env::set_var(ENV_KEY, TEST_KEY);
    let _guard = EnvGuard(ENV_KEY);

    let home = tempfile::tempdir().unwrap();
    let (nexus, nexus_rx, nexus_http) = server(vec![Reply::text("env-routed")]);
    let (_, mut params) = setup(home.path(), nexus.clone(), PermissionMode::Supervised);
    let mut cfg = deepseek_config::load(home.path()).unwrap();
    assert_eq!(cfg.active_backend, "deepseek");
    let entry = cfg.backends.get_mut("fireworks-nexus").unwrap();
    entry.base_url = nexus;
    entry.api_key.clear();
    entry.api_key_env = ENV_KEY.into();
    deepseek_config::save(home.path(), &cfg).unwrap();

    let loaded = deepseek_config::load(home.path()).unwrap();
    assert!(loaded.backends["fireworks-nexus"].api_key.is_empty());
    let models: Vec<_> = loaded.catalog_models_in(home.path(), &Location::Native)
        .into_iter().map(|model| model.id).collect();
    for expected in ["deepseek-flash-latest", "auto", "accounts/fireworks/routers/deepseek-v4p1-flash-1017-ultrafast"] {
        assert!(models.iter().any(|id| id == expected), "{models:?}");
    }

    let adapter = DeepSeekAdapter { home: home.path().to_owned(), base_url_override: None };
    params.model = Some("deepseek-flash-latest".into());
    let (live, events) = start(&adapter, params);
    live.send("hello from env").unwrap();
    let events = turn_events(&events);
    assert_completed(&events);
    assert_eq!(nexus_rx.recv_timeout(TIMEOUT).unwrap()["model"], "deepseek-flash-latest");
    live.stop().unwrap();
    nexus_http.join().unwrap();
}

fn approval(events: &Receiver<AgentEvent>) -> ApprovalRequest {
    let mut seen = through(events, |event| {
        matches!(
            event,
            AgentEvent::Approval { .. } | AgentEvent::TurnCompleted { .. }
        )
    });
    assert!(
        matches!(
            seen.iter().rev().nth(1),
            Some(AgentEvent::Status {
                status: RunStatus::WaitingApproval
            })
        ),
        "{seen:?}"
    );
    let Some(AgentEvent::Approval { request }) = seen.pop() else {
        panic!("approval expected: {seen:?}")
    };
    request
}

#[test]
fn mock_http_tool_loop_replays_results_and_preserves_reasoning_on_next_turn() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = server(vec![
        Reply::tools(vec![
            call("write", "write_file", json!({"path":"dir/notes.txt","content":"first\nold\n"})),
            call("edit", "edit_file", json!({"path":"dir/notes.txt","old_text":"old","new_text":"new"})),
            call("read", "read_file", json!({"path":"dir/notes.txt","offset":2,"limit":1})),
            call("search", "search_text", json!({"pattern":"NEW","path":"dir","glob":"*.txt","case_insensitive":true})),
            call("shell", "run_shell", json!({"command":"echo shell-result","cwd":"dir"})),
        ]),
        Reply {
            status: "200 OK", mime: "text/event-stream",
            body: concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"checked\",\"content\":\"all \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":3}}\n\n",
                "data: [DONE]\n\n",
            ).into(),
            release: None,
        },
        Reply::text("next"),
    ]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
    let path = params.cwd.join("dir/notes.txt");
    let (live, receive) = start(&adapter, params);
    live.send_prompt_with_options(
        &[PromptPart::Text("task".into())],
        &TurnOptions {
            model: Some("turn-model".into()),
            permission_mode: Some(PermissionMode::FullAccess),
            send_id: Some("send-1".into()),
            ..Default::default()
        },
    )
    .unwrap();

    let first = requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(first["model"], "turn-model");
    assert_eq!(first["tools"].as_array().unwrap().len(), 5);
    assert_eq!(first["stream_options"]["include_usage"], true);
    let second = requests.recv_timeout(TIMEOUT).unwrap();
    let history = second["messages"].as_array().unwrap();
    assert_eq!(history[1]["reasoning_content"], "plan");
    for (message, (id, expected)) in history[2..].iter().zip([
        ("write", "書き込みました"),
        ("edit", "更新しました"),
        ("read", "2: new"),
        ("search", "notes.txt:2:new"),
        ("shell", "shell-result"),
    ]) {
        assert_eq!(message["role"], "tool");
        assert_eq!(message["tool_call_id"], id);
        assert!(
            message["content"].as_str().unwrap().contains(expected),
            "{message}"
        );
    }
    assert_eq!(history.len(), 7);
    let events = turn_events(&receive);
    assert_completed(&events);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Approval { .. }))
    );
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Item { item_id, kind: ItemKind::UserMessage, .. } if item_id == "hisyocode-send:send-1")));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Delta { stream: DeltaStream::Message, text, .. } if text == "all ")));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Delta { stream: DeltaStream::CommandOutput, text, .. } if text.contains("shell-result"))));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Item {
            kind: ItemKind::Other { name },
            phase: ItemPhase::Completed,
            exit_code: Some(0),
            ..
        } if name == "tool_result"
    )));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Item { kind: ItemKind::AgentMessage, phase: ItemPhase::Completed, text, .. } if text == "all done")));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Usage { usage } if usage.input == 20 && usage.cached_input == 3)));
    let session = replay(&events);
    let turn = &session.turns[0];
    let file_path = path.canonicalize().unwrap();
    let mut checked = 0;
    for (slot, item) in turn.items.iter().enumerate() {
        let update = turn.tool_updates.get(&slot);
        let expected_output = match item {
            TurnItem::Command { command, output, exit_code, .. } => {
                assert_eq!(command, "echo shell-result");
                assert_eq!(*exit_code, Some(0));
                assert_eq!(output.as_deref().map(str::trim), Some("shell-result"));
                None
            }
            TurnItem::FileChange { path, .. } => {
                assert_eq!(path, &file_path);
                match update.and_then(|update| update.operation) {
                    Some(ToolOperation::Write) => Some("に書き込みました"),
                    Some(ToolOperation::Edit) => Some("の 1 箇所を更新しました"),
                    operation => panic!("unexpected file operation: {operation:?}"),
                }
            }
            TurnItem::OtherTool { name } if name == "search_text NEW" => Some("notes.txt:2:new"),
            TurnItem::OtherTool { name } => {
                assert_eq!(Path::new(name), file_path);
                Some("2: new")
            }
            _ => continue,
        };
        let update = update.unwrap();
        assert!(update.finished);
        assert_eq!(update.outcome, None);
        match expected_output {
            Some(text) => assert!(update.output.as_deref().unwrap().contains(text)),
            None => assert_eq!(update.output, None),
        }
        checked += 1;
    }
    assert_eq!(checked, 5);
    assert_eq!(fs::read_to_string(path).unwrap(), "first\nnew\n");
    live.send("second turn").unwrap();
    let request = requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(request["messages"][1]["reasoning_content"], "plan");
    assert_eq!(request["messages"][7]["reasoning_content"], "checked");
    assert_eq!(request["messages"][8]["content"], "second turn");
    assert_completed(&turn_events(&receive));
    live.stop().unwrap();
    server.join().unwrap();
}

#[test]
fn supervised_decisions_and_session_approval() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = server(vec![
        Reply::tools(vec![
            call(
                "once",
                "write_file",
                json!({"path":"file", "content":"initial"}),
            ),
            call(
                "declined",
                "edit_file",
                json!({"path":"file", "old_text":"initial", "new_text":"denied"}),
            ),
            call(
                "always",
                "edit_file",
                json!({"path":"file", "old_text":"initial", "new_text":"middle"}),
            ),
            call(
                "later",
                "edit_file",
                json!({"path":"file", "old_text":"middle", "new_text":"final"}),
            ),
            call("read", "read_file", json!({"path":"file"})),
        ]),
        Reply::text("finished"),
    ]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
    let path = params.cwd.join("file");
    let (live, events) = start(&adapter, params);
    live.send("task").unwrap();
    for decision in [
        ApprovalDecision::Accept,
        ApprovalDecision::Decline,
        ApprovalDecision::AcceptForSession,
    ] {
        let request = approval(&events);
        assert!(matches!(request.kind, ApprovalKind::FileChange { .. }));
        if decision == ApprovalDecision::AcceptForSession {
            let diff = request.diff.unwrap();
            assert!(diff.contains("-initial") && diff.contains("+middle"));
        }
        live.respond(&request.id, decision).unwrap();
    }
    let seen = turn_events(&events);
    assert_completed(&seen);
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, AgentEvent::Approval { .. }))
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "final");
    requests.recv_timeout(TIMEOUT).unwrap();
    let body = requests.recv_timeout(TIMEOUT).unwrap();
    assert!(
        body["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("拒否")
    );
    assert_eq!(body["messages"][6]["content"], "1: final\n");
    server.join().unwrap();
}

#[test]
fn replay_preserves_failed_and_rejected_command_labels() {
    let home = tempfile::tempdir().unwrap();
    let (url, _requests, server) = server(vec![
        Reply::tools(vec![
            call("failed", "run_shell", json!({"command": "exit 7"})),
            call("rejected", "run_shell", json!({"command": "echo denied"})),
        ]),
        Reply::text("done"),
    ]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
    let (live, events) = start(&adapter, params);
    live.send("run").unwrap();
    let mut seen = Vec::new();
    for decision in [ApprovalDecision::Accept, ApprovalDecision::Decline] {
        let batch = through(&events, |event| matches!(event, AgentEvent::Approval { .. }));
        let Some(AgentEvent::Approval { request }) = batch.last() else { unreachable!() };
        live.respond(&request.id, decision).unwrap();
        seen.extend(batch);
    }
    seen.extend(turn_events(&events));
    assert_completed(&seen);
    let session = replay(&seen);
    let turn = &session.turns[0];
    let mut commands = turn.items.iter().enumerate().filter(|(_, item)| {
        matches!(item, TurnItem::Command { .. })
    });
    let (failed, item) = commands.next().unwrap();
    assert!(matches!(item, TurnItem::Command { command, exit_code: Some(7), end: CommandEnd::Failed, .. }
        if command == "exit 7"));
    let (rejected, item) = commands.next().unwrap();
    assert!(matches!(item, TurnItem::Command { command, output: Some(output), exit_code: None, end: CommandEnd::Rejected, .. }
        if command == "echo denied" && output == "ツールの実行が拒否されました"));
    assert!(commands.next().is_none());
    for (slot, outcome) in [(failed, ItemOutcome::Failed), (rejected, ItemOutcome::Rejected)] {
        let update = &turn.tool_updates[&slot];
        assert!(update.finished);
        assert_eq!(update.outcome, Some(outcome));
    }
    server.join().unwrap();
}

#[test]
fn session_command_approval_applies_only_to_the_matching_prefix_and_cwd() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = server(vec![
        Reply::tools(vec![
            call("approve", "run_shell", json!({"command": "git status"})),
            call("reuse", "run_shell", json!({"command": "git status --short"})),
            call("other-cwd", "run_shell", json!({"command": "git status", "cwd":"sub"})),
            call("config", "run_shell", json!({"command": "git -c core.sshCommand=example status"})),
            call("no-prefix", "run_shell", json!({"command": "echo once"})),
            call("no-prefix-again", "run_shell", json!({"command": "echo once"})),
        ]),
        Reply::text("done"),
    ]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
    let cwd = params.cwd.canonicalize().unwrap();
    fs::create_dir(cwd.join("sub")).unwrap();
    let (live, events) = start(&adapter, params);
    live.send("run").unwrap();
    for (expected, expected_cwd, decision) in [
        ("git status", cwd.clone(), ApprovalDecision::AcceptForSession),
        ("git status", cwd.join("sub"), ApprovalDecision::Decline),
        ("git -c core.sshCommand=example status", cwd.clone(), ApprovalDecision::Decline),
        ("echo once", cwd.clone(), ApprovalDecision::AcceptForSession),
        ("echo once", cwd, ApprovalDecision::Decline),
    ] {
        let request = approval(&events);
        assert!(matches!(request.kind, ApprovalKind::Command { command, cwd }
            if command == expected && Path::new(&cwd) == expected_cwd));
        live.respond(&request.id, decision).unwrap();
    }
    assert_completed(&turn_events(&events));
    requests.recv_timeout(TIMEOUT).unwrap();
    let history = requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(history["messages"][3]["tool_call_id"], "reuse");
    assert_ne!(history["messages"][3]["content"], "ツールの実行が拒否されました");
    server.join().unwrap();
}

#[test]
fn auto_edits_runs_edits_and_auto_requests_shell_approval_only_when_needed() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = server(vec![
        Reply::tools(vec![
            call(
                "write",
                "write_file",
                json!({"path":"file","content":"hello"}),
            ),
            call("shell", "run_shell", json!({"command":"echo one"})),
        ]),
        Reply::text("one"),
        Reply::tools(vec![
            call("read_only", "run_shell", json!({"command":"pwd"})),
            call(
                "write_shell",
                "run_shell",
                json!({"command":"echo danger > file"}),
            ),
        ]),
        Reply::text("two"),
    ]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::AutoEdits);
    let path = params.cwd.join("file");
    let (live, events) = start(&adapter, params);
    live.send("first").unwrap();
    let request = approval(&events);
    assert!(
        matches!(request.kind, ApprovalKind::Command { command, .. } if command == "echo one")
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
    live.respond(&request.id, ApprovalDecision::Accept).unwrap();
    assert_completed(&turn_events(&events));

    live.set_permission_mode(&PermissionMode::Auto).unwrap();
    live.send("second").unwrap();
    let request = approval(&events);
    assert!(
        matches!(request.kind, ApprovalKind::Command { command, .. } if command == "echo danger > file")
    );
    live.respond(&request.id, ApprovalDecision::Decline)
        .unwrap();
    let seen = turn_events(&events);
    assert!(seen.iter().any(|event| matches!(
        event,
        AgentEvent::Item {
            outcome: Some(ItemOutcome::Rejected),
            ..
        }
    )));
    assert_completed(&seen);
    assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
    for _ in 0..3 {
        requests.recv_timeout(TIMEOUT).unwrap();
    }
    let body = requests.recv_timeout(TIMEOUT).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages[messages.len() - 2]["tool_call_id"], "read_only");
    assert!(
        messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("拒否")
    );
    server.join().unwrap();
}

#[test]
fn steering_approval_interrupt_and_resume_keep_valid_history() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = server(vec![
        Reply::tools(vec![call("read", "read_file", json!({"path":"file"}))]),
        Reply::tools(vec![call(
            "write",
            "write_file",
            json!({"path":"file","content":"changed"}),
        )]),
        Reply::text("resumed"),
    ]);
    let (adapter, mut params) = setup(home.path(), url, PermissionMode::Supervised);
    fs::write(params.cwd.join("file"), "original").unwrap();
    let (live, events) = start(&adapter, params.clone());
    let id = live.native_session_id().unwrap();
    live.send("first turn").unwrap();
    let seen = through(&events, |event| {
        matches!(
            event,
            AgentEvent::Delta {
                stream: DeltaStream::Reasoning,
                ..
            }
        )
    });
    assert!(!seen.is_empty());
    // 第一ステップ完了との競合を避け、第二ステップの承認中に steer を投入する。
    let request = approval(&events);
    live.steer("queued during approval").unwrap();
    live.interrupt().unwrap();
    let seen = turn_events(&events);
    assert!(seen.iter().any(|event| matches!(event, AgentEvent::ApprovalResolved { approval_id, decision: Some(ApprovalDecision::Cancel) } if approval_id == &request.id)));
    assert!(seen.iter().any(|event| matches!(event,
        AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "queued during approval")));
    assert!(seen.iter().any(|event| matches!(
        event,
        AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted,
            ..
        }
    )));
    assert_eq!(
        fs::read_to_string(params.cwd.join("file")).unwrap(),
        "original"
    );
    live.stop().unwrap();
    live.stop().unwrap();
    assert!(matches!(
        events.recv_timeout(TIMEOUT).unwrap(),
        AgentEvent::Exited { code: Some(0) }
    ));
    assert!(matches!(
        events.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));

    params.resume_native_id = Some(id.clone());
    params.initial_prompt = Some("second turn".into());
    let (live, events) = start(&adapter, params);
    assert_eq!(live.native_session_id().as_deref(), Some(id.as_str()));
    requests.recv_timeout(TIMEOUT).unwrap();
    requests.recv_timeout(TIMEOUT).unwrap();
    let body = requests.recv_timeout(TIMEOUT).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages[0]["content"], "first turn");
    assert_eq!(messages[1]["reasoning_content"], "plan");
    assert_eq!(messages[3]["reasoning_content"], "plan");
    assert_eq!(messages[4]["tool_call_id"], "write");
    assert_eq!(messages[5]["content"], "second turn");
    assert_completed(&turn_events(&events));
    server.join().unwrap();
}

#[test]
fn steering_reaches_the_next_step_and_interrupt_unblocks_stalled_sse() {
    let home = tempfile::tempdir().unwrap();
    let (release_first, first_gate) = mpsc::channel();
    let (release_last, last_gate) = mpsc::channel();
    let (url, requests, server) = server(vec![
        Reply {
            status: "200 OK",
            mime: "text/event-stream",
            body: concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n",
                "data: [DONE]"
            )
            .into(),
            release: Some(first_gate),
        },
        Reply {
            status: "200 OK",
            mime: "text/event-stream",
            body: "data: {\"choices\":[{\"delta\":{\"content\":\"second\"}}]}\n\n".into(),
            release: Some(last_gate),
        },
        Reply::text("retried"),
    ]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
    let (live, events) = start(&adapter, params);
    live.send("initial").unwrap();
    let first = through(
        &events,
        |event| matches!(event, AgentEvent::Delta { text, .. } if text == "first"),
    );
    assert!(
        first
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnStarted { .. }))
    );
    live.steer("follow-up").unwrap();
    release_first.send(()).unwrap();
    requests.recv_timeout(TIMEOUT).unwrap();
    let second = requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(second["messages"][2]["content"], "follow-up");
    through(
        &events,
        |event| matches!(event, AgentEvent::Delta { text, .. } if text == "second"),
    );
    live.interrupt().unwrap();
    let seen = turn_events(&events);
    assert!(seen.iter().any(|event| matches!(
        event,
        AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted,
            ..
        }
    )));
    release_last.send(()).unwrap();
    live.send("next turn").unwrap();
    let retry = requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(retry["messages"], json!([
        {"role":"user","content":"initial"},
        {"role":"assistant","content":"first"},
        {"role":"user","content":"follow-up\n\nnext turn"},
    ]));
    assert_completed(&turn_events(&events));
    server.join().unwrap();
}

#[test]
fn steered_input_survives_http_failure_and_unanswered_user_is_rolled_back() {
    let home = tempfile::tempdir().unwrap();
    let (release, gate) = mpsc::channel();
    let (url, requests, server) = server(vec![
        Reply {
            status: "500 Internal Server Error",
            release: Some(gate),
            ..Reply::json(json!({"error":{"message":"temporary error"}}))
        },
        Reply::text("recovered"),
    ]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
    let (live, events) = start(&adapter, params);
    live.send("failed prompt").unwrap();
    requests.recv_timeout(TIMEOUT).unwrap();
    live.steer("first addition").unwrap();
    live.steer("second addition").unwrap();
    release.send(()).unwrap();
    let failed = turn_events(&events);
    let visible: Vec<_> = failed.iter().filter_map(|event| match event {
        AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } => Some(text.as_str()),
        _ => None,
    }).collect();
    assert_eq!(visible, ["failed prompt", "first addition", "second addition"]);
    assert!(failed.iter().any(|event| matches!(
        event,
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. }
            if message.contains("HTTP 500") && message.contains("追加指示は次の送信に引き継ぎます")
    )));
    let native_id = live.native_session_id().unwrap();
    let history = fs::read(home.path().join(format!(".hisyocode/deepseek-sessions/{native_id}.json"))).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&history).unwrap(), json!([]));
    live.send("retry").unwrap();
    let retry = requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(retry["messages"], json!([
        {"role":"user","content":"first addition\n\nsecond addition\n\nretry"},
    ]));
    assert_completed(&turn_events(&events));
    server.join().unwrap();
}

#[test]
fn interrupt_before_first_completion_rolls_back_only_the_unanswered_input() {
    let home = tempfile::tempdir().unwrap();
    let (release, gate) = mpsc::channel();
    let (url, requests, server) = server(vec![
        Reply {
            status: "200 OK",
            mime: "text/event-stream",
            body: "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n".into(),
            release: Some(gate),
        },
        Reply::text("done"),
    ]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
    let (live, events) = start(&adapter, params);
    live.send("unanswered").unwrap();
    requests.recv_timeout(TIMEOUT).unwrap();
    through(&events, |event| matches!(event, AgentEvent::Delta { text, .. } if text == "partial"));
    live.steer("keep this").unwrap();
    live.interrupt().unwrap();
    let seen = turn_events(&events);
    assert!(seen.iter().any(|event| matches!(event,
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. })));
    release.send(()).unwrap();
    live.send("next").unwrap();
    let next = requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(next["messages"], json!([{"role":"user","content":"keep this\n\nnext"}]));
    assert_completed(&turn_events(&events));
    server.join().unwrap();
}

#[test]
fn abnormal_finish_reasons_fail_the_turn_without_saving_partial_answers() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = server(vec![
        Reply {
            status: "200 OK",
            mime: "text/event-stream",
            body: concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"length\"}]}\n\n",
                "data: [DONE]\n\n",
            ).into(),
            release: None,
        },
        Reply::json(json!({"choices":[{"message":{"content":"partial"},"finish_reason":"content_filter"}]})),
        Reply::text("recovered"),
    ]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
    let (live, events) = start(&adapter, params);
    for (prompt, error) in [("sse", "出力上限"), ("json", "コンテンツフィルター"), ("retry", "")] {
        live.send(prompt).unwrap();
        let request = requests.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(request["messages"], json!([{"role":"user","content":prompt}]));
        let seen = turn_events(&events);
        if error.is_empty() {
            assert_completed(&seen);
        } else {
            assert!(seen.iter().any(|event| matches!(
                event,
                AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. }
                    if message.contains(error)
            )));
        }
    }
    server.join().unwrap();
}

#[test]
fn next_request_serializes_empty_assistant_content_as_a_string() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = server(vec![
        Reply::json(json!({"choices":[{"message":{"content":null},"finish_reason":"stop"}]})),
        Reply::text("done"),
    ]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
    let (live, events) = start(&adapter, params);
    live.send("first").unwrap();
    requests.recv_timeout(TIMEOUT).unwrap();
    assert_completed(&turn_events(&events));
    live.send("next").unwrap();
    let next = requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(next["messages"][1], json!({"role":"assistant","content":""}));
    assert_completed(&turn_events(&events));
    server.join().unwrap();
}

#[test]
fn http_errors_redact_the_request_key() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = server(vec![Reply {
        status: "401 Unauthorized",
        ..Reply::json(json!({"error": {"message": format!("invalid key {TEST_KEY}")}}))
    }]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::Supervised);
    let (live, events) = start(&adapter, params);
    live.send("task").unwrap();
    requests.recv_timeout(TIMEOUT).unwrap();
    let seen = turn_events(&events);
    assert!(seen.iter().any(|event| matches!(
        event,
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. }
            if message.contains("HTTP 401") && message.contains("invalid key ***") && !message.contains(TEST_KEY)
    )));
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn interrupt_terminates_running_shell() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = server(vec![Reply::tools(vec![call(
        "shell",
        "run_shell",
        json!({"command": "echo ready; sleep 30; touch survived"}),
    )])]);
    let (adapter, params) = setup(home.path(), url, PermissionMode::FullAccess);
    let survived = params.cwd.join("survived");
    let (live, events) = start(&adapter, params);
    live.send("task").unwrap();
    through(
        &events,
        |event| matches!(event, AgentEvent::Delta { stream: DeltaStream::CommandOutput, text, .. } if text == "ready\n"),
    );
    live.interrupt().unwrap();
    assert!(turn_events(&events).iter().any(|event| matches!(
        event,
        AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted,
            ..
        }
    )));
    assert!(!survived.exists());
    requests.recv_timeout(TIMEOUT).unwrap();
    server.join().unwrap();
}
