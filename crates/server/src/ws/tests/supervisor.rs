use super::*;

pub(super) fn supervisor_http(port: u16, token: &str, call: &hisyocode_core::agent::supervisor_rpc::SupervisorCall) -> (u16, Vec<u8>) {
    let body = frame("supervisor", crate::SUPERVISOR_CALL, serde_json::to_value(call).unwrap());
    let auth = crate::link_identity::authorization(token, "POST", "/rpc", body.as_bytes()).unwrap();
    http_exchange(port, &format!(
        "POST /rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: {auth}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    ))
}

#[test]
fn supervisor_call_requires_the_desktop_link_and_http() {
    use hisyocode_core::agent::supervisor_rpc::SupervisorCall;

    let _home = crate::backend::IsolatedHome::new();
    let (_, ordinary_token) = hisyocode_core::text::links::issue("ordinary link").unwrap();
    let (link, desktop_token) = hisyocode_core::text::links::background_credential().unwrap();
    let addr = (Ipv4Addr::LOCALHOST, 0).into();
    let ordinary = Server::bind(addr, OsIssuer, MemoryBackend::new(), Arc::new(SystemTime::now)).unwrap();
    let desktop = Server::bind_with_links(
        addr, OsIssuer, MemoryBackend::new(), Arc::new(SystemTime::now),
        crate::mcp::mcp_auth::Authorization::memory(), Some(link),
    ).unwrap();
    let (status, body) = supervisor_http(ordinary.local_addr().port(), &ordinary_token, &SupervisorCall::Snapshot { probe_providers: true });
    assert_eq!(status, 200);
    let response: RpcResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(response.error.as_deref(), Some("desktop background only"));
    assert_eq!(
        supervisor_http(desktop.local_addr().port(), &ordinary_token, &SupervisorCall::Snapshot { probe_providers: true }).0,
        401,
    );

    let signed = crate::link_identity::authorization(&desktop_token, "GET", "/ws", b"").unwrap();
    let mut socket = dial(desktop.local_addr().port(), "/ws", Some(header_value(&signed))).unwrap();
    send_text(&mut socket, &frame("probe", crate::SUPERVISOR_CALL, serde_json::json!({"op":"snapshot"})));
    assert_eq!(read_response(&mut socket).error.as_deref(), Some("desktop background HTTP only"));
    assert!(write_method(crate::SUPERVISOR_CALL));
}

#[test]
fn supervisor_call_matches_local_operations_and_replays_disconnected_events() {
    use hisyocode_core::agent::{
        AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest, CodexSpeed,
        EventWindow, FakeAdapter, FakeRule, FakeScript, LimitEvent, ProjectLaunch, PromptPart,
        ProviderId, QueuedTurnAction, QueuedTurnOutcome, RateLimitSnapshot, RunStatus,
        SessionStatus, StartParams, Supervisor, ThreadId, TurnOptions, TurnOutcome,
        supervisor_rpc::{Snapshot, SubscriptionWindow, SupervisorCall as Call},
    };
    use hisyocode_core::session::PermissionMode;

    fn read<T: serde::de::DeserializeOwned>(body: serde_json::Value) -> T {
        serde_json::from_value::<Result<T, AgentError>>(body).unwrap().unwrap()
    }

    let _isolated = crate::backend::IsolatedHome::new();
    let native = "01a22b57-96e4-7993-8b89-43db0a171e9e";
    let script = || {
        let mut script = FakeScript::new(native);
        script.provider_id = Some("codex".into());
        script.capabilities.images = true;
        script.rules.push(FakeRule {
            text: "ask".into(),
            events: vec![
                AgentEvent::TurnStarted { turn_id: "turn".into() },
                AgentEvent::Status { status: RunStatus::WaitingApproval },
                AgentEvent::Approval { request: ApprovalRequest {
                    id: "approval".into(), turn_id: "turn".into(), item_id: None,
                    kind: ApprovalKind::Command { command: "echo fixture".into(), cwd: "/project".into() },
                    detail: None, reason: None, diff: None,
                }},
                AgentEvent::ApprovalResolved {
                    approval_id: "approval".into(), decision: Some(ApprovalDecision::Accept),
                },
                AgentEvent::RateLimits {
                    snapshot: RateLimitSnapshot { windows: Vec::new(), plan: None },
                },
                AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
                AgentEvent::Status { status: RunStatus::Idle },
            ],
        });
        script
    };
    let home = tempfile::tempdir().unwrap();
    let provider = ProviderId("codex".into());
    let params = StartParams {
        project: Some(ProjectLaunch { id: "fixture".into(), coordinator: false, instructions: None }),
        side_session: true,
        account_profile: Some("work".into()),
        cwd: home.path().to_owned(),
        additional_folders: vec!["other".into()],
        model: Some("fixture-model".into()),
        permission_mode: PermissionMode::Supervised,
        initial_prompt: Some("initial".into()),
        resume_native_id: Some("old".into()),
        fork_from_native_id: Some("parent".into()),
        effort: Some("high".into()),
        service_tier: Some(CodexSpeed::Priority),
        location: Default::default(),
    };
    let exercise = |owner: &Supervisor, base: &std::path::Path, call: &dyn Fn(Call) -> serde_json::Value| {
        hisyocode_core::event_replay::persist_supervised(base.to_owned(), owner);
        let first: ThreadId = read(call(Call::Start { provider: provider.clone(), params: params.clone() }));
        assert_eq!(owner.start_meta(&first).unwrap().1, params);
        let reserved: ThreadId = read(call(Call::ReserveThreadId));
        let thread: ThreadId = read(call(Call::StartReserved {
            provider: provider.clone(), params: params.clone(), thread: reserved.clone(),
        }));
        assert_eq!(thread, reserved);
        assert_eq!(owner.start_meta(&thread).unwrap().1, params);
        let initial: SubscriptionWindow = read(call(Call::Events { after: None }));
        let image = home.path().join("画像.png");
        let _: () = read(call(Call::SendPrompt {
            thread: thread.clone(),
            parts: vec![PromptPart::Text("ask".into()), PromptPart::LocalImage { path: image.clone() }],
            options: TurnOptions { send_id: Some("fixture-id".into()), ..TurnOptions::default() },
        }));
        let deadline = Instant::now() + IO_TIMEOUT;
        let pending = loop {
            let snapshot: Snapshot = read(call(Call::Snapshot { probe_providers: true }));
            let record = snapshot.threads.into_iter().find(|record| record.info.thread_id == thread).unwrap();
            if record.info.status == SessionStatus::WaitingApproval && !record.pending_requests.is_empty() {
                break record;
            }
            assert!(Instant::now() < deadline, "waiting for the approval");
            thread::yield_now();
        };
        assert_eq!(pending.pending_requests[0].id, "approval");
        let history: Option<(std::collections::BTreeSet<String>, Option<u64>)> =
            read(call(Call::HistoryState { thread: thread.clone() }));
        assert!(history.unwrap().0.contains("approval"));
        loop {
            let window: SubscriptionWindow = read(call(Call::Events { after: Some(initial.cursor.clone()) }));
            if window.events.iter().any(|record| record.event.thread_id == thread && matches!(record.event.event, AgentEvent::Approval { .. })) {
                break;
            }
            assert!(Instant::now() < deadline, "waiting for the approval event");
            thread::yield_now();
        }
        let replay = hisyocode_core::event_replay::replay_with_supervisor(base, &thread.0, Some(owner)).unwrap();
        assert_eq!(replay.pending_approvals[0].call_id, "approval");
        let binding: Option<(ThreadId, PermissionMode)> =
            read(call(Call::ThreadForMcpCaller { key: pending.mcp_caller }));
        assert_eq!(binding, Some((thread.clone(), PermissionMode::Supervised)));
        let action: QueuedTurnOutcome = read(call(Call::ActOnQueuedTurn {
            thread: thread.clone(), action: QueuedTurnAction::Wait, parts: Vec::new(),
        }));
        assert_eq!(action, QueuedTurnOutcome::Deferred);

        let baseline: SubscriptionWindow = read(call(Call::Events { after: None }));
        assert!(baseline.events.is_empty());
        let _: () = read(call(Call::AnswerInput {
            thread: thread.clone(), approval_id: "approval".into(),
            answers: [("question".into(), vec!["answer".into()])].into_iter().collect(),
        }));
        let _: () = read(call(Call::Approve {
            thread: thread.clone(), approval_id: "approval".into(), decision: ApprovalDecision::Accept,
        }));
        let _: () = read(call(Call::Stop { thread: thread.clone() }));
        let deadline = Instant::now() + IO_TIMEOUT;
        let window = loop {
            let window: SubscriptionWindow = read(call(Call::Events { after: Some(baseline.cursor.clone()) }));
            if window.events.iter().any(|record| record.event.thread_id == thread && matches!(record.event.event, AgentEvent::Exited { .. })) {
                break window;
            }
            assert!(Instant::now() < deadline, "waiting for thread exit");
            thread::yield_now();
        };
        assert!(!window.truncated);
        assert!(!window.restarted);
        let events: Vec<_> = window.events.iter().filter(|record| record.event.thread_id == thread).collect();
        assert!(events.windows(2).all(|pair| pair[0].event.seq < pair[1].event.seq));
        assert!(events.iter().any(|record| matches!(&record.event.event,
            AgentEvent::ApprovalResolved { approval_id, .. } if approval_id == "approval")));
        assert!(events.iter().any(|record| matches!(&record.limit,
            Some(LimitEvent::Observed(limit)) if limit.account.as_deref() == Some("work"))));
        assert!(events.iter().any(|record| matches!(&record.limit, Some(LimitEvent::TurnCompleted { .. }))));
        let next: SubscriptionWindow = read(call(Call::Events { after: Some(window.cursor) }));
        assert!(next.events.is_empty());

        let replay: EventWindow = read(call(Call::EventsForReplay { thread: thread.clone(), seq: u64::MAX }));
        assert!(replay.truncated);
        assert_eq!(replay, owner.events_for_replay(&thread, u64::MAX).unwrap());
        assert!(replay.events.iter().any(|record| matches!(&record.event,
            AgentEvent::Item { item_id, .. } if item_id == "hisyocode-send:fixture-id")));
        assert!(replay.events.iter().any(|record| matches!(&record.event,
            AgentEvent::Attachment { path } if path == &image)));
        let _: () = read(call(Call::SetName { thread: first.clone(), name: "fixture title".into() }));
        let compacted: bool = read(call(Call::CompactAutomatically {
            thread: first.clone(), used_percent: 90.0, threshold_percent: 80,
        }));
        assert!(compacted);
        let _: () = read(call(Call::Revert { thread: first.clone(), before_turn_id: "initial".into() }));
        let operations = owner.events_since(&first, 0).unwrap();
        assert!(operations.events.iter().any(|event| matches!(event.event, AgentEvent::AutoCompactionStarted { .. })));
        assert!(operations.events.iter().any(|event| matches!(&event.event,
            AgentEvent::TurnReverted { before_turn_id, .. } if before_turn_id == "initial")));
        let fork: ThreadId = read(call(Call::ForkOwned {
            base: base.to_owned(), provider: provider.clone(), params: params.clone(), parent: first.clone(),
            title: "fixture fork".into(), native_history: None,
        }));
        assert_eq!(owner.list().into_iter().find(|info| info.thread_id == fork).unwrap().parent, Some(first.clone()));
        let _: () = read(call(Call::Clear { thread: first.clone() }));
        assert_eq!(owner.status(&first), Some(SessionStatus::Idle));
        let profiles = hisyocode_core::providers::account_profiles::AccountHome::for_location(
            &hisyocode_core::sys::home_dir(), &params.location,
        ).unwrap();
        let source = profiles.resolve("codex", "work").unwrap();
        let next = base.file_name().unwrap().to_str().unwrap();
        let target = profiles.create("codex", next).unwrap();
        let rollout = format!("sessions/2026/12/19/rollout-2026-12-19T00-00-00-{native}.jsonl");
        let transcript = source.host.join(&rollout);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "fixture transcript\n").unwrap();
        let undelivered: Option<Vec<hisyocode_core::agent::SentPrompt>> = read(call(Call::SwitchAccount {
            base: base.to_owned(), thread: fork.clone(), provider: provider.0.clone(), location: params.location.clone(),
            cwd: params.cwd.clone(), native_id: native.into(),
            current: Some("work".into()), profile: Some(next.into()), resend: true,
        }));
        assert_eq!(undelivered, None);
        assert_eq!(owner.start_meta(&fork).unwrap().1.account_profile.as_deref(), Some(next));
        assert_eq!(std::fs::read_to_string(target.host.join(rollout)).unwrap(), "fixture transcript\n");
        let hibernated: Vec<ThreadId> = read(call(Call::HibernateIdle {
            now_ms: u64::MAX, idle_ms: 0, keep: Vec::new(),
        }));
        assert_eq!(hibernated, vec![first]);

        let source = base.join("terminal-2025-01-02.jsonl");
        std::fs::write(&source, concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"terminal-id\",\"cwd\":\"/project\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"Review billing\"}}\n",
        )).unwrap();
        let imported: String = read(call(Call::ImportTerminalHistory {
            base: base.to_owned(),
            item: hisyocode_core::terminal_history::TerminalConversation {
                id: "codex/terminal-id".into(), native_session_id: "terminal-id".into(),
                provider: ProviderId("codex".into()), title: "Review billing".into(),
                cwd: params.cwd.clone(), location: params.location.clone(), branch: None, model: None,
                updated_at: 0, source_path: source, search_haystack: String::new(), imported_thread_id: None,
            },
        }));
        assert_eq!(hisyocode_core::event_replay::native_session_id(base, &imported).as_deref(), Some("terminal-id"));
        let after_exit: SubscriptionWindow = read(call(Call::Events { after: None }));
        assert!(after_exit.events.is_empty());
        (after_exit.cursor, thread)
    };

    hisyocode_core::providers::account_profiles::AccountHome::for_location(
        &hisyocode_core::sys::home_dir(), &params.location,
    ).unwrap().create("codex", "work").unwrap();

    let local = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
    exercise(&local, &home.path().join("local"), &|call| call.apply(&local).unwrap());
    let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
    let bind = |owner: &Supervisor| {
        let (link, token) = hisyocode_core::text::links::background_credential().unwrap();
        let server = Server::bind_with_links(
            (Ipv4Addr::LOCALHOST, 0).into(), OsIssuer, MemoryBackend::with_supervisor(owner.handle()),
            Arc::new(SystemTime::now), crate::mcp::mcp_auth::Authorization::memory(), Some(link),
        ).unwrap();
        (server, token)
    };
    let socket_call = |port, token: &str, call: Call| {
        let (status, response) = supervisor_http(port, token, &call);
        assert_eq!(status, 200);
        let response: RpcResponse = serde_json::from_slice(&response).unwrap();
        assert_eq!(response.error, None, "{response:?}");
        response.body.unwrap()
    };
    let base = home.path().join("desktop");
    let (server, token) = bind(&owner);
    let (cursor, thread) = exercise(&owner, &base, &|call| socket_call(server.local_addr().port(), &token, call));
    drop(server);
    drop(owner);

    let restarted = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
    let (server, token) = bind(&restarted);
    let call = |request| socket_call(server.local_addr().port(), &token, request);
    let window: SubscriptionWindow = read(call(Call::Events { after: Some(cursor.clone()) }));
    assert!(window.restarted);
    assert!(!window.truncated);
    assert_ne!(window.cursor.generation, cursor.generation);
    let mut session = hisyocode_core::event_replay::replay(&base, &thread.0).unwrap();
    session.turns.clear();
    let resumed: ThreadId = read(call(Call::ResumeSaved {
        base, thread: thread.clone(), session, permission: PermissionMode::Supervised,
        options: TurnOptions::default(),
    }));
    assert_eq!(resumed, thread);
    assert_eq!(restarted.start_meta(&resumed).unwrap().1.account_profile.as_deref(), Some("work"));
}

