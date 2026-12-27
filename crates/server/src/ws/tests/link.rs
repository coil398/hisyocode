use super::*;

#[test]
pub(super) fn desktop_shutdown_waits_for_start_turn_and_approval() {
    use hisyocode_core::agent::{
        Adapter, AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest,
        Availability, Capabilities, FakeAdapter, FakeRule, FakeScript, Live, ProviderId,
        RunStatus, SessionStatus, StartParams, Supervisor, TurnOutcome,
    };
    use hisyocode_core::agent::supervisor_rpc::SupervisorCall;
    use serde_json::json;

    struct GatedStart {
        pub(super) fake: FakeAdapter,
        pub(super) entered: mpsc::Sender<()>,
        pub(super) release: Mutex<mpsc::Receiver<()>>,
    }
    impl Adapter for GatedStart {
        fn id(&self) -> ProviderId { self.fake.id() }
        fn capabilities(&self) -> Capabilities { self.fake.capabilities() }
        fn probe(&self) -> Availability { self.fake.probe() }
        fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            self.entered.send(()).unwrap();
            lock(&self.release).recv_timeout(IO_TIMEOUT).unwrap();
            self.fake.start(params, events)
        }
    }

    let _home = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let mut script = FakeScript::new("desktop-update");
    script.rules.extend([
        FakeRule {
            text: "run".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "turn".into() }],
        },
        FakeRule {
            text: "ask".into(),
            events: vec![
                AgentEvent::Status { status: RunStatus::WaitingApproval },
                AgentEvent::Approval { request: ApprovalRequest {
                    id: "approval".into(), turn_id: "turn".into(), item_id: None,
                    kind: ApprovalKind::Command { command: "echo fixture".into(), cwd: home.display().to_string() },
                    detail: None, reason: None, diff: None,
                }},
                AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
            ],
        },
    ]);
    let (entered, starting) = mpsc::channel();
    let (proceed, release) = mpsc::channel();
    let supervisor = Supervisor::new(vec![Arc::new(GatedStart {
        fake: FakeAdapter::new(script), entered, release: Mutex::new(release),
    })]);
    let (link, token) = hisyocode_core::text::links::background_credential().unwrap();
    let server = Server::bind_with_links(
        (Ipv4Addr::LOCALHOST, 0).into(), OsIssuer, MemoryBackend::with_supervisor(supervisor.handle()),
        Arc::new(SystemTime::now), crate::mcp::mcp_auth::Authorization::memory(), Some(link),
    ).unwrap();
    let port = server.local_addr().port();
    let rpc = |method, params| {
        let body = json!({"id":method,"method":method,"body":params}).to_string();
        let auth = crate::link_identity::authorization(&token, "POST", "/rpc", body.as_bytes()).unwrap();
        let (status, response) = http_exchange(port, &format!(
            "POST /rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: {auth}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ));
        assert_eq!(status, 200);
        let response: RpcResponse = serde_json::from_slice(&response).unwrap();
        assert_eq!(response.error, None, "{response:?}");
        response.body.unwrap()
    };
    let thread = thread::scope(|scope| {
        let start = scope.spawn(|| {
            let (status, response) = supervisor_http(port, &token, &SupervisorCall::Start {
                provider: ProviderId("fake".into()),
                params: StartParams {
                    project: None, cwd: home.clone(), location: Default::default(), account_profile: None,
                    side_session: false, additional_folders: Vec::new(), initial_prompt: None, model: None,
                    permission_mode: hisyocode_core::session::PermissionMode::Supervised,
                    resume_native_id: None, fork_from_native_id: None, service_tier: None, effort: None,
                },
            });
            assert_eq!(status, 200);
            let response: RpcResponse = serde_json::from_slice(&response).unwrap();
            assert_eq!(response.error, None, "{response:?}");
            serde_json::from_value::<Result<hisyocode_core::agent::ThreadId, AgentError>>(response.body.unwrap())
                .unwrap().unwrap()
        });
        starting.recv_timeout(IO_TIMEOUT).unwrap();
        assert_eq!(lock(&server.shared.desktop_work).requests, 1);
        assert_eq!(rpc(crate::SUPERVISOR_CALL, json!({"op":"snapshot","probeProviders":false}))["Ok"]["threads"], json!([]));
        assert_eq!(rpc(crate::DESKTOP_SHUTDOWN_WHEN_IDLE, json!({}))["ok"], true);
        assert_eq!(
            server.check_desktop_shutdown(),
            DesktopShutdownCheck::Deferred("requests=1 starting=1".into()),
        );
        proceed.send(()).unwrap();
        start.join().unwrap()
    });
    let until = |status, approval_pending| {
        let deadline = Instant::now() + IO_TIMEOUT;
        while supervisor.status(&thread) != Some(status)
            || supervisor.pending_ids(&thread).unwrap().is_some_and(|ids| ids.contains("approval")) != approval_pending
        {
            assert!(Instant::now() < deadline, "waiting for {status:?}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    rpc("agent.send", json!({"threadId":thread,"text":"run"}));
    until(SessionStatus::Running, false);
    assert_eq!(
        server.check_desktop_shutdown(),
        DesktopShutdownCheck::Deferred(format!("running=1({}:Running)", thread.0)),
    );
    rpc("agent.send", json!({"threadId":thread,"text":"ask"}));
    until(SessionStatus::WaitingApproval, true);
    assert_eq!(
        server.check_desktop_shutdown(),
        DesktopShutdownCheck::Deferred(format!("waiting=1({}:p=1)", thread.0)),
    );
    supervisor.approve(&thread, "approval", ApprovalDecision::Accept).unwrap();
    until(SessionStatus::Idle, false);
    assert_eq!(server.check_desktop_shutdown(), DesktopShutdownCheck::Ready);
    assert!(server.stop.load(Ordering::SeqCst));
}

#[test]
fn shutdown_owned_supervisor_only_stops_owned_supervisor() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript, ProviderId, SessionStatus, StartParams, Supervisor};

    let params = || StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: std::env::temp_dir(),
        additional_folders: Vec::new(),
        model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: None,
        fork_from_native_id: None,
        effort: None,
        service_tier: None,
        location: Default::default(),
    };

    let external = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("external")))]);
    let ext_thread = external.start(&ProviderId("fake".into()), params()).unwrap();
    let (ext_server, _) = started_with(MemoryBackend::with_supervisor(external.handle()));
    assert!(!ext_server.shared.owns_supervisor);
    ext_server.shutdown_owned_supervisor();
    assert_eq!(external.status(&ext_thread), Some(SessionStatus::Idle));

    let owned = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("owned")))]);
    let owned_observer = owned.handle();
    let owned_thread = owned.start(&ProviderId("fake".into()), params()).unwrap();
    let (owned_server, _) = started_with(MemoryBackend::with_supervisor(owned));
    assert!(owned_server.shared.owns_supervisor);
    owned_server.shutdown_owned_supervisor();
    assert_ne!(owned_observer.status(&owned_thread), Some(SessionStatus::Idle));
}

