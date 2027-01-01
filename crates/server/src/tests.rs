use crate::*;
use crate::backend::{fixture_session, MemoryBackend};
use hisyocode_core::session::{
    AgentKind, ApprovalKind, ApprovalRequest, GitContext, Session, SessionId, Turn, TurnStatus,
};
use hisyocode_core::threads::{Placement, ThreadKey};

fn request(id: &str, method: &str, body: serde_json::Value) -> RpcRequest {
    RpcRequest {
        id: id.to_string(),
        method: method.to_string(),
        body,
    }
}

fn fresh() -> Loopback<MemoryBackend> {
    Loopback::new(MemoryBackend::new())
}

fn sessions_of(response: &RpcResponse) -> Vec<Session> {
    match &response.body {
        Some(body) => match serde_json::from_value(body.clone()) {
            Ok(sessions) => sessions,
            Err(_) => panic!("mismatch"),
        },
        None => panic!("mismatch"),
    }
}

#[test]
fn sessions_list_echoes_id_and_returns_inserted_sessions() {
    let mut loopback = fresh();
    let empty = loopback.call(request("list-0", "sessions.list", serde_json::Value::Null));
    assert_eq!(empty.id, "list-0");
    assert_eq!(empty.error, None);
    assert!(sessions_of(&empty).is_empty());

    loopback
        .backend_mut()
        .insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
    loopback
        .backend_mut()
        .insert_session(fixture_session("s2", "Beta", AgentKind::Claude));
    let response = loopback.call(request("list-1", "sessions.list", serde_json::Value::Null));
    assert_eq!(response.id, "list-1");
    assert_eq!(response.error, None);
    let listed = sessions_of(&response);
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, SessionId("s1".to_string()));
    assert_eq!(listed[0].title.as_deref(), Some("Alpha"));
    assert_eq!(listed[0].agent, AgentKind::Codex);
    assert_eq!(listed[1].id, SessionId("s2".to_string()));
    assert_eq!(listed[1].title.as_deref(), Some("Beta"));
    assert_eq!(listed[1].agent, AgentKind::Claude);
}

#[test]
fn send_records_request_and_returns_backend_result() {
    let req = SendReq {
        runtime: "codex".to_string(),
        session_id: "s1".to_string(),
        cwd: "/work".to_string(),
        text: "hello".to_string(),
        mode: "queue".to_string(),
        client_id: "c1".to_string(),
    };
    let mut loopback = fresh();
    loopback
        .backend_mut()
        .set_send_result(Ok("from-memory".to_string()));
    let response = loopback.call(request(
        "req-1",
        "send",
        serde_json::to_value(&req).expect("send json"),
    ));
    assert_eq!(response.id, "req-1");
    assert_eq!(response.error, None);
    assert_eq!(
        response.body,
        Some(serde_json::Value::String("from-memory".to_string()))
    );
    let recorded = loopback.backend().recorded_sends();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].runtime, req.runtime);
    assert_eq!(recorded[0].session_id, req.session_id);
    assert_eq!(recorded[0].cwd, req.cwd);
    assert_eq!(recorded[0].text, req.text);
    assert_eq!(recorded[0].mode, req.mode);
    assert_eq!(recorded[0].client_id, req.client_id);

    loopback
        .backend_mut()
        .set_send_result(Err("backend-down".to_string()));
    let failed = loopback.call(request(
        "req-2",
        "send",
        serde_json::to_value(&req).expect("send json"),
    ));
    assert_eq!(failed.id, "req-2");
    assert_eq!(failed.body, None);
    assert_eq!(failed.error.as_deref(), Some("backend-down"));
    assert_eq!(loopback.backend().recorded_sends().len(), 2);
}