fn bind_supervisor(owner: &hisyocode_core::agent::Supervisor) -> (Server<OsIssuer, MemoryBackend>, String) {
    let (link, token) = hisyocode_core::text::links::background_credential().unwrap();
    let server = Server::bind_with_links(
        (Ipv4Addr::LOCALHOST, 0).into(), OsIssuer, MemoryBackend::with_supervisor(owner.handle()),
        Arc::new(SystemTime::now), crate::mcp::mcp_auth::Authorization::memory(), Some(link),
    ).unwrap();
    (server, token)
}

fn resident_http(
    addr: SocketAddr, token: &str, call: &hisyocode_core::agent::supervisor_rpc::SupervisorCall,
    timeout: Duration, discard_response: bool,
) -> Result<serde_json::Value, hisyocode_core::agent::AgentError> {
    use hisyocode_core::agent::AgentError;
    let unavailable = |message| AgentError::SupervisorUnavailable { message };
    let lost = |message| AgentError::SupervisorOutcomeUnknown { message };
    let body = frame("supervisor", crate::SUPERVISOR_CALL, serde_json::to_value(call).unwrap());
    let auth = crate::link_identity::authorization(token, "POST", "/rpc", body.as_bytes()).unwrap();
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|error| unavailable(error.to_string()))?;
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream.set_write_timeout(Some(timeout)).unwrap();
    let request = format!(
        "POST /rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: {auth}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    stream.write_all(request.as_bytes()).map_err(|error| lost(error.to_string()))?;
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).map_err(|error| lost(error.to_string()))?;
    let split = bytes.windows(4).position(|part| part == b"\r\n\r\n")
        .ok_or_else(|| lost("response missing".into()))?;
    let response: RpcResponse = serde_json::from_slice(&bytes[split + 4..])
        .map_err(|error| lost(error.to_string()))?;
    assert_eq!(response.id, "supervisor");
    if let Some(error) = response.error {
        return Err(AgentError::Rejected { message: error });
    }
    if discard_response {
        return Err(lost("fixture dropped the successful response".into()));
    }
    response.body.ok_or_else(|| lost("response body missing".into()))
}