#[test]
fn desktop_shutdown_is_a_write_and_requires_a_desktop_link() {
    let (server, _) = started();
    let call = |ticket: Ticket| {
        let mut socket = dial(server.local_addr().port(), "/", Some(bearer_header(&ticket))).unwrap();
        socket.send(Message::text(serde_json::json!({
            "id":"shutdown", "method":crate::DESKTOP_SHUTDOWN_WHEN_IDLE, "body":{},
        }).to_string())).unwrap();
        read_response(&mut socket)
    };
    assert_eq!(call(read_ticket_for(&server)).error.as_deref(), Some("read only"));
    assert_eq!(call(ticket_for(&server)).error.as_deref(), Some("desktop background only"));
    assert!(!server.stop_desktop_when_idle());
}

#[test]
pub(super) fn agent_delegate_runs_outside_rpc_worker_and_does_not_block_the_socket() {
    use hisyocode_core::agent::{Adapter, AgentError, AgentEvent, Availability, Capabilities, FakeAdapter, FakeScript, Live, ProviderId, StartParams, Supervisor};
    use serde_json::json;

    struct GatedStart {
        pub(super) fake: FakeAdapter,
        pub(super) starting: mpsc::Sender<()>,
        pub(super) proceed: Mutex<mpsc::Receiver<()>>,
    }

    impl Adapter for GatedStart {
        fn id(&self) -> ProviderId { self.fake.id() }
        fn capabilities(&self) -> Capabilities { self.fake.capabilities() }
        fn probe(&self) -> Availability { self.fake.probe() }
        fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            if params.initial_prompt.is_some() {
                self.starting.send(()).unwrap();
                lock(&self.proceed).recv_timeout(Duration::from_secs(8)).unwrap();
            }
            self.fake.start(params, events)
        }
    }

    let _home = crate::backend::IsolatedHome::new();
    let (starting, child_entered) = mpsc::channel();
    let (proceed, resume) = mpsc::channel();
    let sup = Supervisor::new(vec![Arc::new(GatedStart {
        fake: FakeAdapter::new(FakeScript::new("fake-native")), starting, proceed: Mutex::new(resume),
    })]);
    let parent = sup.start(&ProviderId("fake".into()), StartParams {
        project: None,
        cwd: hisyocode_core::sys::home_dir(), location: Default::default(), account_profile: None,
        side_session: false, additional_folders: Vec::new(), initial_prompt: None, model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised, resume_native_id: None, fork_from_native_id: None,
        service_tier: None, effort: None,
    }).unwrap();
    let (server, _) = started_with(MemoryBackend::with_supervisor(sup.handle()));
    let code = server.issue_code(Duration::from_secs(120));
    let ticket = server.redeem(&code).unwrap();
    let port = server.local_addr().port();
    let mut socket = dial(port, "/", Some(bearer_header(&ticket))).unwrap();
    let request = |id, method, body| Message::text(json!({"id":id, "method":method, "body":body}).to_string());
    socket.send(request("delegate", "agent.delegate", json!({
        "parentThreadId": parent, "provider": "fake", "task": "delayed"
    }))).unwrap();
    child_entered.recv_timeout(Duration::from_secs(2)).unwrap();
    socket.send(request("list", "agent.list", json!({}))).unwrap();
    let listed = read_response(&mut socket);
    assert_eq!(listed.id, "list");
    assert_eq!(listed.body.unwrap().as_array().unwrap().len(), 1);

    socket.send(request("stop", "agent.stop", json!({"threadId": parent}))).unwrap();
    let stopped = read_response(&mut socket);
    assert_eq!(stopped.id, "stop");
    assert_eq!(stopped.error, None);
    proceed.send(()).unwrap();
    let delegated = read_response(&mut socket);
    assert_eq!(delegated.id, "delegate");
    assert!(delegated.error.is_none(), "{:?}", delegated.error);
}