#[test]
fn send_empty_text_is_forwarded() {
    let mut loopback = fresh();
    let response = loopback.call(request(
        "req-empty",
        "send",
        serde_json::json!({
            "runtime": "codex",
            "sessionId": "s1",
            "cwd": "/work",
            "text": "",
            "mode": "queue"
        }),
    ));
    assert_eq!(response.id, "req-empty");
    assert_eq!(response.error, None);
    assert_eq!(
        response.body,
        Some(serde_json::Value::String("queued".to_string()))
    );
    let recorded = loopback.backend().recorded_sends();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].text, "");
}

#[test]
fn send_invalid_body_records_nothing() {
    let mut loopback = fresh();
    let response = loopback.call(request(
        "req-bad",
        "send",
        serde_json::json!({"sessionId": "s1", "text": "hello"}),
    ));
    assert_eq!(response.id, "req-bad");
    assert_eq!(response.body, None);
    assert_eq!(response.error.as_deref(), Some("invalid send"));
    assert!(loopback.backend().recorded_sends().is_empty());
}

#[test]
fn decide_records_request_and_returns_backend_result() {
    let req = DecideReq {
        runtime: "claude".to_string(),
        session_id: "s1".to_string(),
        cwd: "/work".to_string(),
        action: "allow".to_string(),
        call_id: "call-9".to_string(),
    };
    let mut loopback = fresh();
    loopback
        .backend_mut()
        .set_decide_result(Ok("from-decide".to_string()));
    let response = loopback.call(request(
        "decide-1",
        "permit.decide",
        serde_json::to_value(&req).expect("decide json"),
    ));
    assert_eq!(response.id, "decide-1");
    assert_eq!(response.error, None);
    assert_eq!(
        response.body,
        Some(serde_json::Value::String("from-decide".to_string()))
    );
    let recorded = loopback.backend().recorded_decides();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].runtime, req.runtime);
    assert_eq!(recorded[0].session_id, req.session_id);
    assert_eq!(recorded[0].cwd, req.cwd);
    assert_eq!(recorded[0].action, req.action);
    assert_eq!(recorded[0].call_id, req.call_id);
}

#[test]
fn decide_invalid_body_records_nothing() {
    let mut loopback = fresh();
    let response = loopback.call(request("decide-bad", "permit.decide", serde_json::json!(1)));
    assert_eq!(response.id, "decide-bad");
    assert_eq!(response.body, None);
    assert_eq!(response.error.as_deref(), Some("invalid decide"));
    assert!(loopback.backend().recorded_decides().is_empty());
    assert!(loopback.backend().recorded_sends().is_empty());
}

#[test]
fn unknown_method_errors_and_echoes_id() {
    let mut loopback = fresh();
    let response = loopback.call(request("req-x", "nope", serde_json::Value::Null));
    assert_eq!(response.id, "req-x");
    assert_eq!(response.body, None);
    assert_eq!(response.error.as_deref(), Some("unknown method"));
    assert!(loopback.backend().recorded_sends().is_empty());
    assert!(loopback.backend().recorded_decides().is_empty());
}

fn listed(loopback: &mut Loopback<MemoryBackend>) -> serde_json::Value {
    let response = loopback.call(request("list", "threads.list", serde_json::json!({})));
    assert_eq!(response.error, None);
    match response.body {
        Some(body) => body,
        None => panic!("mismatch"),
    }
}

fn keys_of(body: &serde_json::Value, section: &str) -> Vec<String> {
    let rows = match body["sections"][section].as_array() {
        Some(rows) => rows,
        None => panic!("mismatch"),
    };
    rows.iter()
        .map(|row| match row["key"].as_str() {
            Some(key) => key.to_string(),
            None => panic!("mismatch"),
        })
        .collect()
}

fn row<'a>(body: &'a serde_json::Value, section: &str, key: &str) -> &'a serde_json::Value {
    let rows = match body["sections"][section].as_array() {
        Some(rows) => rows,
        None => panic!("mismatch"),
    };
    match rows.iter().find(|row| row["key"] == key) {
        Some(row) => row,
        None => panic!("mismatch"),
    }
}

