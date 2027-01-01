use super::*;
use hisyocode_core::agent::{FakeAdapter, FakeRule, FakeScript, ItemKind, ItemPhase, ProjectLaunch};

fn item(turn: &str, id: &str, kind: ItemKind, text: String) -> AgentEvent {
    AgentEvent::Item {
        turn_id: turn.into(), item_id: id.into(), kind, phase: ItemPhase::Completed, text,
        exit_code: None, outcome: None,
    }
}

fn turn(prompt: &str, items: Vec<AgentEvent>, outcome: TurnOutcome) -> FakeRule {
    let mut events = vec![
        AgentEvent::TurnStarted { turn_id: prompt.into() },
        item(prompt, &format!("{prompt}-request"), ItemKind::UserMessage, prompt.into()),
    ];
    events.extend(items);
    events.push(AgentEvent::TurnCompleted { turn_id: prompt.into(), outcome });
    events.push(AgentEvent::Status { status: hisyocode_core::agent::RunStatus::Idle });
    FakeRule { text: prompt.into(), events }
}

fn fixture(provider: &str, rules: Vec<FakeRule>) -> (tempfile::TempDir, Supervisor) {
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native");
    script.provider_id = Some(provider.into());
    script.rules = rules;
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    (home, supervisor)
}

fn start(supervisor: &Supervisor, home: &Path, provider: &str, mode: &str, prompt: &str) -> String {
    call(supervisor, home, Scope::Full, "thread_launch", json!({
        "folder":home, "provider":provider, "permission_mode":mode, "prompt":prompt
    }), || true, None).unwrap()["thread_id"].as_str().unwrap().to_owned()
}