#[test]
pub(super) fn a_new_websocket_reconnects_to_the_same_approval_and_turn() {
    use crate::rpc::agent_rpc::AgentEventsResult;
    use crate::backend::{CoreBackend, IsolatedHome};
    use crate::link_identity::{authorization_at, Challenge, Proof};
    use hisyocode_core::agent::{
        Adapter, AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest,
        Availability, Capabilities, EventWindow, FakeAdapter, FakeRule, FakeScript, ItemKind,
        Live, ProviderId, StartParams, Supervisor, ThreadId, ThreadInfo, TurnOutcome,
    };
    use serde_json::json;

    struct CountStarts {
        pub(super) fake: FakeAdapter,
        pub(super) starts: Arc<AtomicU64>,
    }

    impl Adapter for CountStarts {
        fn id(&self) -> ProviderId { self.fake.id() }
        fn capabilities(&self) -> Capabilities { self.fake.capabilities() }
        fn probe(&self) -> Availability { self.fake.probe() }

        fn start(
            &self, params: StartParams, events: mpsc::Sender<AgentEvent>,
        ) -> Result<Box<dyn Live>, AgentError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.fake.start(params, events)
        }
    }

    let _home = IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let starts = Arc::new(AtomicU64::new(0));
    let mut script = FakeScript::new("same-native-session");
    script.rules.push(FakeRule {
        text: "run once".into(),
        events: vec![
            AgentEvent::TurnStarted { turn_id: "one-turn".into() },
            AgentEvent::Approval { request: ApprovalRequest {
                id: "same-approval".into(),
                turn_id: "one-turn".into(),
                item_id: None,
                kind: ApprovalKind::Command { command: "echo fixture".into(), cwd: home.display().to_string() },
                detail: None, reason: None, diff: None,
            } },
            AgentEvent::ApprovalResolved {
                approval_id: "same-approval".into(),
                decision: Some(ApprovalDecision::Accept),
            },
            AgentEvent::TurnCompleted { turn_id: "one-turn".into(), outcome: TurnOutcome::Completed },
        ],
    });
    let supervisor = Supervisor::new(vec![Arc::new(CountStarts {
        fake: FakeAdapter::new(script), starts: Arc::clone(&starts),
    })]);
    let (link, token) = hisyocode_core::text::links::background_credential().unwrap();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let server = Server::bind_with_links(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), OsIssuer,
        CoreBackend::with_supervisor(supervisor), Arc::new(move || now),
        crate::mcp::mcp_auth::Authorization::memory(), Some(link),
    ).unwrap();
    let port = server.local_addr().port();
    let connect = || {
        let signed = authorization_at(&token, "GET", "/ws", b"", now).unwrap();
        dial(port, "/ws", Some(header_value(&signed))).unwrap()
    };
    type Client<'a> = dyn FnMut(&str, serde_json::Value) -> RpcResponse + 'a;
    let checked = |client: &mut Client<'_>, method: &str, body| {
        let response = client(method, body);
        assert_eq!(response.id, method);
        assert_eq!(response.error, None, "{response:?}");
        response.body.unwrap()
    };
    let events = |client: &mut Client<'_>, id: &ThreadId, since_seq| {
        let body = checked(client, "agent.eventsBatch", json!({
            "threads": [{"threadId": id, "sinceSeq": since_seq}]
        }));
        let result: AgentEventsResult = serde_json::from_value(body[id.as_str()].clone()).unwrap();
        match result {
            AgentEventsResult::Window(window) => window,
            AgentEventsResult::Error(error) => panic!("{error}"),
        }
    };
    let until = |client: &mut Client<'_>, id: &ThreadId, since_seq, predicate: &dyn Fn(&EventWindow) -> bool| {
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            let window = events(client, id, since_seq);
            assert!(!window.truncated);
            if predicate(&window) {
                break window;
            }
            assert!(Instant::now() < deadline, "agent events did not arrive: {window:?}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    let approval = |window: &EventWindow| window.events.iter().any(|entry| {
        matches!(&entry.event, AgentEvent::Approval { request }
            if request.id == "same-approval" && request.turn_id == "one-turn")
    });
    let mut a = connect();
    let (id, cursor) = {
        let mut client = |method: &str, body| {
            send_text(&mut a, &frame(method, method, body));
            read_response(&mut a)
        };
        let started = checked(&mut client, "agent.start", json!({
            "provider": "fake", "cwd": home, "location": { "type": "native" }
        }));
        let id = ThreadId(started["threadId"].as_str().unwrap().into());
        checked(&mut client, "agent.send", json!({"threadId": id, "text": "run once"}));
        let waiting = until(&mut client, &id, 0, &approval);
        (id, waiting.events.last().unwrap().seq)
    };
    a.close(None).unwrap();
    drop(a);

    // A new desktop client verifies the saved link, then signs each request
    // to /rpc. No new pairing, start, or resume request is made.
    let challenge = Challenge::new(&token).unwrap();
    let body = serde_json::to_string(&challenge).unwrap();
    let identity_path = crate::link_identity::PATH;
    let (status, response) = http_exchange(port, &format!(
        "POST {identity_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{body}", body.len()
    ));
    assert_eq!(status, 200);
    let proof: Proof = serde_json::from_slice(&response).unwrap();
    assert!(challenge.verifies(&token, &proof));
    let mut fresh_ws = connect();
    send_text(&mut fresh_ws, &frame("fresh", "agent.list", json!({})));
    assert_eq!(read_response(&mut fresh_ws).error, None);
    fresh_ws.close(None).unwrap();
    drop(fresh_ws);

    let mut b = |method: &str, args| {
        let body = frame(method, method, args);
        let signed = authorization_at(&token, "POST", "/rpc", body.as_bytes(), now).unwrap();
        let (status, response) = http_exchange(port, &format!(
            "POST /rpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: {signed}\r\nContent-Length: {}\r\n\r\n{body}", body.len()
        ));
        assert_eq!(status, 200, "{method}");
        serde_json::from_slice::<RpcResponse>(&response).unwrap()
    };
    let threads: Vec<ThreadInfo> =
        serde_json::from_value(checked(&mut b, "agent.list", json!({}))).unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].thread_id, id);
    assert_eq!(threads[0].native_session_id.as_deref(), Some("same-native-session"));
    assert_eq!(threads[0].pending_approvals_count, 1);
    let replay = events(&mut b, &id, 0);
    assert!(approval(&replay));
    assert!(replay.events.iter().any(|entry| entry.seq == cursor));
    assert!(events(&mut b, &id, cursor).events.iter().all(|entry| entry.seq > cursor));

    let decision = json!({
        "threadId": id, "approvalId": "same-approval", "decision": ApprovalDecision::Accept
    });
    checked(&mut b, "agent.approve", decision.clone());
    let completed = until(&mut b, &id, cursor, &|window| window.events.iter().any(|entry| {
        matches!(&entry.event, AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed }
            if turn_id == "one-turn")
    }));
    assert!(completed.events.iter().all(|entry| entry.seq > cursor));
    assert!(b("agent.approve", decision).error.is_some());

    let final_window = events(&mut b, &id, 0);
    let count = |predicate: &dyn Fn(&AgentEvent) -> bool| {
        final_window.events.iter().filter(|entry| predicate(&entry.event)).count()
    };
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(count(&|event| matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. }
        if text == "run once")), 1);
    assert_eq!(count(&|event| matches!(event, AgentEvent::TurnStarted { .. })), 1);
    assert_eq!(count(&|event| matches!(event, AgentEvent::Approval { .. })), 1);
    assert_eq!(count(&|event| matches!(event, AgentEvent::ApprovalResolved { .. })), 1);
    assert_eq!(count(&|event| matches!(event, AgentEvent::TurnCompleted { .. })), 1);
}