fn running(id: &str, title: &str, agent: AgentKind) -> Session {
    let mut session = fixture_session(id, title, agent);
    session.turns.push(Turn {
        index: 0,
        status: TurnStatus::Running,
        started_at: None,
        completed_at: None,
        items: Vec::new(),
        usage: None,
        user_message_sends: Default::default(), user_message_texts: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    });
    session
}

fn mutate(
    loopback: &mut Loopback<MemoryBackend>,
    method: &str,
    body: serde_json::Value,
) -> RpcResponse {
    loopback.call(request("m", method, body))
}

fn assert_undo_restores(
    loopback: &mut Loopback<MemoryBackend>,
    method: &str,
    body: serde_json::Value,
) {
    let before = listed(loopback);
    let response = mutate(loopback, method, body);
    assert_eq!(response.error, None);
    let undo = match &response.body {
        Some(body) => body["undo"].clone(),
        None => panic!("mismatch"),
    };
    assert_ne!(listed(loopback), before);
    let restored = loopback.call(request("u", "threads.undo", undo));
    assert_eq!(restored.error, None);
    assert_eq!(listed(loopback), before);
}

#[test]
fn capabilities_lists_every_method() {
    let mut loopback = fresh();
    let response = loopback.call(request("cap", "server.capabilities", serde_json::json!({})));
    assert_eq!(response.id, "cap");
    assert_eq!(response.error, None);
    let body = match &response.body {
        Some(body) => body,
        None => panic!("mismatch"),
    };
    let methods: Vec<&str> = match body["methods"].as_array() {
        Some(methods) => methods
            .iter()
            .map(|method| match method.as_str() {
                Some(method) => method,
                None => panic!("mismatch"),
            })
            .collect(),
        None => panic!("mismatch"),
    };
    assert_eq!(
        methods,
        vec![
            "sessions.list",
            "send",
            "permit.decide",
            "server.capabilities",
            "threads.list",
            "threads.pin",
            "threads.unpin",
            "threads.rename",
            "threads.settle",
            "threads.unsettle",
            "threads.snooze",
            "threads.wake",
            "threads.archive",
            "threads.unarchive",
            "threads.delete",
            "threads.autoSettle",
            "threads.undo",
            "agent.providers",
            "agent.models",
            "agent.locations",
            "agent.start",
            "agent.startRemoteChild",
            "agent.resumeThread",
            "agent.delegate",
            "agent.resume",
            "agent.send",
            "agent.sendPrompt",
            "agent.setPermissionMode",
            "agent.answerInput",
            "agent.setGoal",
            "agent.pauseGoal",
            "agent.resumeGoal",
            "agent.clearGoal",
            "agent.compact",
            "agent.compactAfterCacheExpiry",
            "agent.revert",
            "agent.setName",
            "agent.clear",
            "agent.approve",
            "agent.stop",
            "agent.interrupt",
            "agent.list",
            "agent.pinThread",
            "agent.setThreadRead",
            "agent.usage",
            "agent.eventsBatch",
            "agent.firstReply",
            "agent.sessionHooks",
            "agent.sessionMcp",
            "agent.sessionPrompts",
            "agent.agyWorker",
            "agent.projectPorts",
            "agent.folders",
            "agent.projectFiles",
            "agent.projectFile",
            "threads.events",
            "threads.handoff",
            "search",
            "queue.list",
            "queue.enqueue",
            "queue.edit",
            "queue.remove",
            "queue.moveUp",
            "queue.moveDown",
            "queue.sendNow",
            "queue.hold",
            "queue.resume",
            "queue.holdAll",
            "pending.list",
            "pending.enqueue",
            "pending.flush",
            "workspace.worktree",
            "workspace.scratch",
            "workspace.remove",
            "lsp.definition",
            "lsp.references",
            "lsp.hover",
            "lsp.symbols",
            "lsp.status",
            "lsp.control",
            "lsp.install",
            "app.version",
            "app.update",
            DESKTOP_SHUTDOWN_WHEN_IDLE,
            SUPERVISOR_CALL,
        ]
    );
    assert_eq!(body["steer"], false);
    assert_eq!(body["archive"], true);
    assert_eq!(body["search"], true);
    assert_eq!(body["checkpoints"], false);
    for method in methods {
        let response = loopback.call(request("probe", method, serde_json::json!({})));
        assert_ne!(response.error.as_deref(), Some("unknown method"));
    }
}