fn wait_for_supervisor(mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < end, "supervisor condition timed out");
        thread::sleep(Duration::from_millis(10));
    }
}

fn supervisor_params(cwd: &Path) -> hisyocode_core::agent::StartParams {
    use hisyocode_core::agent::StartParams;
    use hisyocode_core::session::PermissionMode;
    StartParams {
        project: None, side_session: false, account_profile: None,
        cwd: cwd.into(), additional_folders: Vec::new(), model: None,
        permission_mode: PermissionMode::Supervised, initial_prompt: None,
        resume_native_id: None, fork_from_native_id: None, effort: None,
        service_tier: None, location: Default::default(),
    }
}

#[test]
fn resident_supervisor_tracks_snapshot_subscriptions_and_owner_lifetime() {
    use hisyocode_core::agent::{
        AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest, FakeAdapter,
        FakeRule, FakeScript, ProviderId, RateLimitSnapshot, SessionStatus, SubscriptionGap, Supervisor,
        supervisor_rpc::SupervisorCall as Call,
    };
    let home = tempfile::tempdir().unwrap();
    let provider = ProviderId("fake".into());
    let mut script = FakeScript::new("fixture");
    script.rules.push(FakeRule {
        text: "approval".into(),
        events: vec![
            AgentEvent::Approval { request: ApprovalRequest {
                id: "approve".into(), turn_id: "turn".into(), item_id: None,
                kind: ApprovalKind::Command { command: "echo fixture".into(), cwd: "/tmp".into() },
                detail: None, reason: None, diff: None,
            }},
            AgentEvent::ApprovalResolved { approval_id: "approve".into(), decision: Some(ApprovalDecision::Accept) },
            AgentEvent::RateLimits { snapshot: RateLimitSnapshot { windows: Vec::new(), plan: None } },
            AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: hisyocode_core::agent::TurnOutcome::Completed },
        ],
    });
    script.rules.push(FakeRule {
        text: "overflow".into(),
        events: (0..hisyocode_core::agent::EVENT_RING + 4).map(|_| {
            AgentEvent::Status { status: hisyocode_core::agent::RunStatus::Idle }
        }).collect(),
    });
    let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(script.clone()))]);
    let (server, token) = bind_supervisor(&owner);
    let prior = owner.start(&provider, supervisor_params(home.path())).unwrap();
    owner.send(&prior, "approval").unwrap();
    wait_for_supervisor(|| owner.pending_ids(&prior).unwrap().is_some_and(|ids| !ids.is_empty()));
    owner.approve(&prior, "approve", ApprovalDecision::Accept).unwrap();
    wait_for_supervisor(|| owner.events_since(&prior, 0).unwrap().events.iter()
        .any(|event| matches!(event.event, AgentEvent::ApprovalResolved { .. })));

    let endpoint = Arc::new(Mutex::new((server.local_addr(), token)));
    let offline = Arc::new(AtomicBool::new(false));
    let block_snapshot = Arc::new(AtomicBool::new(false));
    let resident = Supervisor::resident({
        let (endpoint, offline, block_snapshot) = (endpoint.clone(), offline.clone(), block_snapshot.clone());
        move |call, timeout| {
            if offline.load(Ordering::Acquire)
                || (matches!(call, Call::Snapshot { .. }) && block_snapshot.load(Ordering::Acquire))
            {
                return Err(AgentError::SupervisorUnavailable { message: "fixture disconnected".into() });
            }
            let (addr, token) = endpoint.lock().unwrap().clone();
            resident_http(addr, &token, &call, timeout, false)
        }
    }).unwrap();
    let handle = resident.handle();
    let (events, received) = mpsc::channel();
    let (gaps, received_gaps) = mpsc::channel();
    let subscription = handle.subscribe_with_gap(
        Arc::new(move |event| { let _ = events.send(event.clone()); }),
        Arc::new(move |gap| { let _ = gaps.send(gap); }),
    );
    let (changes, received_changes) = mpsc::channel();
    let history = handle.subscribe_history_changes(move |update| { let _ = changes.send(update); }).unwrap();
    let limits = handle.limit_events();
    wait_for_supervisor(|| handle.status(&prior) == Some(SessionStatus::Idle));
    assert!(received.try_recv().is_err());

    block_snapshot.store(true, Ordering::Release);
    let id = handle.start(&provider, supervisor_params(home.path())).unwrap();
    assert_eq!(handle.status(&id), None);
    assert_eq!(handle.status_current(&id).unwrap(), Some(SessionStatus::Idle));
    block_snapshot.store(false, Ordering::Release);
    wait_for_supervisor(|| handle.status(&id) == Some(SessionStatus::Idle));

    let immediate = handle.start(&provider, supervisor_params(home.path())).unwrap();
    assert_eq!(handle.status(&immediate), Some(SessionStatus::Idle));
    handle.send(&id, "approval").unwrap();
    wait_for_supervisor(|| handle.pending_ids_current(&id).unwrap().is_some_and(|ids| ids.contains("approve")));
    wait_for_supervisor(|| handle.pending_ids(&id).unwrap().is_some_and(|ids| ids.contains("approve")));
    offline.store(true, Ordering::Release);
    owner.approve(&id, "approve", ApprovalDecision::Accept).unwrap();
    owner.stop(&id).unwrap();
    wait_for_supervisor(|| owner.status(&id).is_some_and(|status| status.is_exited()));
    offline.store(false, Ordering::Release);
    let mut tail = Vec::new();
    loop {
        let event = received.recv_timeout(Duration::from_secs(3)).unwrap();
        if event.thread_id == id {
            let ended = matches!(event.event, AgentEvent::Exited { .. });
            tail.push(event);
            if ended { break; }
        }
    }
    assert!(tail.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    assert_eq!(tail.iter().filter(|event| matches!(event.event, AgentEvent::ApprovalResolved { .. })).count(), 1);
    use hisyocode_core::agent::LimitEvent;
    assert!(matches!(limits.recv_timeout(Duration::from_secs(3)).unwrap(), LimitEvent::Observed(_)));
    assert!(matches!(limits.recv_timeout(Duration::from_secs(3)).unwrap(), LimitEvent::TurnCompleted { .. }));
    wait_for_supervisor(|| received_changes.try_iter().any(|changes| changes.ids.contains(id.as_str())));
    wait_for_supervisor(|| handle.status(&id).is_some_and(|status| status.is_exited()));

    offline.store(true, Ordering::Release);
    let before = owner.events_since(&immediate, 0).unwrap().events.last().unwrap().seq;
    owner.send(&immediate, "overflow").unwrap();
    wait_for_supervisor(|| owner.events_since(&immediate, before).unwrap().truncated);
    offline.store(false, Ordering::Release);
    assert_eq!(received_gaps.recv_timeout(Duration::from_secs(3)).unwrap(), SubscriptionGap::Truncated);

    let replacement = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    let (next, token) = bind_supervisor(&replacement);
    *endpoint.lock().unwrap() = (next.local_addr(), token);
    assert_eq!(received_gaps.recv_timeout(Duration::from_secs(3)).unwrap(), SubscriptionGap::Restarted);
    let surviving = handle.start(&provider, supervisor_params(home.path())).unwrap();
    handle.unsubscribe(subscription);
    handle.unsubscribe(history);
    resident.shutdown();
    assert!(matches!(handle.stop(&surviving), Err(AgentError::SupervisorUnavailable { .. })));
    drop(resident);
    drop(handle);
    assert_eq!(replacement.status(&surviving), Some(SessionStatus::Idle));

    let last = Supervisor::resident(move |call, timeout| {
        let (addr, token) = endpoint.lock().unwrap().clone();
        resident_http(addr, &token, &call, timeout, false)
    }).unwrap();
    let running = last.start(&provider, supervisor_params(home.path())).unwrap();
    drop(last);
    assert_eq!(replacement.status(&running), Some(SessionStatus::Idle));
    drop(server);
}