#[test]
fn phone_project_task_retries_failed_delivery_through_desktop_runner() {
    use crate::{backend::{CoreBackend, IsolatedHome}, phone::phone_sidebar::{PhoneSidebar, SidebarSnapshot}};
    use hisyocode_core::agent::{
        location::Location, AgentEvent, FakeAdapter, FakeRule, FakeScript, ItemKind, ItemPhase,
        ProjectLaunch, ProviderId, StartParams, Supervisor, TurnOutcome,
    };
    use hisyocode_core::agent_projects::{self, runner::Runner, tasks};
    use hisyocode_core::{session::PermissionMode, threads::ThreadKey};
    use serde_json::{json, Value};

    let _isolated = IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let project = agent_projects::create(&home, "開発".into(), String::new(), String::new(), vec![]).unwrap();
    let provider = ProviderId("codex".into());
    let mut script = FakeScript::new("phone-project-retry");
    script.provider_id = Some(provider.0.clone());
    script.rules.push(FakeRule {
        text: "/reply".into(),
        events: vec![
            AgentEvent::TurnStarted { turn_id: "reply".into() },
            AgentEvent::Item {
                turn_id: "reply".into(), item_id: "answer".into(), kind: ItemKind::AgentMessage,
                phase: ItemPhase::Completed, text: "報告の本文".into(), exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id: "reply".into(), outcome: TurnOutcome::Completed },
        ],
    });
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    hisyocode_core::event_replay::persist_supervised(home.clone(), &supervisor);
    let coordinator = || supervisor.start(&provider, StartParams {
        project: Some(ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: true }),
        cwd: home.clone(), side_session: false, account_profile: None, additional_folders: vec![],
        model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None,
        resume_native_id: None, fork_from_native_id: None, effort: None, service_tier: None,
        location: Location::Native,
    }).unwrap();
    let broken = coordinator();
    supervisor.send(&broken, "/reply").unwrap();
    let (exited, stopped) = mpsc::channel();
    let broken_thread = broken.clone();
    let subscription = supervisor.subscribe(Arc::new(move |event| {
        if event.thread_id == broken_thread && matches!(event.event, AgentEvent::Exited { .. }) {
            let _ = exited.send(());
        }
    }));
    supervisor.stop(&broken).unwrap();
    stopped.recv_timeout(IO_TIMEOUT).unwrap();
    supervisor.unsubscribe(subscription);
    let log = hisyocode_core::events::log_path(&home, broken.as_str()).unwrap();
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir(&log).unwrap();
    let ready = coordinator();

    tasks::set_coordinator(&home, &project.id, ThreadKey::for_runtime("codex", broken.as_str())).unwrap();
    let request = || tasks::TaskRequest {
        title: "仕事".into(), prompt: "/reply".into(),
        launch: tasks::TaskLaunch {
            provider: provider.clone(), account: None, auto_account: false, model: None, effort: None,
            permission: PermissionMode::Supervised, location: Location::Native,
            folder: home.clone(), additional_folders: vec![], worktree: false,
        },
    };
    let task = tasks::propose(&home, &project.id, request()).unwrap();
    let canceled = tasks::propose(&home, &project.id, request()).unwrap();

    let sidebar = PhoneSidebar::default();
    sidebar.publish(SidebarSnapshot {
        host_pins: false, collapsed_sections: Default::default(), groups: vec![], sections: vec![],
        projects: vec![], sessions: Arc::new(vec![]), thread_keys: Default::default(),
        project_boards: Default::default(), history: None,
    });
    let backend = CoreBackend::with_supervisor(supervisor.handle()).with_phone_sidebar(sidebar.clone());
    let (server, _) = started_with(backend);
    let web = crate::phone::phone_auth::issue(&home, "スマホ".into(), "PC".into(), DeviceKind::Web).unwrap();
    let rpc = |method, body| phone_response(
        &server.shared, &web.token, frame("phone", method, body).as_bytes(), DeviceKind::Web, false,
    );
    let task_action = |action, id: &_| rpc("phone.projectTask", json!({ "project": project.id, "action": action, "id": id }));
    for action in ["start", "cancel", "close"] {
        let reply = rpc("phone.projectTask", json!({ "project": project.id, "action": action }));
        assert_eq!(reply.error.as_deref(), Some("invalid request"));
    }
    assert_eq!(task_action("start", &task.id).error, None);
    assert_eq!(task_action("cancel", &canceled.id).error, None);
    let board = tasks::load(&home, &project.id).unwrap();
    assert_eq!(board.tasks.len(), 1);
    assert_eq!(board.tasks[0].state, tasks::TaskState::Open);
    assert!(board.tasks[0].thread.is_some());

    let runner = Arc::new(Runner::start(home.clone(), &supervisor, Default::default()).unwrap());
    sidebar.set_project_runner(&runner);
    let wait_for_board = |condition: &dyn Fn(&tasks::Board) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let board = tasks::load(&home, &project.id).unwrap();
            if condition(&board) {
                break board;
            }
            assert!(Instant::now() < deadline, "{board:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let delivery_error = || {
        let reply = rpc("phone.list", json!({ "project": project.id }));
        assert_eq!(reply.error, None);
        reply.body.unwrap()["projectBoard"]["deliveryError"].clone()
    };
    let failed = wait_for_board(&|board| board.delivery_error.is_some());
    assert_eq!(delivery_error(), json!(failed.delivery_error));
    tasks::set_coordinator(&home, &project.id, ThreadKey::for_runtime("codex", ready.as_str())).unwrap();
    assert_eq!(delivery_error(), json!(failed.delivery_error));

    let reply = rpc("phone.projectTask", json!({ "project": project.id, "action": "retry" }));
    assert_eq!(reply.error, None);
    assert_eq!(reply.body, Some(json!({ "ok": true })));
    wait_for_board(&|board| board.delivery_error.is_none() && board.tasks[0].reports.is_empty());
    assert_eq!(delivery_error(), Value::Null);
    assert_eq!(task_action("close", &task.id).error, None);
    assert_eq!(tasks::load(&home, &project.id).unwrap().tasks[0].state, tasks::TaskState::Closed);
}