#[test]
fn threads_list_keeps_parent_pinned_while_child_awaits_approval() {
    for status_only in [true, false] {
        let mut loopback = fresh();
        let mut parent = fixture_session("parent", "Parent", AgentKind::Codex);
        parent.updated_at = Some(1);
        let mut child = running("child", "Child", AgentKind::Codex);
        child.parent = Some(parent.id.clone());
        child.turns[0].status = if status_only { TurnStatus::WaitingApproval } else { TurnStatus::Completed };
        if !status_only {
            child.pending_approvals.push(ApprovalRequest {
                kind: ApprovalKind::Command, detail: String::new(), requested_at: None, call_id: String::new(),
            });
        }
        loopback.backend_mut().insert_session(parent);
        loopback.backend_mut().insert_session(child);
        assert_eq!(mutate(&mut loopback, "threads.pin", serde_json::json!({"key": "codex/parent"})).error, None);
        loopback.backend_mut().set_now(7 * 86_400_000 + 1);

        assert_eq!(keys_of(&listed(&mut loopback), "pinned"), ["codex/parent"]);
        let meta = &loopback.backend().threads().threads[&ThreadKey("codex/parent".into())];
        assert_eq!(meta.placement, Placement::Active);
        assert_eq!(meta.pin, Some(0));
    }
}

#[test]
fn threads_list_auto_settle_respects_host_setting_for_a_pinned_thread() {
    use hisyocode_core::secretary::extra::{self, Features};

    let home = tempfile::tempdir().unwrap();
    let mut loopback = fresh();
    loopback.backend_mut().phone_home = Some(home.path().to_owned());
    let mut session = fixture_session("old", "Old", AgentKind::Codex);
    session.updated_at = Some(1);
    loopback.backend_mut().insert_session(session);
    loopback.backend_mut().set_now(7 * 86_400_000 + 1);
    assert_eq!(mutate(&mut loopback, "threads.pin", serde_json::json!({"key": "codex/old"})).error, None);

    extra::save_in(home.path(), Features { auto_settle: false, ..Features::default() }).unwrap();
    assert_eq!(keys_of(&listed(&mut loopback), "pinned"), ["codex/old"]);
    extra::save_in(home.path(), Features { auto_settle: true, ..Features::default() }).unwrap();
    assert_eq!(keys_of(&listed(&mut loopback), "settled"), ["codex/old"]);
}

#[test]
fn threads_list_auto_settle_keeps_switched_anchor_pinned_until_idle() {
    use hisyocode_core::providers::provider_switch::{ProviderSwitchStore, SwitchChain, SwitchSegment};

    for status in [TurnStatus::Running, TurnStatus::WaitingApproval, TurnStatus::Completed] {
        let home = tempfile::tempdir().unwrap();
        let mut loopback = fresh();
        loopback.backend_mut().phone_home = Some(home.path().to_owned());
        let mut anchor = fixture_session("old", "Old", AgentKind::Codex);
        anchor.updated_at = Some(1);
        let mut switched = running("switched", "Switched", AgentKind::Claude);
        let busy = status != TurnStatus::Completed;
        switched.turns[0].status = status;
        let key = ThreadKey::of(&anchor);
        let mut switches = ProviderSwitchStore::default();
        switches.chains.insert(key.clone(), SwitchChain {
            anchor: key.clone(),
            pending: None,
            segments: [
                (key.clone(), "codex"),
                (ThreadKey::of(&switched), "claude"),
            ].into_iter().map(|(key, provider)| SwitchSegment {
                key, provider: provider.into(), model: None, started_at: None,
            }).collect(),
        });
        provider_switch::save(home.path(), &switches).unwrap();
        loopback.backend_mut().insert_session(anchor);
        loopback.backend_mut().insert_session(switched);
        loopback.backend_mut().set_now(7 * 86_400_000 + 1);
        assert_eq!(mutate(&mut loopback, "threads.pin", serde_json::json!({"key": key})).error, None);

        let section = if busy { "pinned" } else { "settled" };
        assert_eq!(keys_of(&listed(&mut loopback), section), [key.0]);
    }
}