#[test]
fn resident_supervisor_reconciles_lost_delegate_task_and_report_responses() {
    use hisyocode_core::agent::{
        AgentError, AgentEvent, FakeAdapter, FakeScript, ItemKind, ProviderId, Supervisor,
        delegate::{self, DelegateRequest, WorktreeChoice},
        supervisor_rpc::SupervisorCall as Call,
    };
    use hisyocode_core::agent_projects::{self, runner::Runner, tasks};
    use hisyocode_core::session::PermissionMode;
    use hisyocode_core::threads::ThreadKey;

    let _isolated = crate::backend::IsolatedHome::new();
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("source");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").current_dir(&repo).args(args).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    git(&["init", "-q"]);
    git(&["-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-qm", "initial"]);
    let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("native")))] );
    hisyocode_core::event_replay::persist_supervised(home.path().into(), &owner);
    let (server, token) = bind_supervisor(&owner);
    let port = server.local_addr();
    let drop_reports = Arc::new(AtomicBool::new(true));
    let (report_sent, report_seen) = mpsc::channel();
    let hold_lookup = Arc::new(AtomicBool::new(true));
    let hold_task_lookup = Arc::new(AtomicBool::new(true));
    let resident = Supervisor::resident({
        let drop_reports = drop_reports.clone();
        let hold_lookup = hold_lookup.clone();
        let hold_task_lookup = hold_task_lookup.clone();
        let observer = owner.handle();
        move |call, timeout| {
            if let Call::EventsSince { thread, .. } = &call {
                if hold_task_lookup.load(Ordering::Acquire) && observer.start_meta(thread)
                    .is_some_and(|(_, params, _)| params.project.is_some())
                {
                    return Err(AgentError::SupervisorUnavailable { message: "fixture holds task lookup".into() });
                }
            }
            if matches!(call, Call::EventsSince { .. }) && hold_lookup.load(Ordering::Acquire)
                && !drop_reports.load(Ordering::Acquire)
            {
                return Err(AgentError::SupervisorUnavailable { message: "fixture holds report lookup".into() });
            }
            let report = matches!(&call, Call::SendPrompt { parts, .. }
                if parts.iter().any(|part| matches!(part, hisyocode_core::agent::PromptPart::Text(text)
                    if text.starts_with("仕事の報告が届きました。"))));
            let drop_report = report && drop_reports.swap(false, Ordering::AcqRel);
            let lose_first_prompt = matches!(&call, Call::SendPrompt { parts, .. }
                if parts.iter().any(|part| matches!(part, hisyocode_core::agent::PromptPart::Text(text)
                    if text == "do task")));
            let lose = drop_report || lose_first_prompt || matches!(call, Call::StartDelegated { .. });
            let result = resident_http(port, &token, &call, timeout, lose);
            if let Call::SendPrompt { thread, options, .. } = &call {
                if lose {
                    assert_eq!(timeout, Duration::from_secs(60));
                    let item = format!("hisyocode-send:{}", options.send_id.as_deref().unwrap());
                    wait_for_supervisor(|| observer.events_since(thread, 0).unwrap().events.iter().any(|event| {
                        matches!(&event.event, AgentEvent::Item { item_id, .. } if item_id == &item)
                    }));
                }
            }
            if drop_report { report_sent.send(()).unwrap(); }
            result
        }
    }).unwrap();

    let provider = ProviderId("fake".into());
    let parent = resident.start(&provider, supervisor_params(&repo)).unwrap();
    let delegated = delegate::delegate_detailed_in(home.path(), &resident, DelegateRequest {
        parent: parent.clone(), provider: provider.clone(), task: "delegate this".into(),
        model: None, location: Default::default(), cwd: repo.clone(),
        worktree: Some(WorktreeChoice { branch: Some("delegated-fixture".into()) }),
    }).unwrap();
    assert_ne!(delegated.cwd, repo);
    assert!(delegated.cwd.is_dir());
    assert_eq!(owner.list().iter().find(|info| info.thread_id == delegated.child).unwrap().parent, Some(parent.clone()));
    wait_for_supervisor(|| owner.events_since(&delegated.child, 0).unwrap().events.iter().any(|event| {
        matches!(&event.event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "delegate this")
    }));

    let project = agent_projects::create(home.path(), "Fixture".into(), String::new(), String::new(), Vec::new()).unwrap();
    tasks::set_coordinator(home.path(), &project.id, ThreadKey::for_runtime(provider.as_str(), parent.as_str())).unwrap();
    let error = tasks::start(&resident, home.path(), &project.id, tasks::StartTask::New(tasks::TaskRequest {
        title: "Fixture task".into(), prompt: "do task".into(),
        launch: tasks::TaskLaunch {
            provider, account: None, auto_account: false, model: None, effort: None,
            permission: PermissionMode::Supervised, location: Default::default(),
            folder: repo.clone(), additional_folders: Vec::new(), worktree: true,
        },
    })).unwrap_err();
    assert!(matches!(error, AgentError::SupervisorOutcomeUnknown { .. }));
    let board = tasks::load(home.path(), &project.id).unwrap();
    let task_id = board.tasks[0].thread.as_ref().unwrap();
    let task_path = owner.start_meta(task_id).unwrap().1.cwd;
    assert_ne!(task_path, repo);
    assert!(task_path.is_dir());
    assert!(!owner.status(task_id).unwrap().is_exited());
    hold_task_lookup.store(false, Ordering::Release);
    assert!(resident.events_since(task_id, 0).unwrap().events.iter().any(|event| {
        matches!(&event.event, AgentEvent::Item { item_id, kind: ItemKind::UserMessage, .. }
            if item_id.starts_with("hisyocode-send:"))
    }));

    let runner = Runner::start(home.path().into(), &resident, Default::default()).unwrap();
    report_seen.recv_timeout(Duration::from_secs(8)).unwrap();
    let load = || tasks::load(home.path(), &project.id).unwrap();
    let pending = load();
    assert_eq!(pending.tasks[0].thread.as_ref(), Some(task_id));
    assert!(!pending.tasks[0].reports.is_empty());
    let sending = pending.sending.unwrap();
    assert!(task_path.is_dir());
    assert!(delegated.cwd.is_dir());
    hold_lookup.store(false, Ordering::Release);
    runner.wake();
    wait_for_supervisor(|| { let board = load(); board.sending.is_none() && board.tasks[0].reports.is_empty() });
    runner.wake();
    drop(runner);
    let user_messages = |thread| owner.events_since(thread, 0).unwrap().events.into_iter()
        .filter(|event| matches!(event.event, AgentEvent::Item { kind: ItemKind::UserMessage, .. }))
        .collect::<Vec<_>>();
    assert_eq!(user_messages(task_id).len(), 1);
    assert_eq!(user_messages(&delegated.child).len(), 1);
    let marker = format!("hisyocode-send:{}", sending.send_id.unwrap());
    assert_eq!(user_messages(&parent).iter().filter(|event| {
        matches!(&event.event, AgentEvent::Item { item_id, .. } if item_id == &marker)
    }).count(), 1);
}