#[test]
fn desktop_phone_list_reflects_saved_pin_edits_before_sidebar_republishes() {
    use crate::{backend::{CoreBackend, IsolatedHome}, phone::phone_sidebar::{
        PhoneSidebar, SidebarGroup, SidebarSection, SidebarSnapshot, SidebarThread,
    }};
    use hisyocode_core::{agent::Supervisor, threads::{MetaStore, ThreadKey}};
    use serde_json::{json, Value};

    let _isolated = IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    let sessions: Vec<_> = ["a", "b", "c"].into_iter()
        .map(|id| fixture_session(id, id, AgentKind::Codex)).collect();
    let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
    let [a, b, c] = keys.as_slice() else { unreachable!() };
    let mut meta = MetaStore::default();
    meta.set_pins(&keys, 1);
    meta.save(&home).unwrap();
    let sidebar = PhoneSidebar::default();
    sidebar.publish(SidebarSnapshot {
        host_pins: true,
        collapsed_sections: Default::default(),
        groups: vec![SidebarGroup { id: "folder:example".into(), name: "example".into(), open: true }],
        sections: vec![SidebarSection {
            id: "host/pinned".into(), name: "ピン留め".into(), group: None, unread_count: 0, collapsed: false,
            threads: sessions.iter().zip(&keys).map(|(session, key)| SidebarThread {
                key: key.clone(), thread_id: session.id.0.clone(), title: session.id.0.clone(),
                provider: "codex".into(), agent: "Codex".into(), subtitle: String::new(),
                status: "completed", status_label: "完了", status_hint: None,
                unread: false, unread_children: 0, pin: meta.threads[key].pin, active: true, depth: 0, children_open: None,
                origin_group: Some("folder:example".into()), origin_kind: "settled",
                started_at: None, elapsed: None, sleeping_since: None, sleeping: None, completed_at: None, completed_ago: None,
            }).collect(),
        }],
        projects: Vec::new(),
        sessions: Arc::new(sessions),
        thread_keys: keys.iter().cloned().collect(),
        project_boards: Default::default(),
        history: None,
    });
    let backend = CoreBackend::with_supervisor(Supervisor::new(Vec::new())).with_phone_sidebar(sidebar.clone());
    let (server, _) = started_with(backend);
    let web = crate::phone::phone_auth::issue(&home, "スマホ".into(), "PC".into(), DeviceKind::Web).unwrap();
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::builder().timeout(IO_TIMEOUT).build().unwrap();
    let rpc = |method, body| {
        let response = client.post(format!("{origin}/phone")).header("origin", &origin)
            .header("cookie", format!("hisyocode_web={}", web.token))
            .body(frame("phone", method, body)).send().unwrap();
        let reply: RpcResponse = serde_json::from_str(&response.text().unwrap()).unwrap();
        assert!(reply.error.is_none(), "{:?}", reply.error);
        reply.body.unwrap()
    };
    let pins = |list: &Value| -> Vec<(Value, Value)> {
        list["sections"].as_array().unwrap().iter().flat_map(|section| section["threads"].as_array().unwrap())
            .filter(|row| !row["pin"].is_null()).map(|row| (row["key"].clone(), row["pin"].clone())).collect()
    };
    assert_eq!(pins(&rpc("phone.list", json!({}))), vec![(json!(a), json!(0)), (json!(b), json!(1)), (json!(c), json!(2))]);

    rpc("phone.pinThread", json!({ "key": c, "pin": { "action": "relative", "target": a, "after": false } }));
    assert_eq!(pins(&rpc("phone.list", json!({}))), vec![(json!(c), json!(0)), (json!(a), json!(1)), (json!(b), json!(2))]);

    rpc("phone.pinThread", json!({ "key": a, "pin": { "action": "unpin" } }));
    let list = rpc("phone.list", json!({}));
    assert_eq!(list["sections"][0]["id"], "host/pinned");
    assert_eq!(pins(&list), vec![(json!(c), json!(0)), (json!(b), json!(2))]);
    assert_eq!(list["sections"][1]["id"], "folder:example");
    assert_eq!(list["sections"][2]["id"], "folder:example/settled");
    assert_eq!(list["sections"][2]["threads"][0]["key"], json!(a));
    assert_eq!(list["sections"][2]["threads"][0]["pin"], Value::Null);
    assert_eq!(sidebar.snapshot().unwrap().sections[0].threads[0].pin, Some(0));
}

#[test]
fn pin_and_read_sync_across_two_pc_sockets_and_phone() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript, ProviderId, StartParams, Supervisor};
    use hisyocode_core::session::{AgentKind, PermissionMode};
    use hisyocode_core::providers::provider_switch::{self, ProviderSwitchStore, SwitchChain, SwitchSegment};
    use hisyocode_core::threads::ThreadKey;
    use hisyocode_core::ui_prefs::ThreadReads;
    use serde_json::{json, Value};

    let home = tempfile::tempdir().unwrap();
    let adapter = |provider: &str, native| {
        let mut script = FakeScript::new(native);
        script.provider_id = Some(provider.into());
        Arc::new(FakeAdapter::new(script)) as Arc<dyn hisyocode_core::agent::Adapter>
    };
    let supervisor = Supervisor::new(vec![adapter("codex", "a"), adapter("claude", "b")]);
    let start = |provider: &str| supervisor.start(&ProviderId(provider.into()), StartParams {
        project: None,
        cwd: home.path().to_owned(), location: Default::default(), account_profile: None,
        side_session: false, additional_folders: Vec::new(), initial_prompt: None, model: None,
        permission_mode: PermissionMode::Supervised, resume_native_id: None, fork_from_native_id: None,
        service_tier: None, effort: None,
    }).unwrap();
    let (a, b, switched) = (start("codex"), start("claude"), start("claude"));
    let a_key = ThreadKey(format!("codex/{}", a.0));
    let b_key = ThreadKey(format!("claude/{}", b.0));
    let switched_key = ThreadKey(format!("claude/{}", switched.0));
    let segment = |key: ThreadKey, provider: &str| SwitchSegment {
        key, provider: provider.into(), model: None, started_at: None,
    };
    let mut switches = ProviderSwitchStore::default();
    switches.chains.insert(a_key.clone(), SwitchChain {
        anchor: a_key.clone(), pending: None,
        segments: vec![segment(a_key.clone(), "codex"), segment(switched_key.clone(), "claude")],
    });
    provider_switch::save(home.path(), &switches).unwrap();
    let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
    backend.phone_home = Some(home.path().into());
    backend.insert_session(fixture_session(&a.0, "A", AgentKind::Codex));
    backend.insert_session(fixture_session(&b.0, "B", AgentKind::Claude));
    backend.insert_session(fixture_session(&switched.0, "Switched", AgentKind::Claude));
    backend.set_now(500);
    let mut meta = backend.load_threads().unwrap();
    meta.set_pins(&[a_key.clone(), b_key.clone()], 20);
    backend.save_threads(&meta).unwrap();
    let mut reads = ThreadReads::default();
    reads.0.entry(a_key.clone()).or_default().observed = Some((10, 2));
    reads.save(home.path()).unwrap();

    let (server, _) = started_with(backend);
    let port = server.local_addr().port();
    let mut first = dial(port, "/", Some(bearer_header(&ticket_for(&server)))).unwrap();
    let mut second = dial(port, "/", Some(bearer_header(&ticket_for(&server)))).unwrap();
    let mut read_only = dial(port, "/", Some(bearer_header(&read_ticket_for(&server)))).unwrap();
    let call = |socket: &mut WebSocket<TcpStream>, method, body| {
        socket.send(Message::text(frame("sidebar", method, body))).unwrap();
        read_response(socket)
    };
    let ok = |socket: &mut WebSocket<TcpStream>, method, body| {
        let reply = call(socket, method, body);
        assert_eq!(reply.error, None);
        reply.body.unwrap()
    };
    let state = |socket: &mut WebSocket<TcpStream>, thread: &hisyocode_core::agent::ThreadId| {
        ok(socket, "agent.list", json!({})).as_array().unwrap().iter()
            .find(|row| row["threadId"] == json!(thread)).unwrap()["sidebar"].clone()
    };
    assert_eq!(state(&mut first, &a)["pin"], 0);
    assert_eq!(state(&mut second, &a)["unread"], true);
    assert_eq!(state(&mut second, &switched)["key"], a_key.0);
    assert_eq!(state(&mut second, &switched)["unread"], true);
    let reorder = json!({ "threadId": switched, "pin": { "action": "relative", "target": b_key, "after": true } });
    assert_eq!(call(&mut read_only, "agent.pinThread", reorder.clone()).error.as_deref(), Some("read only"));
    ok(&mut first, "agent.pinThread", reorder);
    assert_eq!(state(&mut second, &b)["pin"], 0);
    assert_eq!(state(&mut second, &a)["pin"], 1);
    assert_eq!(state(&mut second, &a)["updatedAt"], 500);
    ok(&mut first, "agent.setThreadRead", json!({ "threadId": a, "observed": [9, 2], "unread": false }));
    assert_eq!(state(&mut second, &a)["unread"], true);
    ok(&mut first, "agent.setThreadRead", json!({ "threadId": switched, "observed": [10, 2], "unread": false }));
    assert_eq!(state(&mut second, &a)["unread"], false);

    let web = crate::phone::phone_auth::issue(home.path(), "スマホ".into(), "PC".into(), DeviceKind::Web).unwrap();
    let origin = format!("http://{}", server.local_addr());
    let client = reqwest::blocking::Client::new();
    let phone = |method, body| {
        let response = client.post(format!("{origin}/phone")).header("origin", &origin)
            .header("cookie", format!("hisyocode_web={}", web.token))
            .body(frame("phone", method, body)).send().unwrap();
        let reply: Value = serde_json::from_str(&response.text().unwrap()).unwrap();
        assert!(reply["error"].is_null(), "{reply}");
        reply["body"].clone()
    };
    let list = phone("phone.list", json!({}));
    assert_eq!(list[0]["threads"][0]["key"], b_key.0);
    assert_eq!(list[0]["threads"][1]["unread"], false);
    assert_eq!(list[0]["threads"].as_array().unwrap().len(), 2);
    let detail = phone("phone.detail", json!({ "key": switched_key, "threadId": switched }));
    assert_eq!(detail["thread"]["key"], a_key.0);
    assert_eq!(detail["thread"]["pin"], 1);
    phone("phone.pinThread", json!({ "key": switched_key, "threadId": switched, "pin": { "action": "unpin" } }));
    assert!(state(&mut second, &a)["pin"].is_null());
    let pinned = ok(&mut first, "threads.pin", json!({ "key": switched_key }));
    assert_eq!(pinned["undo"]["key"], a_key.0);
    assert_eq!(state(&mut second, &a)["pin"], 1);
    assert_eq!(state(&mut second, &switched)["pin"], 1);
    ok(&mut first, "threads.unpin", json!({ "key": switched_key }));
    assert!(state(&mut second, &a)["pin"].is_null());
    phone("phone.pinThread", json!({ "key": switched_key, "threadId": switched, "pin": { "action": "pin" } }));
    phone("phone.pinThread", json!({ "key": b_key, "pin": { "action": "unpin" } }));
    phone("phone.read", json!({ "key": switched_key, "threadId": switched, "unread": true }));
    assert!(state(&mut second, &b)["pin"].is_null());
    assert_eq!(state(&mut first, &a)["unread"], true);
    let host_key = a_key.clone();
    server.with_backend(move |backend| assert_eq!(backend.threads().threads[&host_key].pin, Some(1)));
    assert!(ThreadReads::load(home.path()).0[&a_key].unread());

    for placement in [
        hisyocode_core::threads::Placement::Snoozed { until: 600 },
        hisyocode_core::threads::Placement::Archived { at: 500 },
        hisyocode_core::threads::Placement::Settled { at: 500 },
    ] {
        let key = a_key.clone();
        server.with_backend(move |backend| {
            let mut meta = backend.load_threads().unwrap();
            meta.threads.get_mut(&key).unwrap().placement = placement;
            backend.save_threads(&meta).unwrap();
        });
        assert!(state(&mut second, &a)["pin"].is_null());
        assert!(state(&mut second, &switched)["pin"].is_null());
    }
}