#[test]
fn threads_list_hides_a_snoozed_pin_until_it_wakes() {
    let session = fixture_session("snoozed", "Snoozed", AgentKind::Codex);
    let key = ThreadKey::of(&session);
    let mut store = MetaStore::default();
    store.pin(key.clone(), 1);
    store.snooze(key, 10, 2);
    assert!(list_value(3, std::slice::from_ref(&session), &store, &HashMap::new()).unwrap()["sections"]["snoozed"][0]["pin"].is_null());
    assert_eq!(list_value(10, &[session], &store, &HashMap::new()).unwrap()["sections"]["pinned"][0]["pin"], 0);
}

#[test]
fn threads_list_sections_for_a_mixed_fixture() {
    let mut loopback = fresh();
    loopback.backend_mut().set_now(10);
    let mut pinned = fixture_session("pin", "Pinned title", AgentKind::Codex);
    pinned.cwd = Some(std::path::PathBuf::from("repo"));
    pinned.git = Some(GitContext {
        branch: Some("main".to_string()),
        worktree: None,
    });
    pinned.updated_at = Some(4);
    loopback.backend_mut().insert_session(pinned);
    loopback
        .backend_mut()
        .insert_session(fixture_session("exp", "Expired snooze", AgentKind::Claude));
    loopback
        .backend_mut()
        .insert_session(fixture_session("live", "Live snooze", AgentKind::Cursor));
    let mut settled = fixture_session("done", "Settled title", AgentKind::Grok);
    settled.pending_approvals.push(ApprovalRequest {
        kind: ApprovalKind::Command,
        detail: String::new(),
        requested_at: None,
        call_id: String::new(),
    });
    loopback.backend_mut().insert_session(settled);
    loopback
        .backend_mut()
        .insert_session(running("hide", "archived-secret-title", AgentKind::Devin));
    loopback
        .backend_mut()
        .insert_session(running("run", "Working title", AgentKind::OpenCode));

    assert_eq!(
        mutate(&mut loopback, "threads.pin", serde_json::json!({"key": "codex/pin"})).error,
        None
    );
    assert_eq!(
        mutate(
            &mut loopback,
            "threads.snooze",
            serde_json::json!({"key": "claude/exp", "until": 50})
        )
        .error,
        None
    );
    assert_eq!(
        mutate(
            &mut loopback,
            "threads.snooze",
            serde_json::json!({"key": "cursor/live", "until": 500})
        )
        .error,
        None
    );
    loopback.backend_mut().set_now(50);
    assert_eq!(
        mutate(&mut loopback, "threads.settle", serde_json::json!({"key": "grok/done"})).error,
        None
    );
    assert_eq!(
        mutate(
            &mut loopback,
            "threads.archive",
            serde_json::json!({"key": "devin/hide"})
        )
        .error,
        None
    );

    let body = listed(&mut loopback);
    assert_eq!(body["now"], 50);
    assert_eq!(keys_of(&body, "pinned"), vec!["codex/pin".to_string()]);
    assert_eq!(keys_of(&body, "working"), vec!["opencode/run".to_string()]);
    assert_eq!(keys_of(&body, "active"), vec!["claude/exp".to_string()]);
    assert_eq!(keys_of(&body, "snoozed"), vec!["cursor/live".to_string()]);
    assert_eq!(keys_of(&body, "settled"), vec!["grok/done".to_string()]);

    let pin = row(&body, "pinned", "codex/pin");
    assert_eq!(pin["agent"], "codex");
    assert_eq!(pin["id"], "pin");
    assert_eq!(pin["title"], "Pinned title");
    assert_eq!(pin["cwd"], "repo");
    assert_eq!(pin["branch"], "main");
    assert_eq!(pin["updatedAt"], 4);
    assert_eq!(pin["lastStatus"], "none");
    assert_eq!(pin["pendingApprovals"], 0);
    assert_eq!(pin["pin"], 0);
    assert_eq!(pin["snoozedUntil"], serde_json::Value::Null);
    assert_eq!(pin["settledAt"], serde_json::Value::Null);
    assert_eq!(pin["autoSettle"], "follow");

    let expired = row(&body, "active", "claude/exp");
    assert_eq!(expired["snoozedUntil"], 50);
    assert_eq!(expired["lastStatus"], "none");
    assert_eq!(expired["updatedAt"], serde_json::Value::Null);

    assert_eq!(row(&body, "snoozed", "cursor/live")["snoozedUntil"], 500);
    let settled_row = row(&body, "settled", "grok/done");
    assert_eq!(settled_row["settledAt"], 50);
    assert_eq!(settled_row["pendingApprovals"], 1);
    assert_eq!(settled_row["pin"], serde_json::Value::Null);
    assert_eq!(row(&body, "working", "opencode/run")["lastStatus"], "running");
    assert!(!body.to_string().contains("archived-secret-title"));
}