fn settled(home: &Path, id: &str, turns: usize) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !event_replay::replay(home, id).is_ok_and(|session| {
        session.turns.iter().filter(|turn| turn.completed_at.is_some()).count() == turns
    }) {
        assert!(Instant::now() < deadline, "turn {turns} was not persisted");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn observer_read_send_waits_for_owner_then_resumes_same_thread_at_next_sequence() {
    use hisyocode_core::agent::{ApprovalRequest, FakeAdapter, FakeRule, FakeScript};
    let home = tempfile::tempdir().unwrap();
    let mut owner_script = FakeScript::new("native-owner");
    owner_script.provider_id = Some("codex".into());
    owner_script.rules.push(FakeRule {
        text: "hold".into(),
        events: vec![
            AgentEvent::TurnStarted { turn_id: "owner-turn".into() },
            item("owner-turn", "before-approval", ItemKind::AgentMessage, "owner started".into()),
            AgentEvent::Approval { request: ApprovalRequest {
                id: "owner-gate".into(), turn_id: "owner-turn".into(), item_id: None,
                kind: hisyocode_core::agent::ApprovalKind::Other { summary: "continue".into() },
                detail: None, reason: None, diff: None,
            } },
            item("owner-turn", "after-approval", ItemKind::AgentMessage, "owner finished".into()),
            AgentEvent::TurnCompleted { turn_id: "owner-turn".into(), outcome: TurnOutcome::Completed },
            AgentEvent::Status { status: hisyocode_core::agent::RunStatus::Idle },
        ],
    });
    let mut observer_script = FakeScript::new("native-observer");
    observer_script.provider_id = Some("codex".into());
    observer_script.rules.push(FakeRule {
        text: "continue".into(),
        events: vec![
            AgentEvent::TurnStarted { turn_id: "observer-turn".into() },
            item("observer-turn", "observer-reply", ItemKind::AgentMessage, "resumed".into()),
            AgentEvent::TurnCompleted { turn_id: "observer-turn".into(), outcome: TurnOutcome::Completed },
            AgentEvent::Status { status: hisyocode_core::agent::RunStatus::Idle },
        ],
    });
    let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(owner_script))]);
    let observer = Supervisor::new(vec![Arc::new(FakeAdapter::new(observer_script))]);
    event_replay::persist_supervised(home.path().to_owned(), &owner);
    event_replay::persist_supervised(home.path().to_owned(), &observer);
    let launched = call(&owner, home.path(), Scope::Full, "thread_launch", json!({
        "folder":home.path(), "provider":"codex", "permission_mode":"supervised", "prompt":"initial"
    }), || true, None).unwrap();
    let id = ThreadId(launched["thread_id"].as_str().unwrap().into());
    call(&owner, home.path(), Scope::Full, "thread_send", json!({"thread_id":id,"prompt":"hold"}), || true, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !hisyocode_core::events::load(home.path(), &id.0).unwrap().iter().any(|event|
        matches!(event.event, AgentEvent::Approval { .. }))
    {
        assert!(Instant::now() < deadline, "owner approval was not persisted");
        std::thread::sleep(Duration::from_millis(10));
    }
    let read = call(&observer, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
    assert_eq!(read["status"]["type"], "waiting_approval");
    assert_eq!(read["pending_approvals"].as_array().unwrap().len(), 1);
    let duplicate = call(&observer, home.path(), Scope::Full, "thread_send", json!({"thread_id":id,"prompt":"continue"}), || true, None).unwrap_err();
    assert!(duplicate.contains(hisyocode_core::agent::HISTORY_IN_USE), "{duplicate}");
    assert!(observer.list().is_empty(), "observer must not start a duplicate owner");

    owner.approve(&id, "owner-gate", hisyocode_core::agent::ApprovalDecision::Accept).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !hisyocode_core::events::load(home.path(), &id.0).unwrap().iter().any(|event|
        matches!(&event.event, AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "owner-turn"))
    {
        assert!(Instant::now() < deadline, "owner turn did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
    owner.stop(&id).unwrap();
    owner.shutdown();
    let before = hisyocode_core::events::load(home.path(), &id.0).unwrap();
    assert!(matches!(before.last().map(|event| &event.event), Some(AgentEvent::Exited { .. })));
    let next_seq = before.last().unwrap().seq + 1;
    call(&observer, home.path(), Scope::Full, "thread_send", json!({"thread_id":id,"prompt":"continue"}), || true, None).unwrap();
    assert_eq!(observer.list().len(), 1);
    assert_eq!(observer.list()[0].thread_id, id);
    let deadline = Instant::now() + Duration::from_secs(10);
    let after = loop {
        let events = hisyocode_core::events::load(home.path(), &id.0).unwrap();
        if events.iter().any(|event| matches!(&event.event,
            AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "observer-turn")) { break events; }
        assert!(Instant::now() < deadline, "resumed observer turn did not finish");
        std::thread::sleep(Duration::from_millis(10));
    };
    let appended: Vec<_> = after.iter().filter(|event| event.seq >= next_seq).map(|event| event.seq).collect();
    assert_eq!(appended, (next_seq..=after.last().unwrap().seq).collect::<Vec<_>>());
    assert_eq!(after.iter().filter(|event| matches!(event.event, AgentEvent::Started { .. })).count(), 2);
    observer.shutdown();
}

#[test]
fn independent_observer_reports_the_history_writer_until_its_lease_is_released() {
    use hisyocode_core::agent::ThreadEvent;
    use hisyocode_core::agent::location::Location;
    let home = tempfile::tempdir().unwrap();
    let id = "h-external-owner";
    let place = Location::Native;
    let hint = event_replay::MetaHint {
        side_session: false,
        account_profile: None,
        agent: "codex".into(),
        cwd: Some(home.path().to_string_lossy().into_owned()),
        model: Some("model".into()),
        native_session_id: Some("native-session".into()),
        location: Some(place),
        parent: None,
        title: Some("External".into()),
    };
    for (seq, event) in [
        AgentEvent::Started { native_session_id: "native-session".into(), model: "model".into() },
        AgentEvent::TurnStarted { turn_id: "turn-old".into() },
        AgentEvent::TurnCompleted { turn_id: "turn-old".into(), outcome: TurnOutcome::Failed { message: "old failure".into() } },
        AgentEvent::TurnStarted { turn_id: "turn-1".into() },
    ].into_iter().enumerate() {
        event_replay::persist(home.path(), &ThreadEvent {
            thread_id: hisyocode_core::agent::ThreadId(id.into()),
            seq: seq as u64 + 1,
            at_ms: seq as u64 + 1,
            event,
        }, Some(&hint)).unwrap();
    }
    let lease_path = hisyocode_core::events::log_path(home.path(), id).unwrap().with_extension("lease");
    std::fs::create_dir_all(lease_path.parent().unwrap()).unwrap();
    let lease = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lease_path).unwrap();
    lease.try_lock().unwrap();
    let observer = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("observer")))]);
    let listed = call(&observer, home.path(), Scope::Read, "thread_list", json!({}), || true, None).unwrap();
    assert_eq!(listed["threads"].as_array().unwrap().iter().find(|row| row["thread_id"] == id).unwrap()["status"]["type"], "running");
    let read = call(&observer, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
    assert_eq!(read["status"]["type"], "running");
    assert_eq!(read["turns"][1]["status"], "Running");
    assert!(read["pending_approvals"].as_array().unwrap().is_empty());
    let waited = call(&observer, home.path(), Scope::Read, "thread_wait", json!({"thread_id":id,"timeout_ms":0}), || true, None).unwrap();
    assert_eq!(waited["reason"], "timeout");
    event_replay::persist(home.path(), &ThreadEvent {
        thread_id: hisyocode_core::agent::ThreadId(id.into()), seq: 5, at_ms: 5,
        event: AgentEvent::Approval { request: hisyocode_core::agent::ApprovalRequest {
            id: "ask".into(), turn_id: "turn-1".into(), item_id: None,
            kind: hisyocode_core::agent::ApprovalKind::UserInput { prompt: "answer?".into(), questions: Vec::new() },
            detail: None, reason: None, diff: None,
        } },
    }, None).unwrap();
    let question = call(&observer, home.path(), Scope::Read, "thread_wait", json!({"thread_id":id,"after_seq":4,"timeout_ms":0}), || true, None).unwrap();
    assert_eq!(question["reason"], "question");
    assert_eq!(question["events"][0]["seq"], 5);
    event_replay::persist(home.path(), &ThreadEvent {
        thread_id: hisyocode_core::agent::ThreadId(id.into()), seq: 6, at_ms: 6,
        event: AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome: TurnOutcome::Completed },
    }, None).unwrap();
    let read = call(&observer, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
    assert_eq!(read["status"]["type"], "idle");
    assert_eq!(read["turns"][1]["status"], "Completed");
    assert!(read["pending_approvals"].as_array().unwrap().is_empty());
    assert!(read["last_error"].is_null());
    let completed = call(&observer, home.path(), Scope::Read, "thread_wait", json!({"thread_id":id,"after_seq":5,"timeout_ms":0}), || true, None).unwrap();
    assert_eq!(completed["reason"], "turn_end");
    assert!(completed["events"].as_array().unwrap().iter().any(|event| event["seq"] == 6));
    event_replay::persist(home.path(), &ThreadEvent {
        thread_id: hisyocode_core::agent::ThreadId(id.into()), seq: 7, at_ms: 7,
        event: AgentEvent::Approval { request: hisyocode_core::agent::ApprovalRequest {
            id: "ask-b".into(), turn_id: "turn-1".into(), item_id: None,
            kind: hisyocode_core::agent::ApprovalKind::UserInput { prompt: "second question?".into(), questions: Vec::new() },
            detail: None, reason: None, diff: None,
        } },
    }, None).unwrap();
    let question_after_completion = call(&observer, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
    assert_eq!(question_after_completion["status"]["type"], "waiting_approval");
    assert_eq!(question_after_completion["pending_approvals"].as_array().unwrap().len(), 1);
    assert_eq!(question_after_completion["pending_approvals"][0]["id"], "ask-b");
    event_replay::persist(home.path(), &ThreadEvent {
        thread_id: hisyocode_core::agent::ThreadId(id.into()), seq: 8, at_ms: 8,
        event: AgentEvent::ApprovalResolved { approval_id: "ask-b".into(), decision: None },
    }, None).unwrap();
    let resolved_question = call(&observer, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
    assert_eq!(resolved_question["status"]["type"], "idle");
    assert!(resolved_question["pending_approvals"].as_array().unwrap().is_empty());
    for (seq, event) in [
        (5018, AgentEvent::Exited { code: Some(0) }),
        (5013, AgentEvent::Started { native_session_id: "native-session-2".into(), model: "model".into() }),
        (5018, AgentEvent::TurnStarted { turn_id: "turn-reset".into() }),
        (5019, AgentEvent::TurnCompleted { turn_id: "turn-reset".into(), outcome: TurnOutcome::Completed }),
    ] {
        event_replay::persist(home.path(), &ThreadEvent {
            thread_id: hisyocode_core::agent::ThreadId(id.into()), seq, at_ms: seq,
            event,
        }, None).unwrap();
    }
    let before_boundary = call(&observer, home.path(), Scope::Read, "thread_wait", json!({"thread_id":id,"after_seq":5009,"timeout_ms":0}), || true, None).unwrap();
    assert_eq!(before_boundary["reason"], "turn_end");
    assert!(before_boundary["truncated"].as_bool().unwrap());
    assert!(before_boundary["events"].as_array().unwrap().iter().all(|event| event["seq"].as_u64().unwrap() > 5009));
    assert!(before_boundary["events"].as_array().unwrap().iter().all(|event| event["event"]["type"] != "exited"));
    let reset = call(&observer, home.path(), Scope::Read, "thread_wait", json!({"thread_id":id,"after_seq":5018,"timeout_ms":0}), || true, None).unwrap();
    assert_eq!(reset["reason"], "turn_end");
    assert!(reset["truncated"].as_bool().unwrap());
    assert_eq!(reset["next_seq"], 5019);
    assert!(reset["events"].as_array().unwrap().iter().all(|event| event["seq"].as_u64().unwrap() > 5018));
    assert!(reset["events"].as_array().unwrap().iter().any(|event| event["seq"] == 5019));
    let read = call(&observer, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
    assert_eq!(read["turns"].as_array().unwrap().last().unwrap()["status"], "Completed");
    let no_after = call(&observer, home.path(), Scope::Read, "thread_wait", json!({"thread_id":id,"timeout_ms":0}), || true, None).unwrap();
    assert_eq!(no_after["reason"], "turn_end");
    assert!(no_after["events"].as_array().unwrap().iter().any(|event| event["event"]["type"] == "turn_started"));
    for _ in 0..2 {
        let repeated = call(&observer, home.path(), Scope::Read, "thread_wait", json!({"thread_id":id,"after_seq":5019,"timeout_ms":0}), || true, None).unwrap();
        assert_eq!(repeated["reason"], "timeout");
        assert_eq!(repeated["next_seq"], 5019);
        assert_eq!(repeated["truncated"], false);
        assert!(repeated["events"].as_array().unwrap().is_empty());
    }
    event_replay::persist(home.path(), &ThreadEvent {
        thread_id: hisyocode_core::agent::ThreadId(id.into()), seq: 5020, at_ms: 5020,
        event: AgentEvent::Approval { request: hisyocode_core::agent::ApprovalRequest {
            id: "ask-reset".into(), turn_id: "turn-reset".into(), item_id: None,
            kind: hisyocode_core::agent::ApprovalKind::UserInput { prompt: "answer?".into(), questions: Vec::new() },
            detail: None, reason: None, diff: None,
        } },
    }, None).unwrap();
    let acknowledged = call(&observer, home.path(), Scope::Read, "thread_wait", json!({"thread_id":id,"after_seq":5020,"timeout_ms":0}), || true, None).unwrap();
    assert_eq!(acknowledged["reason"], "question");
    assert!(acknowledged["events"].as_array().unwrap().is_empty());
    for (seq, event) in [
        (5021, AgentEvent::ApprovalResolved { approval_id: "ask-reset".into(), decision: None }),
        (5022, AgentEvent::Approval { request: hisyocode_core::agent::ApprovalRequest {
            id: "tool-reset".into(), turn_id: "turn-reset".into(), item_id: None,
            kind: hisyocode_core::agent::ApprovalKind::Other { summary: "tool".into() },
            detail: None, reason: None, diff: None,
        } }),
    ] {
        event_replay::persist(home.path(), &ThreadEvent {
            thread_id: hisyocode_core::agent::ThreadId(id.into()), seq, at_ms: seq, event,
        }, None).unwrap();
    }
    let approved = call(&observer, home.path(), Scope::Read, "thread_wait", json!({"thread_id":id,"after_seq":5022,"timeout_ms":0}), || true, None).unwrap();
    assert_eq!(approved["reason"], "approval");
    assert!(approved["events"].as_array().unwrap().is_empty());
    let repeated_approval = call(&observer, home.path(), Scope::Read, "thread_wait", json!({"thread_id":id,"after_seq":5022,"timeout_ms":0}), || true, None).unwrap();
    assert_eq!(repeated_approval["reason"], "approval");
    assert!(repeated_approval["events"].as_array().unwrap().is_empty());
    drop(lease);
    let read = call(&observer, home.path(), Scope::Read, "thread_read", json!({"thread_id":id}), || true, None).unwrap();
    assert_eq!(read["status"]["type"], "exited");
    let interrupted_id = "h-interrupted";
    for (seq, event) in [
        AgentEvent::Started { native_session_id: "native-interrupted".into(), model: "model".into() },
        AgentEvent::TurnStarted { turn_id: "turn-interrupted".into() },
    ].into_iter().enumerate() {
        event_replay::persist(home.path(), &ThreadEvent {
            thread_id: hisyocode_core::agent::ThreadId(interrupted_id.into()),
            seq: seq as u64 + 1,
            at_ms: seq as u64 + 1,
            event,
        }, Some(&event_replay::MetaHint {
            native_session_id: Some("native-interrupted".into()),
            ..hint.clone()
        })).unwrap();
    }
    let interrupted = call(&observer, home.path(), Scope::Read, "thread_read", json!({"thread_id":interrupted_id}), || true, None).unwrap();
    assert_eq!(interrupted["status"]["type"], "exited");
    assert_eq!(interrupted["turns"][0]["status"], "Interrupted");
}



fn request(supervisor: &Supervisor, home: &Path, caller: Option<&str>, method: &str, params: Value) -> Value {
    let auth = crate::mcp::mcp_auth::Authorization::memory();
    let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string();
    let context = crate::mcp::mcp_settings::Context { auth: &auth, sidebar: None, now: std::time::SystemTime::now() };
    rpc(Some(supervisor), home, Scope::Full, body.as_bytes(), None, context, None, || true, caller).unwrap().1["result"].clone()
}

#[test]
fn reading_a_large_thread_is_split_into_pages_that_reach_every_turn() {
    let rules = (0..12).map(|index| {
        let prompt = format!("turn-{index}");
        let mut items: Vec<_> = (0..if index == 5 { 400 } else { 40 }).map(|command| {
            item(&prompt, &format!("command-{command}"), ItemKind::Command, "x".repeat(16_000))
        }).collect();
        items.push(item(&prompt, "reply", ItemKind::AgentMessage, format!("reply-{index}")));
        turn(&prompt, items, TurnOutcome::Completed)
    }).collect();
    let (home, supervisor) = fixture("codex", rules);
    let id = start(&supervisor, home.path(), "codex", "supervised", "turn-0");
    for index in 0..12 {
        if index > 0 { supervisor.send(&ThreadId(id.clone()), &format!("turn-{index}")).unwrap(); }
        settled(home.path(), &id, index + 1);
    }
    let read = |args: Value| {
        let result = request(&supervisor, home.path(), None, "tools/call", json!({"name":"hisyocode_thread_read","arguments":args}));
        assert_eq!(result["isError"], false, "{}", result["content"][0]["text"]);
        assert!(result.to_string().len() < 600_000, "{}", result.to_string().len());
        serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let latest = read(json!({"thread_id":id}));
    // 最初の送信は、ターンが始まる前の1件に入る。
    assert_eq!(latest["total"], 13);
    assert!(latest["turns"].as_array().unwrap().last().unwrap().to_string().contains("reply-11"));
    assert_eq!(latest["offset"].as_u64().unwrap() + latest["turns"].as_array().unwrap().len() as u64, 13);

    let (mut offset, mut seen) = (0, Vec::new());
    loop {
        let page = read(json!({"thread_id":id,"offset":offset}));
        assert_eq!(page["offset"], offset);
        for turn in page["turns"].as_array().unwrap() {
            let text = turn.to_string();
            let index = turn["index"].as_u64().unwrap();
            seen.push(index);
            if index > 0 {
                assert!(text.contains(&format!("reply-{}", index - 1)) && text.contains(&format!("\"turn-{}\"", index - 1)));
            }
        }
        let Some(next) = page["next_offset"].as_u64() else { break };
        offset = next;
    }
    assert_eq!(seen, (0..13).collect::<Vec<_>>());
    supervisor.shutdown();
}

#[cfg(unix)]
#[test]
fn reading_and_sending_do_not_load_the_whole_log() {
    use std::os::unix::fs::PermissionsExt;
    use crate::phone::phone_sidebar::{PhoneSidebar, SidebarSnapshot};

    let (home, supervisor) = fixture("codex", vec![turn("one", vec![], TurnOutcome::Completed)]);
    let id = start(&supervisor, home.path(), "codex", "supervised", "one");
    settled(home.path(), &id, 1);
    let page = event_replay::replay(home.path(), &id).unwrap();
    let limits = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sidebar = PhoneSidebar::default();
    sidebar.publish(SidebarSnapshot {
        sections: Vec::new(), collapsed_sections: Default::default(), host_pins: false, groups: Vec::new(),
        projects: Vec::new(), sessions: Arc::new(Vec::new()), thread_keys: Default::default(), project_boards: Default::default(),
        history: Some(Arc::new({
            let limits = limits.clone();
            move |_: &str, _, limit| { limits.lock().unwrap().push(limit); Some((page.clone(), 1)) }
        })),
    });
    // ログを読めば失敗する。
    let log = hisyocode_core::events::log_path(home.path(), &id).unwrap();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o000)).unwrap();
    let run = |tool: &str, args: Value| {
        call_external(&supervisor, home.path(), Scope::Full, tool, args, None, || true, None, Some(&sidebar))
            .unwrap_or_else(|error| panic!("{tool}: {error}"))
    };
    assert_eq!(run("thread_read", json!({"thread_id":id,"limit":1}))["total"], 1);
    assert_eq!(*limits.lock().unwrap(), [1]);
    run("thread_pin", json!({"thread_id":id}));
    run("thread_rename", json!({"thread_id":id,"title":"題"}));
    run("thread_send", json!({"thread_id":id,"prompt":"続き"}));
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
    supervisor.shutdown();
}

#[test]
fn threads_send_to_each_other_whatever_their_permissions() {
    let (home, supervisor) = fixture("claude", Vec::new());
    let caller = start(&supervisor, home.path(), "claude", "full_access", "hello");
    let auto = ThreadId(start(&supervisor, home.path(), "claude", "auto", "hello"));
    let key = |id: &str| supervisor.mcp_caller(&ThreadId(id.into())).unwrap();
    let send = |target: &str, caller: &str| call(&supervisor, home.path(), Scope::Supervised, "thread_send",
        json!({"thread_id":target,"prompt":"続き"}), || true, Some(&key(caller)));
    send(&auto.0, &caller).unwrap();
    assert_eq!(supervisor.start_meta(&auto).unwrap().1.permission_mode, PermissionMode::Auto);
    send(&caller, &auto.0).unwrap();
    assert_eq!(supervisor.start_meta(&ThreadId(caller)).unwrap().1.permission_mode, PermissionMode::FullAccess);
    supervisor.shutdown();
}

#[test]
fn a_thread_sends_to_a_linked_pc_as_a_thread_and_a_connected_app_does_not() {
    let (home, supervisor) = fixture("claude", Vec::new());
    let caller = start(&supervisor, home.path(), "claude", "supervised", "hello");
    let target = start(&supervisor, home.path(), "claude", "full_access", "hello");
    // 転送された要求を受け取り、つないだ先の代わりに同じ supervisor で受ける。
    let send = |caller: Option<&str>| {
        let (forwarded, request) = mpsc::channel();
        let remote: RemoteCall = Arc::new(move |_, scope, tool, args, from_thread| {
            forwarded.send(json!({"scope":scope,"tool":tool,"arguments":args,"from_thread":from_thread})).unwrap();
            Ok(json!({}))
        });
        call_external(&supervisor, home.path(), Scope::Supervised, "thread_send",
            json!({"thread_id":format!("@pc:{target}"),"prompt":"続き"}), Some(&remote), || true, caller, None).unwrap();
        call_linked(&supervisor, home.path(), request.recv().unwrap(), || true, None)
    };
    let key = supervisor.mcp_caller(&ThreadId(caller)).unwrap();
    send(Some(&key)).unwrap();
    assert!(send(None).unwrap_err().contains("承認は手動"));
    supervisor.shutdown();
}

#[test]
fn a_folder_can_be_chosen_inside_a_workspace() {
    let (home, supervisor) = fixture("codex", Vec::new());
    let workspace = home.path().join("workspace");
    let mut workspaces = Workspaces::default();
    workspaces.put(hisyocode_core::project::workspaces::Workspace {
        folder: workspace.to_string_lossy().into_owned(), additional_folders: vec!["/extra".into()], ..Default::default()
    });
    workspaces.save(home.path()).unwrap();
    let launch = |args| call_external(&supervisor, home.path(), Scope::Full, "thread_launch", args, None, || true, None, None);
    let started = launch(json!({
        "workspace":1, "folder":workspace.join("inner"), "provider":"codex", "prompt":"hello"
    })).unwrap();
    let (_, params, _) = supervisor.start_meta(&ThreadId(started["thread_id"].as_str().unwrap().into())).unwrap();
    assert_eq!(params.cwd, workspace.join("inner"));
    assert_eq!(params.location, Location::Native);
    assert_eq!(params.additional_folders, ["/extra"]);
    assert!(launch(json!({"provider":"codex","prompt":"hello"})).unwrap_err().contains("どちらか"));
    supervisor.shutdown();
}

#[test]
fn ids_with_an_agent_name_reach_the_same_thread() {
    let (home, supervisor) = fixture("codex", vec![turn("one", vec![], TurnOutcome::Completed)]);
    let id = start(&supervisor, home.path(), "codex", "supervised", "one");
    settled(home.path(), &id, 1);
    for tool in ["thread_read", "thread_pin", "thread_wait"] {
        let result = call_external(&supervisor, home.path(), Scope::Full, tool,
            json!({"thread_id":format!("codex/{id}"),"timeout_ms":0}), None, || true, None, None)
            .unwrap_or_else(|error| panic!("{tool}: {error}"));
        if tool == "thread_read" { assert_eq!(result["thread_id"], id); }
    }
    supervisor.shutdown();
}

#[test]
fn stopped_threads_are_listed_from_the_latest() {
    let (home, supervisor) = fixture("codex", vec![turn("one", vec![], TurnOutcome::Completed)]);
    let mut ids: Vec<_> = (0..3).map(|_| start(&supervisor, home.path(), "codex", "supervised", "one")).collect();
    for id in &ids { settled(home.path(), id, 1); }
    supervisor.shutdown();
    ids.sort();
    for (age, id) in ids.iter().rev().enumerate() {
        let log = std::fs::File::options().append(true)
            .open(hisyocode_core::events::log_path(home.path(), id).unwrap()).unwrap();
        log.set_modified(std::time::SystemTime::now() - Duration::from_secs(60 * (age as u64 + 1))).unwrap();
    }
    let after = Supervisor::new(Vec::new());
    for limit in 1..=ids.len() {
        let rows = call(&after, home.path(), Scope::Read, "thread_list", json!({"limit":limit}), || true, None).unwrap();
        let listed: Vec<_> = rows["threads"].as_array().unwrap().iter()
            .map(|row| row["thread_id"].as_str().unwrap()).collect();
        assert_eq!(listed, ids.iter().rev().take(limit).map(String::as_str).collect::<Vec<_>>());
    }
}

#[test]
fn waiting_reports_the_latest_turn_and_its_failure() {
    let noise = AgentEvent::AvailableCommands { commands: Vec::new() };
    let mut items: Vec<_> = (0..260).map(|index| item("many", &index.to_string(), ItemKind::AgentMessage, "text".into())).collect();
    items.push(noise);
    let (home, supervisor) = fixture("codex", vec![
        turn("one", vec![item("one", "reply", ItemKind::AgentMessage, "前の返答".into())], TurnOutcome::Completed),
        turn("many", items, TurnOutcome::Failed { message: "上限です".into() }),
    ]);
    let id = start(&supervisor, home.path(), "codex", "supervised", "one");
    settled(home.path(), &id, 1);
    supervisor.send(&ThreadId(id.clone()), "many").unwrap();
    settled(home.path(), &id, 2);
    let wait = |args: Value| call(&supervisor, home.path(), Scope::Read, "thread_wait", args, || true, None).unwrap();
    let first = wait(json!({"thread_id":id,"after_seq":0,"timeout_ms":2000}));
    assert_eq!(first["last_error"], "上限です");
    assert_eq!(first["has_more"], true);
    let rest = wait(json!({"thread_id":id,"after_seq":first["next_seq"],"timeout_ms":2000}));
    assert_eq!(rest["has_more"], false);

    let latest = wait(json!({"thread_id":id,"timeout_ms":2000}));
    // 応答が終わった後の記録が、間に足されることがある。
    assert!(latest["next_seq"].as_u64() >= rest["next_seq"].as_u64());
    assert_eq!(latest["last_error"], "上限です");
    let text = latest["events"].to_string();
    assert!(!text.contains("前の返答") && !text.contains("available_commands"), "{text}");
    assert!(text.contains("上限です"));
    supervisor.shutdown();
}

#[test]
fn coordinator_tools_are_listed_only_for_the_coordinator() {
    let (home, supervisor) = fixture("codex", Vec::new());
    let project = agent_projects::create(home.path(), "課題".into(), String::new(), String::new(), vec![]).unwrap();
    let member = |coordinator| {
        let id = supervisor.start(&ProviderId("codex".into()), StartParams {
            project: Some(ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator }),
            side_session: false, account_profile: None, cwd: home.path().to_owned(), location: Location::Native,
            additional_folders: Vec::new(), model: None, effort: None, permission_mode: PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, service_tier: None, fork_from_native_id: None,
        }).unwrap();
        supervisor.mcp_caller(&id).unwrap()
    };
    let (coordinator, worker) = (member(true), member(false));
    let listed = |caller: Option<&str>| {
        let names = request(&supervisor, home.path(), caller, "tools/list", json!({}))["tools"].as_array().unwrap().iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert!(names.iter().any(|name| name == "hisyocode_project_memory_read"));
        names.iter().any(|name| name == "hisyocode_project_status")
    };
    assert!(listed(Some(&coordinator)));
    assert!(!listed(Some(&worker)));
    assert!(!listed(None));
    // 起動直後で、まだ引けないキー。
    assert!(listed(Some("starting")));
    supervisor.shutdown();
}

#[test]
fn argument_errors_name_the_problem() {
    let (home, supervisor) = fixture("codex", Vec::new());
    for (tool, args, expected) in [
        ("thread_list", json!({"limit":"40"}), "invalid type: string \"40\""),
        ("thread_list", json!({"state":"running"}), "unknown variant `running`"),
        ("thread_launch", json!({"prompt":"hello"}), "missing field `provider`"),
    ] {
        let error = call(&supervisor, home.path(), Scope::Full, tool, args, || true, None).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
}