#[test]
fn agent_rpc_linked_project_git_reads_switches_and_transfers_the_host_checkout() {
    use hisyocode_core::agent::Supervisor;
    use hisyocode_core::git::project_git::{PatchUpdate, Refresh, UntrackedPatch};
    use serde_json::{json, Value};

    let _home = crate::backend::IsolatedHome::new();
    let repo = hisyocode_core::sys::home_dir().join("checkout");
    let cwd = repo.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let git = |args: &[&str]| {
        let output = hisyocode_core::sys::cmd("git").current_dir(&repo).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-b", "main"]);
    git(&["config", "core.hooksPath", ".git/hooks"]);
    git(&["config", "core.autocrlf", "false"]);
    git(&["config", "commit.gpgsign", "false"]);
    let tracked = repo.join("tracked.txt");
    std::fs::write(&tracked, "original\n").unwrap();
    git(&["add", "tracked.txt"]);
    git(&["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-m", "initial"]);
    std::fs::write(&tracked, "staged\n").unwrap();
    git(&["add", "tracked.txt"]);
    std::fs::write(&tracked, "staged\nunstaged\n").unwrap();
    std::fs::write(cwd.join("new.txt"), "new\n").unwrap();

    let (_, token) = hisyocode_core::text::links::issue("git test").unwrap();
    let (server, _) = started_with(MemoryBackend::with_supervisor(Supervisor::new(Vec::new())));
    let port = server.local_addr().port();
    let project = crate::rpc::agent_rpc::RemoteDirectory { cwd: cwd.clone(), location: Default::default() };
    let exchange = |token: &str, mut body: Value| {
        if body.get("project").is_none() { body["project"] = json!(project); }
        let rpc = json!({"id": "git", "method": "agent.projectGit", "body": body}).to_string();
        http_exchange(port, &format!(
            "POST /rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{rpc}",
            rpc.len()
        ))
    };
    let call = |body| {
        let (status, response) = exchange(&token, body);
        assert_eq!(status, 200);
        serde_json::from_slice::<RpcResponse>(&response).unwrap()
    };
    let source = project.clone();
    let creation = call(json!({"op": "createWorktree", "title": "Transfer", "branch": "transfer", "base": "main"}));
    assert_eq!(creation.error, None);
    let tree: hisyocode_core::remote::transfer::CreatedWorktree = serde_json::from_value(creation.body.unwrap()).unwrap();
    assert!(tree.created);

    let captured = call(json!({"op": "captureChanges"}));
    assert_eq!(captured.error, None);
    let changes: serde_json::Value = captured.body.unwrap();
    assert_eq!(changes["tracked_files"], json!(["tracked.txt"]));
    assert_eq!(changes["untracked_files"][0]["path"], "work/new.txt");
    let same = call(json!({"op": "sameWorkingTree", "other": source}));
    assert_eq!(same.error, None);
    assert_eq!(same.body, Some(json!(true)));

    let apply = json!({
        "op": "applyChanges", "changes": changes, "project": {
            "cwd": tree.worktree_root, "location": project.location,
        },
    });
    assert_eq!(exchange("invalid-token", apply.clone()).0, 401);
    let (status, applied) = exchange(&token, apply);
    assert_eq!(status, 200);
    let applied: RpcResponse = serde_json::from_slice(&applied).unwrap();
    assert_eq!(applied.error, None);
    assert_eq!(applied.body.unwrap()["applied_tracked"], 1);
    assert_eq!(std::fs::read_to_string(tree.worktree_root.join("tracked.txt")).unwrap(), "staged\nunstaged\n");
    assert_eq!(std::fs::read_to_string(tree.worktree_root.join("work/new.txt")).unwrap(), "new\n");
    assert!(call(json!({"op": "cleanupWorktree", "path": repo})).error.is_some());
    let (status, response) = exchange(&token, json!({
        "op": "cleanupWorktree", "path": tree.worktree_root,
        "project": { "cwd": tree.worktree_root, "location": project.location },
    }));
    assert_eq!(status, 200);
    assert!(serde_json::from_slice::<RpcResponse>(&response).unwrap().error.is_some());
    assert!(tree.worktree_root.join("work/new.txt").is_file());
    assert_eq!(call(json!({"op": "cleanupWorktree", "path": tree.worktree_root})).error, None);
    assert!(!tree.worktree_root.exists());
    assert_eq!(std::fs::read_to_string(&tracked).unwrap(), "staged\nunstaged\n");

    let refresh = json!({"op": "refresh", "diff": true, "patches": []});
    assert_eq!(exchange("invalid-token", refresh.clone()).0, 401);
    let state: Refresh = serde_json::from_value(call(refresh).body.unwrap()).unwrap();
    assert_eq!(state.branches.current.as_deref(), Some("main"));
    assert_eq!(state.branches.changed, 2);
    let diff = state.diff.unwrap().unwrap();
    let file = diff.files.iter().find(|file| !file.untracked).unwrap();
    assert_eq!((file.added, file.removed), (2, 1));
    assert!(file.hunks.iter().flat_map(|hunk| &hunk.lines).any(|line| line.text == "unstaged"));
    let path = &diff.files.iter().find(|file| file.untracked).unwrap().path;
    let patch: UntrackedPatch = serde_json::from_value(call(json!({"op": "patch", "path": path})).body.unwrap()).unwrap();
    assert_eq!(patch.result.unwrap().added, 1);
    assert!(call(json!({"op": "patch", "path": "../outside"})).error.is_some());
    std::fs::write(cwd.join("new.txt"), "edited\nnew\n").unwrap();
    let state: Refresh = serde_json::from_value(call(json!({
        "op": "refresh", "diff": true, "patches": [{"path": path, "open": true, "version": patch.version}],
    })).body.unwrap()).unwrap();
    let mut updates = state.diff.unwrap().unwrap().patches.into_iter();
    let Some(PatchUpdate::Loaded(patch)) = updates.next() else { panic!("open patch not refreshed") };
    assert_eq!(patch.result.unwrap().added, 2);

    assert_eq!(call(json!({"op": "switch", "name": "feature", "create": true})).error, None);
    assert_eq!(git(&["branch", "--show-current"]), "feature");
    assert_eq!(call(json!({"op": "switch", "name": "main", "create": false})).error, None);
    assert_eq!(git(&["branch", "--show-current"]), "main");
    assert_eq!(std::fs::read_to_string(&tracked).unwrap(), "staged\nunstaged\n");
}

#[cfg(unix)]
#[test]
fn linked_project_terminal_streams_pty_and_closes_the_shell() {
    use hisyocode_core::terminal::ShellIo;
    use crate::terminal_tunnel::{RemoteShell, PATH};
    // 実際のシェルを起動して終えるまで待つ。負荷の高い PC では数秒を超えることがある。
    const SHELL_WAIT: Duration = Duration::from_secs(30);

    let _home = crate::backend::IsolatedHome::new();
    let home = hisyocode_core::sys::home_dir();
    // Opening a shell in the isolated home must not launch zsh's first-run menu.
    std::fs::write(home.join(".zshrc"), "").unwrap();
    let cwd = home.join("remote cwd");
    std::fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let (_, token) = hisyocode_core::text::links::issue("terminal test").unwrap();
    let server = Server::bind((Ipv4Addr::LOCALHOST, 0).into(), OsIssuer, MemoryBackend::new(),
        Arc::new(SystemTime::now)).unwrap();
    let addr = server.local_addr();
    expect_reject(dial(addr.port(), PATH, None), 401, r#"{"error":"unauthorized"}"#, None);
    let open = |signed| {
        let tcp = TcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        tcp.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        let project = crate::rpc::agent_rpc::RemoteDirectory { cwd: cwd.clone(), location: Default::default() };
        let (shell, title) = RemoteShell::connect(tcp, &addr.to_string(), &token, &project, signed).unwrap();
        assert!(!title.is_empty());
        crate::port_tunnel::prepare_tcp(shell.stream()).unwrap();
        shell
    };
    let mut shell = open(true);
    shell.resize(101, 37).unwrap();
    // Start the results on a fresh line after any interactive shell controls.
    shell.write(b"printf '\\n'; pwd; stty size; sh -c 'echo shell_pid=$PPID'\r").unwrap();
    let deadline = std::time::Instant::now() + SHELL_WAIT;
    let mut output = Vec::new();
    let pid = loop {
        output.extend(shell.read().unwrap());
        let text = String::from_utf8_lossy(&output);
        let lines = text.split("\r\n");
        if let Some(pid) = lines.clone().find_map(|line| line.strip_prefix("shell_pid="))
            .and_then(|pid| pid.parse::<u32>().ok())
        {
            assert!(lines.clone().any(|line| line == "37 101"), "{text:?}");
            assert!(lines.clone().any(|line| line == cwd.to_string_lossy()), "{text:?}");
            break pid.to_string();
        }
        assert!(std::time::Instant::now() < deadline, "{text:?}");
    };
    shell.close().unwrap();
    let deadline = std::time::Instant::now() + SHELL_WAIT;
    while hisyocode_core::sys::cmd("kill").args(["-0", &pid]).output().unwrap().status.success() {
        assert!(std::time::Instant::now() < deadline, "remote shell still running");
        thread::sleep(Duration::from_millis(15));
    }

    let mut shell = open(false);
    shell.write(b"printf '\\nterminal-finished\\n'; exit\r").unwrap();
    let deadline = std::time::Instant::now() + SHELL_WAIT;
    let mut output = Vec::new();
    loop {
        match shell.read() {
            Ok(bytes) => output.extend(bytes),
            Err(error) => {
                assert_eq!(error, "端末を終了しました");
                let output = String::from_utf8_lossy(&output);
                assert!(output.split("\r\n").any(|line| line == "terminal-finished"), "{output:?}");
                break;
            }
        }
        assert!(std::time::Instant::now() < deadline);
    }

    let mut shell = open(true);
    drop(server);
    let deadline = std::time::Instant::now() + SHELL_WAIT;
    loop {
        if let Err(error) = shell.read() {
            assert_eq!(error, "接続が切れました");
            break;
        }
        assert!(std::time::Instant::now() < deadline);
    }
}

#[test]
fn link_hmac_authenticates_rpc_and_websocket_and_rejects_reuse_or_changes() {
    use crate::link_identity::authorization_at;

    let _home = crate::backend::IsolatedHome::new();
    let (link_id, token) = hisyocode_core::text::links::issue("signed link").unwrap();
    let (server, clock) = started();
    let port = server.local_addr().port();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(clock.load(Ordering::SeqCst));
    let rpc = r#"{"id":"1","method":"sessions.list","body":{}}"#;
    let sign = |method, target, body: &str, time| authorization_at(&token, method, target, body.as_bytes(), time).unwrap();
    let call = |authorization: &str, body: &str| http_exchange(port, &format!(
        "POST /rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: {authorization}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ));
    assert_eq!(call(&sign("GET", "/rpc", rpc, now), rpc).0, 401);
    assert_eq!(call(&sign("POST", "/other", rpc, now), rpc).0, 401);
    assert_eq!(call(&sign("POST", "/rpc?mode=other", rpc, now), rpc).0, 401);
    assert_eq!(call(&sign("POST", "/rpc", rpc, now - Duration::from_secs(121)), rpc).0, 401);
    assert_eq!(call(&sign("POST", "/rpc", rpc, now + Duration::from_secs(121)), rpc).0, 401);
    let signed = sign("POST", "/rpc", rpc, now);
    assert_eq!(call(&signed, &rpc.replace("\"1\"", "\"2\"")).0, 401);
    let (status, response) = call(&signed, rpc);
    assert_eq!(status, 200);
    assert_eq!(serde_json::from_slice::<RpcResponse>(&response).unwrap().error, None);
    assert_eq!(call(&signed, rpc).0, 401);

    let signed = sign("GET", "/ws", "", now);
    expect_reject(dial(port, "/other", Some(header_value(&signed))), 401, UNAUTHORIZED, None);
    let mut socket = dial(port, "/ws", Some(header_value(&signed))).unwrap();
    socket.send(Message::text(rpc)).unwrap();
    assert_eq!(read_response(&mut socket).error, None);
    expect_reject(dial(port, "/ws", Some(header_value(&signed))), 401, UNAUTHORIZED, None);
    let signed_port = sign("GET", "/dev-port?thread=demo&port=8100", "", now);
    expect_reject(dial(port, "/dev-port?thread=demo&port=8101", Some(header_value(&signed_port))),
        401, r#"{"error":"unauthorized"}"#, None);
    hisyocode_core::text::links::revoke(&link_id).unwrap();
    socket.send(Message::text(rpc)).unwrap();
    assert_eq!(read_response(&mut socket).error.as_deref(), Some(UNAUTHORIZED));
    assert_eq!(call(&sign("POST", "/rpc", rpc, now), rpc).0, 401);
}

#[test]
fn http_link_token_survives_server_restart_and_revoke_on_rpc() {
    let _home = crate::backend::IsolatedHome::new();
    let supervisor = hisyocode_core::agent::Supervisor::new(vec![Arc::new(hisyocode_core::agent::FakeAdapter::new(hisyocode_core::agent::FakeScript::new("remote-link-test")))]);
    let (server, _) = started_with(MemoryBackend::with_supervisor(supervisor));
    let port = server.local_addr().port();
    let code = server.issue_code(Duration::from_secs(120));
    let raw = format!("GET /pair HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{PAIR_HEADER}: {}\r\n{SCOPE_HEADER}: link\r\n{LINK_NAME_HEADER}: laptop A\r\nConnection: close\r\n\r\n", code_text(&code));
    let (status, body) = http_exchange(port, &raw);
    assert_eq!(status, 200);
    let paired: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(paired["scope"], "link");
    assert!(paired.get("expiresAtMs").is_none());
    let token = paired["ticket"].as_str().unwrap().to_string();
    drop(server);

    let supervisor = hisyocode_core::agent::Supervisor::new(vec![Arc::new(hisyocode_core::agent::FakeAdapter::new(hisyocode_core::agent::FakeScript::new("remote-link-test")))]);
    let (restarted, _) = started_with(MemoryBackend::with_supervisor(supervisor));
    let port = restarted.local_addr().port();
    use crate::link_identity::{Challenge, Proof, PATH};
    let identity = |challenge: &Challenge| {
        let body = serde_json::to_string(challenge).unwrap();
        http_exchange(port, &format!(
            "POST {PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{body}", body.len()
        ))
    };
    let challenge = Challenge::new(&token).unwrap();
    let (status, proof) = identity(&challenge);
    assert_eq!(status, 200);
    let proof: Proof = serde_json::from_slice(&proof).unwrap();
    assert!(challenge.verifies(&token, &proof));
    assert!(!Challenge::new(&token).unwrap().verifies(&token, &proof));
    assert_eq!(identity(&Challenge::new("a different link").unwrap()).0, 404);
    let rpc = r#"{"id":"1","method":"agent.list","body":{}}"#;
    let call = |path| http_exchange(port, &format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{rpc}",
        rpc.len()
    ));
    let (status, listed) = call("/rpc");
    assert_eq!(status, 200);
    let response: RpcResponse = serde_json::from_slice(&listed).unwrap();
    assert_eq!(response.body, Some(serde_json::json!([])));
    let relay_tool = |scope: &str| {
        let body = serde_json::json!({"id":"2","method":"mcp.call","body":{"scope":scope,
            "tool":"thread_launch","arguments":{"folder":hisyocode_core::sys::home_dir(),
            "provider":"fake","prompt":"fake QA action"}}}).to_string();
        let (status, response) = http_exchange(port, &format!(
            "POST /rpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}", body.len()
        ));
        assert_eq!(status, 200);
        serde_json::from_slice::<RpcResponse>(&response).unwrap()
    };
    assert!(relay_tool("read").error.is_some());
    let started = relay_tool("supervised").body.unwrap();
    assert!(started["thread_id"].as_str().unwrap().starts_with("h-"));
    assert_eq!(call("/mcp").0, 401);
    let link = hisyocode_core::text::links::list().unwrap().into_iter().find(|row| row.name == "laptop A").unwrap();
    hisyocode_core::text::links::revoke(&link.id).unwrap();
    assert_eq!(call("/rpc").0, 401);
    assert_eq!(identity(&challenge).0, 404);
}