#[test]
fn each_mutation_undo_restores_the_previous_list() {
    let mut loopback = fresh();
    loopback.backend_mut().set_now(100);
    loopback
        .backend_mut()
        .insert_session(fixture_session("s", "Original", AgentKind::Codex));
    let key = serde_json::json!({"key": "codex/s"});

    assert_undo_restores(&mut loopback, "threads.pin", key.clone());
    assert_eq!(mutate(&mut loopback, "threads.pin", key.clone()).error, None);
    assert_undo_restores(&mut loopback, "threads.unpin", key.clone());
    assert_eq!(mutate(&mut loopback, "threads.unpin", key.clone()).error, None);

    assert_undo_restores(
        &mut loopback,
        "threads.rename",
        serde_json::json!({"key": "codex/s", "title": "Override"}),
    );
    assert_undo_restores(&mut loopback, "threads.settle", key.clone());
    assert_eq!(mutate(&mut loopback, "threads.settle", key.clone()).error, None);
    assert_undo_restores(&mut loopback, "threads.unsettle", key.clone());
    assert_eq!(mutate(&mut loopback, "threads.unsettle", key.clone()).error, None);

    assert_undo_restores(
        &mut loopback,
        "threads.snooze",
        serde_json::json!({"key": "codex/s", "until": 500}),
    );
    assert_eq!(
        mutate(
            &mut loopback,
            "threads.snooze",
            serde_json::json!({"key": "codex/s", "until": 500})
        )
        .error,
        None
    );
    assert_undo_restores(&mut loopback, "threads.wake", key.clone());
    assert_eq!(mutate(&mut loopback, "threads.wake", key.clone()).error, None);

    assert_undo_restores(&mut loopback, "threads.archive", key.clone());
    assert_eq!(mutate(&mut loopback, "threads.archive", key.clone()).error, None);
    assert_undo_restores(&mut loopback, "threads.unarchive", key.clone());
    assert_eq!(mutate(&mut loopback, "threads.unarchive", key.clone()).error, None);

    assert_undo_restores(
        &mut loopback,
        "threads.autoSettle",
        serde_json::json!({"key": "codex/s", "mode": "never"}),
    );
    assert_eq!(
        mutate(
            &mut loopback,
            "threads.autoSettle",
            serde_json::json!({"key": "codex/s", "mode": "never"})
        )
        .error,
        None
    );
    assert_undo_restores(
        &mut loopback,
        "threads.autoSettle",
        serde_json::json!({"key": "codex/s", "mode": "follow"}),
    );
    assert_undo_restores(&mut loopback, "threads.delete", key.clone());
}