#[test]
fn resident_supervisor_reads_and_shuts_down_while_rpc_is_waiting() {
    use hisyocode_core::agent::{
        AgentError, FakeAdapter, FakeScript, ProviderId, Supervisor, supervisor_rpc::SupervisorCall as Call,
    };
    let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("slow")))] );
    let (server, token) = bind_supervisor(&owner);
    let server_addr = server.local_addr();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let silent_addr = listener.local_addr().unwrap();
    let (accepted, entered) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let fixture = thread::spawn(move || {
        let (_socket, _) = listener.accept().unwrap();
        accepted.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(3)).unwrap();
    });
    let resident = Supervisor::resident(move |call, timeout| {
        let (addr, timeout) = if matches!(call, Call::Send { .. }) {
            (silent_addr, timeout.min(Duration::from_millis(400)))
        } else {
            (server_addr, timeout)
        };
        resident_http(addr, &token, &call, timeout, false)
    }).unwrap();
    let home = tempfile::tempdir().unwrap();
    let id = resident.start(&ProviderId("fake".into()), supervisor_params(home.path())).unwrap();
    let handle = resident.handle();
    let sending = thread::spawn(move || handle.send(&id, "no response"));
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    let start = Instant::now();
    assert_eq!(resident.list().len(), 1);
    resident.shutdown();
    assert!(start.elapsed() < Duration::from_millis(200));
    assert!(matches!(sending.join().unwrap(), Err(AgentError::SupervisorOutcomeUnknown { .. })));
    assert!(matches!(resident.reserve_thread_id(), Err(AgentError::SupervisorUnavailable { .. })));
    release.send(()).unwrap();
    fixture.join().unwrap();
    let (_link, token) = hisyocode_core::text::links::background_credential().unwrap();
    // Another test can take over a port that was just closed. Nothing can listen on port 0.
    let nowhere = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    assert!(matches!(resident_http(nowhere, &token, &Call::ReserveThreadId, Duration::from_secs(2), false),
        Err(AgentError::SupervisorUnavailable { .. })));
}