#[test]
fn unknown_thread_and_past_snooze_and_save_failure() {
    let mut loopback = fresh();
    loopback.backend_mut().set_now(100);
    loopback
        .backend_mut()
        .insert_session(fixture_session("s", "Original", AgentKind::Codex));
    loopback
        .backend_mut()
        .insert_session(fixture_session("other", "beta-only-title", AgentKind::Claude));

    let unknown = mutate(
        &mut loopback,
        "threads.pin",
        serde_json::json!({"key": "codex/missing", "title": "beta-only-title"}),
    );
    assert_eq!(unknown.error.as_deref(), Some("unknown thread"));
    assert_eq!(unknown.body, None);
    assert!(!unknown.error.unwrap_or_default().contains("beta-only-title"));
    assert!(loopback.backend().threads().threads.is_empty());

    let past = mutate(
        &mut loopback,
        "threads.snooze",
        serde_json::json!({"key": "codex/s", "until": 100}),
    );
    assert_eq!(past.error.as_deref(), Some("invalid request"));
    assert_eq!(past.body, None);
    let earlier = mutate(
        &mut loopback,
        "threads.snooze",
        serde_json::json!({"key": "codex/s", "until": 99}),
    );
    assert_eq!(earlier.error.as_deref(), Some("invalid request"));
    assert!(loopback.backend().threads().threads.is_empty());

    let bad = mutate(
        &mut loopback,
        "threads.pin",
        serde_json::json!({"title": "beta-only-title"}),
    );
    assert_eq!(bad.error.as_deref(), Some("invalid request"));
    assert_eq!(bad.body, None);
    let bad_text = serde_json::to_string(&bad).unwrap_or_default();
    assert!(!bad_text.contains("beta-only-title"));

    let bad_mode = mutate(
        &mut loopback,
        "threads.autoSettle",
        serde_json::json!({"key": "codex/s", "mode": "sometimes"}),
    );
    assert_eq!(bad_mode.error.as_deref(), Some("invalid request"));

    assert_eq!(
        mutate(&mut loopback, "threads.pin", serde_json::json!({"key": "codex/s"})).error,
        None
    );
    let stored = loopback.backend().threads().clone();
    loopback.backend_mut().fail_thread_save(true);
    let failed = mutate(
        &mut loopback,
        "threads.rename",
        serde_json::json!({"key": "codex/s", "title": "beta-only-title"}),
    );
    assert_eq!(failed.id, "m");
    assert_eq!(failed.body, None);
    assert_eq!(failed.error.as_deref(), Some("threads file"));
    assert!(!failed.error.unwrap_or_default().contains("beta-only-title"));
    assert_eq!(loopback.backend().threads(), &stored);

    loopback.backend_mut().fail_thread_save(false);
    let body = listed(&mut loopback);
    assert_eq!(keys_of(&body, "pinned"), vec!["codex/s".to_string()]);
    assert_eq!(row(&body, "pinned", "codex/s")["title"], "Original");
}

#[test]
fn list_settles_an_idle_eight_day_thread_and_keeps_six_days() {
    const DAY: u64 = 86_400_000;
    let now = 8 * DAY;
    let mut loopback = fresh();
    loopback.backend_mut().set_now(now);
    let mut old = fixture_session("old", "Old title", AgentKind::Codex);
    old.updated_at = Some(0);
    let mut young = fixture_session("young", "Young title", AgentKind::Claude);
    young.updated_at = Some(now - 6 * DAY);
    loopback.backend_mut().insert_session(old);
    loopback.backend_mut().insert_session(young);

    let body = listed(&mut loopback);
    assert_eq!(body["now"], now);
    assert_eq!(keys_of(&body, "settled"), vec!["codex/old".to_string()]);
    assert_eq!(keys_of(&body, "active"), vec!["claude/young".to_string()]);
    assert!(keys_of(&body, "pinned").is_empty());
    assert!(keys_of(&body, "working").is_empty());
    assert!(keys_of(&body, "snoozed").is_empty());
    assert_eq!(row(&body, "settled", "codex/old")["settledAt"], now);
    assert_eq!(row(&body, "active", "claude/young")["settledAt"], serde_json::Value::Null);

    let store = loopback.backend().threads().clone();
    assert_eq!(
        store.threads[&ThreadKey("codex/old".to_string())].placement,
        Placement::Settled { at: now }
    );
    assert!(store.threads.get(&ThreadKey("claude/young".to_string())).is_none());

    let again = listed(&mut loopback);
    assert_eq!(again, body);
    assert_eq!(loopback.backend().threads(), &store);
}

#[test]
fn send_to_archived_thread_is_rejected() {
    let mut loopback = fresh();
    loopback.backend_mut().set_now(1);
    loopback
        .backend_mut()
        .insert_session(fixture_session("a", "Alpha", AgentKind::Codex));
    loopback
        .backend_mut()
        .insert_session(fixture_session("b", "Beta", AgentKind::Claude));
    assert_eq!(
        mutate(&mut loopback, "threads.archive", serde_json::json!({"key": "codex/a"})).error,
        None
    );

    let rejected = loopback.call(request(
        "send-a",
        "send",
        serde_json::json!({
            "runtime": "Codex",
            "sessionId": "a",
            "cwd": "/work",
            "text": "do-not-leak-send",
            "mode": "queue"
        }),
    ));
    assert_eq!(rejected.id, "send-a");
    assert_eq!(rejected.body, None);
    assert_eq!(rejected.error.as_deref(), Some("archived"));
    let rejected_error = rejected.error.as_deref().unwrap_or("");
    assert!(!rejected_error.contains("do-not-leak-send"));
    assert!(!rejected_error.contains("Beta"));
    assert!(loopback.backend().recorded_sends().is_empty());

    let accepted = loopback.call(request(
        "send-b",
        "send",
        serde_json::json!({
            "runtime": "claude",
            "sessionId": "b",
            "cwd": "/work",
            "text": "hello",
            "mode": "queue"
        }),
    ));
    assert_eq!(accepted.error, None);
    assert_eq!(
        accepted.body,
        Some(serde_json::Value::String("queued".to_string()))
    );
    let recorded = loopback.backend().recorded_sends();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].session_id, "b");
    assert_eq!(recorded[0].text, "hello");

    let again = loopback.call(request(
        "send-a2",
        "send",
        serde_json::json!({
            "runtime": "codex",
            "sessionId": "a",
            "cwd": "/work",
            "text": "again",
            "mode": "queue"
        }),
    ));
    assert_eq!(again.error.as_deref(), Some("archived"));
    assert_eq!(loopback.backend().recorded_sends().len(), 1);
}

#[test]
fn send_to_deleted_thread_is_rejected() {
    let mut loopback = fresh();
    loopback.backend_mut().set_now(1);
    loopback
        .backend_mut()
        .insert_session(fixture_session("a", "Alpha", AgentKind::Codex));
    assert_eq!(
        mutate(&mut loopback, "threads.delete", serde_json::json!({"key": "codex/a"})).error,
        None
    );
    let rejected = loopback.call(request(
        "send-del",
        "send",
        serde_json::json!({
            "runtime": "codex",
            "sessionId": "a",
            "cwd": "/work",
            "text": "do-not-send",
            "mode": "queue"
        }),
    ));
    assert_eq!(rejected.error.as_deref(), Some("deleted"));
    assert!(loopback.backend().recorded_sends().is_empty());
    let listed = loopback.call(request("list", "threads.list", serde_json::json!({})));
    assert!(!listed.body.as_ref().map(ToString::to_string).unwrap_or_default().contains("Alpha"));
}
