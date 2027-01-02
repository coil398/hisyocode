use super::*;

#[test]
fn wsl_resume_timeout_keeps_the_original_queue_live_until_the_distro_answers() {
    use hisyocode_core::agent::AgentError;
    for mode in ["now", "queue"] {
        let home = tempfile::tempdir().unwrap();
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        event_replay::persist(home.path(), &ThreadEvent {
            thread_id: ThreadId(THREAD.into()), seq: 1, at_ms: 1,
            event: AgentEvent::Started { native_session_id: "native-agy".into(), model: "fake".into() },
        }, Some(&MetaHint {
            agent: "agy".into(), cwd: Some(home.path().display().to_string()), ..Default::default()
        })).unwrap();
        root.refresh.home = Some(home.path().to_owned());
        root.term_base = Some(home.path().to_owned());
        root.start_state_writer(home.path().to_owned());
        root.list.sessions.push(super::super::super::test_session("other", "other", TurnStatus::Completed));
        let (done, reconnecting) = mpsc::channel();
        root.refresh.reconnecting.insert(key.clone(), ThreadJob(reconnecting));
        root.composer.send_mode = mode.into();
        root.composer.set_draft("before editing");
        root.dispatch("composer.send").unwrap();
        let item = root.queue.threads[&key].items[0].clone();
        let (probe, pending) = mpsc::channel();
        root.refresh.wsl_checks.insert("Ubuntu".into(), ThreadJob(pending));
        done.send(ResumeAttempt::from_result(Err(AgentError::Launch {
            message: "WSL が応答しません（WSL2 Ubuntu）".into(), detail: "wsl.exe timed out".into(),
        }), Some(&Location::Wsl { distro: "Ubuntu".into() }))).unwrap();
        assert!(root.poll_agent_jobs());
        assert!(root.local_reconnecting(&key));
        assert!(!root.queue.threads[&key].held);
        assert!(root.refresh.queue_sending.is_empty());
        assert!(root.shown_error().is_none());
        assert_eq!(root.queue_send_plan(&item).unwrap().0.label(), "今すぐ送る");
        root.queue_selected = Some(item.id.clone());
        root.dispatch("queue.edit").unwrap();
        root.composer.set_draft(MESSAGE);
        root.dispatch("queue.applyEdit").unwrap();
        root.list.select(1);
        probe.send(Ok(false)).unwrap();
        assert!(root.collect_agent_jobs());
        assert!(!root.refresh.wsl_checks.contains_key("Ubuntu"));
        assert!(!root.thread_send_pending(&key));
        let (probe, pending) = mpsc::channel();
        root.refresh.wsl_checks.insert("Ubuntu".into(), ThreadJob(pending));
        assert!(!root.try_start_queue_send(&key).unwrap());
        assert_eq!(root.queue.threads[&key].items[0].id, item.id);
        assert!(!events.try_iter().any(|event| matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, .. })));
        probe.send(Ok(true)).unwrap();
        assert!(root.poll_agent_jobs());
        assert!(!root.refresh.waiting_for_wsl.contains_key(&key));
        assert!(root.refresh.queue_sending.contains_key(&key));
        wait_agent_jobs(&mut root);
        expect_prompt(&events);
        assert!(root.queue.list(&key).is_empty());
        assert!(!root.try_start_queue_send(&key).unwrap());
        assert!(!events.try_iter().any(|event| matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, .. })));
    }
}

#[test]
fn waiting_for_wsl_respects_hold_and_removal_and_never_retries_an_unknown_send() {
    use hisyocode_core::agent::AgentError;
    for action in ["queue.hold", "queue.remove", "unknown"] {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
        root.queue_selected = Some(item.id.clone());
        if action == "unknown" {
            let error = AgentError::SupervisorOutcomeUnknown { message: "wsl.exe timed out".into() };
            let failure = ResumeAttempt::from_result(Err(error), Some(&Location::Wsl { distro: "Ubuntu".into() }));
            root.finish_queue_delivery(item, Err(failure.err().unwrap()));
        } else {
            root.finish_queue_delivery(item, Ok(QueueDelivery::WaitingForWsl("Ubuntu".into())));
            let (probe, pending) = mpsc::channel();
            root.refresh.wsl_checks.insert("Ubuntu".into(), ThreadJob(pending));
            assert!(!root.try_start_queue_send(&key).unwrap());
            root.dispatch(action).unwrap();
            probe.send(Ok(true)).unwrap();
            assert!(root.poll_agent_jobs());
        }
        assert!(!root.refresh.waiting_for_wsl.contains_key(&key));
        if action == "queue.remove" {
            assert!(root.queue.list(&key).is_empty());
        } else {
            assert!(root.queue.threads[&key].held);
        }
        assert!(!root.try_start_queue_send(&key).unwrap());
        assert!(root.refresh.queue_sending.is_empty());
        assert!(events.try_recv().is_err());
    }
}

#[cfg(unix)]
#[gpui::test]
fn ignored_acp_cancel_restarts_the_process_and_flushes_the_queue(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::acp::{AcpAdapter, AcpProfile};
    use hisyocode_core::agent::RunStatus;

    let home = super::super::super::tests::temp_home("queue-acp-cancel");
    std::fs::create_dir_all(&home).unwrap();
    let provider = ProviderId("acp-test".into());
    let thread = ThreadId(THREAD.into());
    let mut row = super::super::super::test_session(THREAD, "queue", TurnStatus::Running);
    row.agent = AgentKind::Other(provider.0.clone());
    let key = ThreadKey::of(&row);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.live = LivePanel::without_refresh(Box::new(crate::live::LocalAgent::new(vec![
        Arc::new(AcpAdapter::new(AcpProfile {
            native_instructions: false,
            id: "acp-test", program: "env", steer: hisyocode_core::agent::acp::AcpSteer::None,
            resume_method: Some("session/load"), images: false, fork: false, rate_limits: false, fixed_args: Vec::new(),
            args: |params| vec![
                format!("MOCK_LOG={}", params.cwd.join("wire.jsonl").display()),
                "python3".into(), "-u".into(),
                concat!(env!("CARGO_MANIFEST_DIR"), "/../core/tests/fixtures/acp/mock-acp.py").into(),
            ],
        })),
    ])));
    let supervisor = root.live.supervisor_handle().unwrap();
    event_replay::persist_supervised(home.clone(), &supervisor);
    let (tx, events) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |record| { let _ = tx.send(record.event.clone()); }));
    supervisor.start_reserved(&provider, StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: home.clone(), additional_folders: Vec::new(), model: None, effort: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None,
        location: Location::Native,
    }, thread.clone()).unwrap();
    root.composer.set_draft("ignore cancel");
    root.schedule_local_send("ignore cancel".into(), Vec::new(), false, None).unwrap();
    expect_event(&events, |event| matches!(event, AgentEvent::Delta { .. }));
    root.live.refresh();
    root.queue.enqueue(key.clone(), "finish immediately", 1).unwrap();
    assert!(!root.try_start_queue_send(&key).unwrap());
    assert_eq!(root.refresh.queue_flush_skips[&key].1, "send_in_flight");
    root.dispatch("thread.interrupt").unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    while !root.thread_controls.is_empty() {
        root.finish_thread_controls();
        assert!(Instant::now() < deadline, "ACP interrupt did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
    expect_event(&events, |event| matches!(event, AgentEvent::TurnCompleted {
        outcome: TurnOutcome::Interrupted, ..
    }));
    expect_event(&events, |event| event == (AgentEvent::Status { status: RunStatus::Idle }));
    expect_event(&events, |event| matches!(event, AgentEvent::Started { native_session_id, .. }
        if native_session_id == "sess-1"));
    assert_eq!(supervisor.status(&thread), Some(SessionStatus::Idle));
    let replay = event_replay::replay(&home, &thread.0).unwrap();
    assert_eq!(replay.turns.last().unwrap().status, TurnStatus::Interrupted);
    root.list.set_detail(replay);
    root.live.refresh();
    assert!(root.progress_turn().is_none());
    assert_eq!(root.sidebar_row_status(&key), RowStatus::Completed);

    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.flush_queue_background(cx);
        assert!(root.refresh.queue_sending.contains_key(&key));
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
        assert!(!root.thread_send_pending(&key));
        assert!(root.last_error.is_none());
    });
    expect_event(&events, |event| matches!(event, AgentEvent::TurnCompleted {
        outcome: TurnOutcome::Completed, ..
    }));
    let wire: Vec<serde_json::Value> = std::fs::read_to_string(home.join("wire.jsonl")).unwrap()
        .lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let pids: Vec<_> = wire.iter().filter(|row| row["method"] == "initialize")
        .map(|row| row["mock_pid"].as_u64().unwrap() as u32).collect();
    assert_eq!(pids.len(), 2);
    assert_ne!(pids[0], pids[1]);
    assert!(!hisyocode_core::sys::pid_alive(pids[0]));
    assert!(wire.iter().any(|row| row["method"] == "session/cancel" && row["mock_pid"] == pids[0]));
    assert!(wire.iter().any(|row| row["method"] == "session/load"
        && row["mock_pid"] == pids[1] && row["params"]["sessionId"] == "sess-1"));
    let prompts: Vec<_> = wire.iter().filter(|row| row["method"] == "session/prompt")
        .map(|row| (row["mock_pid"].as_u64().unwrap() as u32,
            row["params"]["prompt"][0]["text"].as_str().unwrap())).collect();
    assert_eq!(prompts, [(pids[0], "ignore cancel"), (pids[1], "finish immediately")]);
    // Join the event pump before removing the history it persists.
    supervisor.forget(&thread).unwrap();
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn selecting_a_stopped_codex_thread_reconnects_with_its_saved_permission(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::PermissionMode;

    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("native-codex");
    script.provider_id = Some("codex".into());
    let live = LivePanel::fake(script);
    let supervisor = live.supervisor_handle().unwrap();
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    let thread = supervisor.start(&ProviderId("codex".into()), StartParams {
        project: None,
        cwd: home.path().to_owned(), location: Location::Native, additional_folders: Vec::new(),
        model: None, initial_prompt: Some("start".into()), resume_native_id: None,
        fork_from_native_id: None, permission_mode: PermissionMode::FullAccess,
        side_session: false, effort: None, account_profile: None, service_tier: None,
    }).unwrap();
    supervisor.forget(&thread).unwrap();

    // An external connector can reopen the thread in manual mode.
    let saved = event_replay::replay(home.path(), &thread.0).unwrap();
    let (params, seq) = event_replay::owned_start_params(
        home.path(), &thread, &saved, PermissionMode::Supervised, &Default::default(), true,
    ).unwrap();
    supervisor.resume_owned(&ProviderId("codex".into()), params, thread.clone(), seq).unwrap();
    let (events, stopped) = mpsc::channel();
    let target = thread.clone();
    let subscription = supervisor.subscribe(Arc::new(move |event| {
        if event.thread_id == target {
            let _ = events.send(event.event.clone());
        }
    }));
    let hibernated = supervisor.hibernate_idle(u64::MAX, 1, &[]).unwrap();
    assert_eq!(hibernated, [thread.clone()]);
    expect_event(&stopped, |event| matches!(event, AgentEvent::Exited { .. }));
    supervisor.unsubscribe(subscription);

    let mut root = RootView::new();
    root.live = live;
    root.refresh.home = Some(home.path().to_owned());
    root.sidebar.store = threads::MetaStore::load(home.path()).unwrap();
    root.list = session_list::load_owned(home.path(), None);
    root.list.select(0);
    let key = ThreadKey::for_runtime("codex", &thread.0);
    root.ops.hibernated.extend(hibernated.iter().map(|id| ThreadKey::for_runtime("codex", &id.0)));

    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.reconnect_selected_acp(cx);
        assert!(root.refresh.reconnecting.contains_key(&key));
        wait_agent_jobs(root);
        let supervisor = root.live.supervisor_handle().unwrap();
        let (_, params, _) = supervisor.start_meta(&thread).unwrap();
        assert_eq!(params.resume_native_id.as_deref(), Some("native-codex"));
        assert_eq!(params.permission_mode, PermissionMode::FullAccess);
    });
}

#[gpui::test]
fn queue_flush_sends_a_composer_draft_queued_during_reconnect(cx: &mut gpui::TestAppContext) {
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    let home = super::super::super::tests::temp_home("queue-reconnect");
    event_replay::persist(&home, &ThreadEvent {
        thread_id: ThreadId(THREAD.into()),
        seq: 1,
        at_ms: 1,
        event: AgentEvent::Started { native_session_id: "native-agy".into(), model: "fake".into() },
    }, Some(&MetaHint {
        agent: "agy".into(),
        cwd: Some(home.display().to_string()),
        ..Default::default()
    })).unwrap();
    root.refresh.home = Some(home.clone());
    root.list.reconnectable.insert(key.clone());
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.reconnect_selected_acp(cx);
        // Hold the real worker's result until the first flush has observed the reconnect.
        let (done, blocked) = mpsc::channel();
        let worker = root.refresh.reconnecting.insert(key.clone(), ThreadJob(blocked)).unwrap();
        root.composer.send_mode = "queue".into();
        root.composer.set_draft(MESSAGE);
        root.dispatch("composer.send").unwrap();
        root.flush_queue_background(cx);
        assert!(root.refresh.queue_sending.is_empty());
        assert_eq!(root.queue.list(&key)[0].text, MESSAGE);
        assert!(!root.queue.list(&key)[0].front);
        assert_eq!(root.refresh.queue_flush_skips[&key].1, "reconnecting");

        done.send(worker.0.recv_timeout(Duration::from_secs(3)).unwrap()).unwrap();
        wait_agent_jobs(root);
        assert!(!root.refresh.reconnecting.contains_key(&key));
        root.flush_queue_background(cx);
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
        assert!(!root.refresh.queue_flush_skips.contains_key(&key));
    });
    expect_prompt(&events);
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn failed_reconnect_releases_the_original_thread_after_switching(cx: &mut gpui::TestAppContext) {
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    let home = super::super::super::tests::temp_home("queue-reconnect-fail");
    std::fs::create_dir_all(&home).unwrap();
    root.refresh.home = Some(home.clone());
    root.list.reconnectable.insert(key.clone());
    root.list.sessions.push(super::super::super::test_session("other", "other", TurnStatus::Completed));
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.reconnect_selected_acp(cx);
        assert!(root.refresh.reconnecting.contains_key(&key));
        root.composer.send_mode = "queue".into();
        root.composer.set_draft(MESSAGE);
        root.dispatch("composer.send").unwrap();
        root.list.select(1);
        wait_agent_jobs(root);
        assert!(root.can_reconnect_acp(&key));
        assert!(root.last_error.is_none());

        resume(root);
        root.flush_queue_background(cx);
        wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
    });
    expect_prompt(&events);
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn reconnect_failure_sends_only_an_explicit_front_item_on_the_saved_thread(cx: &mut gpui::TestAppContext) {
    let _ = cx;
    for mode in ["queue", "now"] {
        let home = super::super::super::tests::temp_home("queue-reconnect-send-now");
        std::fs::create_dir_all(&home).unwrap();
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        event_replay::persist(&home, &ThreadEvent {
            thread_id: ThreadId(THREAD.into()),
            seq: 1,
            at_ms: 1,
            event: AgentEvent::Started { native_session_id: "native-agy".into(), model: "fake".into() },
        }, Some(&MetaHint {
            agent: "agy".into(),
            cwd: Some(home.display().to_string()),
            ..Default::default()
        })).unwrap();
        root.refresh.home = Some(home.clone());
        root.term_base = Some(home.clone());
        root.list.sessions.push(super::super::super::test_session("other", "other", TurnStatus::Completed));
        let (done, reconnecting) = mpsc::channel();
        root.refresh.reconnecting.insert(key.clone(), ThreadJob(reconnecting));
        root.composer.send_mode = mode.into();
        root.composer.set_draft(MESSAGE);
        root.dispatch("composer.send").unwrap();
        let item = root.queue.threads[&key].items[0].clone();
        assert_eq!(root.queue_send_plan(&item).unwrap().0.label(), "今すぐ送る");
        if mode == "queue" {
            assert!(!item.front);
            let (action, _) = root.queue_send_plan(&item).unwrap();
            root.dispatch_with_queue_action("queue.sendNow", Some(action)).unwrap();
            assert!(root.queue.threads[&key].items[0].front);
        } else {
            assert!(item.front);
        }
        root.list.select(1);
        done.send(Err("reconnect failed".into())).unwrap();
        assert!(root.poll_agent_jobs());
        assert_eq!(root.auto_resume_queue_head.get(&key), Some(&item.id));
        assert!(root.refresh.queue_sending.contains_key(&key));
        wait_agent_jobs(&mut root);
        expect_prompt(&events);
        assert!(root.queue.list(&key).is_empty());
        assert!(!root.auto_resume_queue_head.contains_key(&key));
        assert!(!events.try_iter().any(|event| matches!(event,
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == MESSAGE)));
        std::fs::remove_dir_all(home).unwrap();
    }
}

#[gpui::test]
fn held_reconnect_failure_sends_explicit_text_before_reserved_slash_item(cx: &mut gpui::TestAppContext) {
    let _ = cx;
    let home = super::super::super::tests::temp_home("queue-reconnect-held-mixed");
    std::fs::create_dir_all(&home).unwrap();
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    event_replay::persist(&home, &ThreadEvent {
        thread_id: ThreadId(THREAD.into()),
        seq: 1,
        at_ms: 1,
        event: AgentEvent::Started { native_session_id: "native-agy".into(), model: "fake".into() },
    }, Some(&MetaHint {
        agent: "agy".into(), cwd: Some(home.display().to_string()), ..Default::default()
    })).unwrap();
    root.refresh.home = Some(home.clone());
    root.term_base = Some(home.clone());
    let old_front = root.queue.enqueue(key.clone(), "old front", 1).unwrap();
    root.queue.send_next(&old_front.id).unwrap();
    root.queue.hold(&key);
    let reserved = root.queue.enqueue(key.clone(), "/compact", 2).unwrap();
    root.queue_send_now_item.insert(key.clone(), reserved.id.clone());
    root.list.sessions.push(super::super::super::test_session("other", "other", TurnStatus::Completed));
    let (done, reconnecting) = mpsc::channel();
    root.refresh.reconnecting.insert(key.clone(), ThreadJob(reconnecting));
    root.composer.send_mode = "now".into();
    root.composer.set_draft(MESSAGE);
    root.dispatch("composer.send").unwrap();
    let explicit = root.queue.threads[&key].items.iter().find(|item| item.text == MESSAGE).unwrap().clone();
    root.list.select(1);
    done.send(Err("reconnect failed".into())).unwrap();
    assert!(root.poll_agent_jobs());
    assert_eq!(root.auto_resume_queue_head.get(&key), Some(&explicit.id));
    wait_agent_jobs(&mut root);

    expect_prompt(&events);
    assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(),
        ["old front", "/compact"]);
    assert!(root.queue.threads[&key].held);
    assert_eq!(root.queue_send_now_item.get(&key), Some(&reserved.id));
    assert!(!root.auto_resume_queue_head.contains_key(&key));
    assert!(!events.try_iter().any(|event| matches!(event,
        AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "old front" || text == "/compact")));
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn held_reconnect_keeps_old_front_held_and_sends_new_explicit_fronts_in_order(cx: &mut gpui::TestAppContext) {
    let _ = cx;
    let (mut root, key, _) = queued_root(TurnStatus::Completed);
    let old = root.queue.enqueue(key.clone(), "old front", 1).unwrap();
    root.queue.send_next(&old.id).unwrap();
    root.queue.hold(&key);
    let (_done, reconnecting) = mpsc::channel();
    root.refresh.reconnecting.insert(key.clone(), ThreadJob(reconnecting));

    root.composer.send_mode = "now".into();
    for text in ["first explicit", "second explicit"] {
        root.composer.set_draft(text);
        root.dispatch("composer.send").unwrap();
    }
    let items = root.queue.list(&key);
    assert_eq!(items.iter().map(|item| item.text.as_str()).collect::<Vec<_>>(),
        ["old front", "first explicit", "second explicit"]);
    assert_eq!(root.next_queued_prompt(&key, ThreadState::Idle).unwrap().text, "first explicit");

    let first_id = items[1].id.clone();
    let second_id = items[2].id.clone();
    root.remove_queue_item(&first_id).unwrap();
    assert_eq!(root.next_queued_prompt(&key, ThreadState::Idle).unwrap().id, second_id);
    root.queue_hold(true).unwrap();
    assert!(root.next_queued_prompt(&key, ThreadState::Idle).is_none());
}

#[gpui::test]
fn reconnect_explicit_front_treats_a_path_leading_prompt_as_plain_text(cx: &mut gpui::TestAppContext) {
    let _ = cx;
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    let home = super::super::super::tests::temp_home("queue-reconnect-path-prompt");
    std::fs::create_dir_all(&home).unwrap();
    event_replay::persist(&home, &ThreadEvent {
        thread_id: ThreadId(THREAD.into()),
        seq: 1,
        at_ms: 1,
        event: AgentEvent::Started { native_session_id: "native-agy".into(), model: "fake".into() },
    }, Some(&MetaHint {
        agent: "agy".into(), cwd: Some(home.display().to_string()), ..Default::default()
    })).unwrap();
    root.refresh.home = Some(home.clone());
    root.term_base = Some(home.clone());
    root.list.sessions.push(super::super::super::test_session("other", "other", TurnStatus::Completed));
    let (done, reconnecting) = mpsc::channel();
    root.refresh.reconnecting.insert(key.clone(), ThreadJob(reconnecting));
    let prompt = "/home/foo を調べて";
    root.composer.send_mode = "now".into();
    root.composer.set_draft(prompt);
    root.dispatch("composer.send").unwrap();
    let item = root.queue.threads[&key].items[0].clone();
    assert!(parse_slash(&item.text).is_none());
    assert_eq!(root.queue_send_plan(&item).unwrap().0.label(), "今すぐ送る");

    root.list.select(1);
    done.send(Err("reconnect failed".into())).unwrap();
    assert!(root.poll_agent_jobs());
    wait_agent_jobs(&mut root);
    expect_event(&events, |event| matches!(event,
        AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == prompt));
    assert!(root.queue.list(&key).is_empty());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn unknown_local_steer_keeps_pending_until_late_history_confirms_it() {
    use hisyocode_core::agent::AgentError;
    use hisyocode_core::session::TurnItem;

    let mut row = super::super::super::test_session("uncertain-steer", "Steer", TurnStatus::Completed);
    let key = ThreadKey::of(&row);
    let mut root = RootView::with_sessions(vec![row.clone()]);
    root.list.select(0);
    let text = "follow-up sent";
    let pending = root.show_pending_prompt(&key, text, &[], false).unwrap();
    root.composer.set_draft("later input");

    assert!(root.finish_steer_error(key.clone(), Some(pending), PromptStash {
        draft: text.into(), attachments: Vec::new(),
    }, AgentError::SupervisorOutcomeUnknown { message: "timed out".into() }).is_ok());
    assert!(root.pending_prompts[&key][0].receipt_unconfirmed);
    assert_eq!(root.composer.draft, "later input");
    assert!(!root.failed_send_drafts.contains_key(&key));
    assert!(!root.thread_errors.contains_key(&key));

    row.turns.last_mut().unwrap().items.push(TurnItem::UserMessage { text: text.into() });
    let prompts = root.pending_prompts.get_mut(&key).unwrap();
    let mut rows = crate::session_list::transcript_rows(&row, hisyocode_core::ui_prefs::TranscriptDetail::Replies, None, None);
    crate::root::composer::pending_prompt::reconcile_prompts(&row, prompts, &mut rows, |_, _| {});
    assert!(prompts.is_empty());
    assert_eq!(rows.iter().filter(|row| matches!(row, crate::session_list::TranscriptRow::Pending(_))).count(), 0);
    let turn = row.turns.len() - 1;
    let item = row.turns[turn].items.len() - 1;
    assert!(rows.contains(&crate::session_list::TranscriptRow::Item(turn, item)));
}

#[test]
fn history_confirmed_unknown_steer_does_not_restore_or_clear_other_errors() {
    use hisyocode_core::agent::AgentError;
    use hisyocode_core::session::TurnItem;

    let mut row = super::super::super::test_session("confirmed-steer", "Steer", TurnStatus::Completed);
    let key = ThreadKey::of(&row);
    let mut root = RootView::with_sessions(vec![row.clone()]);
    root.list.select(0);
    let text = "already in history";
    let pending = root.show_pending_prompt(&key, text, &[], false).unwrap();
    let prompts = root.pending_prompts.get_mut(&key).unwrap();
    row.turns.last_mut().unwrap().items.push(TurnItem::UserMessage { text: text.into() });
    let mut rows = crate::session_list::transcript_rows(&row, hisyocode_core::ui_prefs::TranscriptDetail::Replies, None, None);
    crate::root::composer::pending_prompt::reconcile_prompts(&row, prompts, &mut rows, |_, _| {});
    assert!(prompts.is_empty());
    root.composer.set_draft("later input");
    root.thread_errors.insert(key.clone(), "unrelated error".into());

    assert!(root.finish_steer_error(key.clone(), Some(pending), PromptStash {
        draft: text.into(), attachments: Vec::new(),
    }, AgentError::SupervisorOutcomeUnknown { message: "late timeout".into() }).is_ok());
    assert_eq!(root.composer.draft, "later input");
    assert_eq!(root.thread_errors.get(&key).map(String::as_str), Some("unrelated error"));
    assert!(!root.failed_send_drafts.contains_key(&key));
}

#[test]
fn definite_local_steer_failures_keep_draft_recovery() {
    use hisyocode_core::agent::AgentError;

    for error in [
        AgentError::Rejected { message: "rejected".into() },
        AgentError::SupervisorUnavailable { message: "connection failed before dispatch".into() },
    ] {
        let row = super::super::super::test_session("failed-steer", "Steer", TurnStatus::Completed);
        let key = ThreadKey::of(&row);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        let text = "send this";
        let pending = root.show_pending_prompt(&key, text, &[], false).unwrap();
        root.composer.set_draft("later input");

        assert!(root.finish_steer_error(key.clone(), Some(pending), PromptStash {
            draft: text.into(), attachments: Vec::new(),
        }, error.clone()).is_err());
        assert!(root.pending_prompts.get(&key).is_none());
        assert_eq!(root.composer.draft, "send this\n\nlater input");
        assert!(!root.failed_send_drafts.contains_key(&key));
    }
}

#[test]
fn missing_worker_result_releases_composer_send_and_reconnect() {
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    resume(&root);

    let (send_done, send_result) = mpsc::channel();
    root.sending_threads.insert(key.clone(), ComposerSend {
        job: ThreadJob(send_result),
        draft: Some(PromptStash { draft: String::new(), attachments: Vec::new() }),
        pending: None, open_new: false, diff_prompt: None,
    });
    root.refresh.reconnecting.insert(key.clone(), ThreadJob::spawn("test-reconnect", || {
        panic!("reconnect worker panicked");
    }).unwrap());
    drop(send_done);

    wait_agent_jobs(&mut root);
    assert!(!root.thread_send_pending(&key));
    assert!(!root.refresh.reconnecting.contains_key(&key));
    assert_eq!(root.shown_error().map(String::as_str), Some("処理結果を受け取れません"));
    root.composer.set_draft(MESSAGE);
    root.dispatch("composer.send").unwrap();
    wait_agent_jobs(&mut root);
    assert!(root.queue.list(&key).is_empty());
    expect_prompt(&events);
}

#[test]
fn antigravity_composer_send_now_bypasses_cache_compaction() {
    for initial_mode in ["now", "queue"] {
        let mut row = super::super::super::test_session(THREAD, "cache compaction", TurnStatus::Completed);
        row.agent = AgentKind::Other("agy".into());
        row.context = Some(hisyocode_core::session::ContextWindow {
            used: 250_000, max: Some(400_000), auto_compact_threshold: None,
        });
        row.turns[0].completed_at = Some(1);
        row.turns[0].usage = Some(Default::default());
        let mut script = FakeScript::new("native-agy");
        script.provider_id = Some("agy".into());
        script.rules.push(FakeRule {
            text: "/compact".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "compact".into() }],
        });
        let mut root = RootView::with_sessions(vec![row]);
        root.live = LivePanel::fake(script);
        root.list.select(0);
        root.desktop_services = true;
        root.fill.prefs.cache_compact.antigravity_enabled = true;
        let key = root.selected_key().unwrap();
        root.queue.enqueue(key.clone(), "existing queue item", 1).unwrap();
        let supervisor = root.live.supervisor_handle().unwrap();
        let (tx, events) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
        let thread = resume(&root);

        root.composer.send_mode = initial_mode.into();
        root.composer.set_draft(MESSAGE);
        root.dispatch("composer.send").unwrap();
        if initial_mode == "queue" {
            expect_event(&events, |event| matches!(event, AgentEvent::TurnStarted { turn_id } if turn_id == "compact"));
            assert!(root.thread_send_pending(&key));
            root.list.selected_session_mut().unwrap().compacting_since = Some(1);

            root.composer.send_mode = "now".into();
            root.composer.set_draft("follow-up during compaction");
            root.dispatch("composer.send").unwrap();
            let (_, steer) = root.local_jobs.pop().unwrap();
            steer().unwrap()(&mut root).unwrap();
            expect_event(&events, |event| matches!(event,
                AgentEvent::Warning { message } if message == "follow-up during compaction"));
            assert!(root.thread_send_pending(&key));
            assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
            supervisor.interrupt(&thread).unwrap();
        }

        expect_prompt(&events);
        wait_agent_jobs(&mut root);
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["existing queue item"]);
    }
}

#[gpui::test]
fn composer_queues_click_and_enter_while_waiting_for_acceptance(cx: &mut gpui::TestAppContext) {
    let (mut root, key, _) = queued_root(TurnStatus::Running);
    let (send_done, send_result) = mpsc::channel();
    root.sending_threads.insert(key.clone(), ComposerSend {
        job: ThreadJob(send_result),
        draft: Some(PromptStash { draft: MESSAGE.into(), attachments: Vec::new() }),
        pending: None, open_new: false, diff_prompt: None,
    });
    root.composer.set_draft("次の依頼");
    let (view, cx) = cx.add_window_view(|window, cx| {
        root.focus_composer();
        root.ensure_focus(cx).focus(window);
        root
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let button = cx.debug_bounds("composer-send").unwrap();
    cx.simulate_click(button.center(), gpui::Modifiers::default());
    cx.simulate_keystrokes("enter ctrl-enter ctrl-shift-enter");
    view.update(cx, |root, cx| {
        assert!(root.thread_send_pending(&key));
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["次の依頼"]);
        assert!(!root.new_thread.open);
        assert!(root.last_error.is_none());
        send_done.send(Ok((super::super::super::AcceptedPrompt { text: MESSAGE.into(), at: Instant::now() }, None))).unwrap();
        assert!(root.poll_agent_jobs());
        assert!(!root.thread_send_pending(&key));
        cx.notify();
    });
    view.read_with(cx, |root, _| {
        assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["次の依頼"]);
    });
}

#[gpui::test]
fn codex_resume_keeps_followups_queued_until_a_turn_notification(cx: &mut gpui::TestAppContext) {
    let thread = "h-queued-codex";
    for queued in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let id = ThreadId(thread.into());
        event_replay::persist(home.path(), &ThreadEvent {
            thread_id: id.clone(), seq: 1, at_ms: 1,
            event: AgentEvent::Started { native_session_id: "native-codex".into(), model: "fake".into() },
        }, Some(&MetaHint {
            agent: "codex".into(), cwd: Some(home.path().display().to_string()), ..Default::default()
        })).unwrap();
        let mut script = FakeScript::new("native-codex");
        script.provider_id = Some("codex".into());
        // Only the RPC returns. No TurnStarted has reached the UI yet.
        script.rules.push(FakeRule { text: MESSAGE.into(), events: vec![] });
        let mut row = super::super::super::test_session(thread, "再開", TurnStatus::Completed);
        row.agent = AgentKind::Codex;
        let key = ThreadKey::of(&row);
        let mut root = RootView::with_sessions(vec![row]);
        root.live = LivePanel::fake(script);
        root.list.select(0);
        root.refresh.home = Some(home.path().to_owned());
        root.term_base = Some(home.path().to_owned());
        root.desktop_services = true;
        let view = cx.new(|cx| {
            crate::root::startup::start_agent_job_wakeup(&mut root, cx);
            root
        });
        view.update(cx, |root, cx| {
            if queued {
                root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
                assert!(root.try_start_queue_send(&key).unwrap());
            } else {
                root.composer.set_draft(MESSAGE);
                root.dispatch("composer.send").unwrap();
            }
            wait_agent_jobs(root);
            assert_eq!(root.live.supervisor_handle().unwrap().status(&id), Some(SessionStatus::Idle));
            assert!(root.queue.list(&key).is_empty());
            root.composer.send_mode = "now".into();
            root.composer.set_draft("追送");
            root.dispatch("composer.send").unwrap();
            root.flush_queue_background(cx);
            assert!(root.composer.draft.is_empty());
            assert!(root.queue.list(&key)[0].front);
            assert!(root.sending_threads.is_empty() && root.refresh.queue_sending.is_empty());
            // The previous completion can arrive after the next RPC has already returned.
            root.observe_codex_turn(Some((id.clone(), true)));
            root.flush_queue_background(cx);
            assert!(root.codex_turn_starting(&key));
            assert!(root.refresh.queue_sending.is_empty());
            assert_eq!(root.queue.list(&key).len(), 1);
            // A journal gap invalidates the outstanding notification.
            root.observe_codex_turn(None);
            assert!(!root.thread_send_pending(&key));
        });
    }
}

#[gpui::test]
fn composer_send_queues_while_an_existing_send_is_pending(cx: &mut gpui::TestAppContext) {
    let (mut root, key, _) = queued_root_with(TurnStatus::Running, true);
    resume(&root);
    let (release, blocked) = mpsc::channel();
    root.sending_threads.insert(key.clone(), ComposerSend {
        job: ThreadJob::spawn("composer.send.blocked", move || {
            blocked.recv().unwrap();
            Ok((super::super::super::AcceptedPrompt { text: MESSAGE.into(), at: Instant::now() }, None))
        }).unwrap(),
        draft: None,
        pending: None,
        open_new: false,
        diff_prompt: None,
    });

    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        root.composer.set_draft("次の依頼");
        root.dispatch("composer.send").unwrap();
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["次の依頼"]);
        assert!(root.queue.list(&key)[0].front, "すぐ送るの文は作業中でも送る");
        root.composer.send_mode = "queue".into();
        root.composer.set_draft("あとで");
        root.dispatch("composer.send").unwrap();
        let items = root.queue.list(&key);
        assert_eq!(items.iter().map(|item| (item.text.as_str(), item.front)).collect::<Vec<_>>(),
            [("次の依頼", true), ("あとで", false)]);
        root.flush_queue_background(cx);
        assert_eq!(root.refresh.queue_flush_skips.get(&key).map(|(_, reason)| *reason), Some("send_in_flight"));

        release.send(()).unwrap();
        wait_agent_jobs(root);
        root.flush_queue_background(cx);
        assert_ne!(root.refresh.queue_flush_skips.get(&key).map(|(_, reason)| *reason), Some("send_in_flight"));
    });
}

#[test]
fn queue_items_with_transcript_bubbles_are_marked_for_hiding() {
    let (mut root, key, _) = queued_root(TurnStatus::Completed);
    let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
    let (release, blocked) = mpsc::channel();
    root.refresh.queue_sending.insert(key.clone(), PendingQueueSend {
        item: item.clone(),
        job: ThreadJob::spawn("queue.transcript.blocked", move || {
            blocked.recv().unwrap();
            Ok(QueueDelivery::Sent(None))
        }).unwrap(),
        pending: Some(123),
    });
    assert!(root.refresh.queue_item_sending(&item.id));
    assert!(root.refresh.queue_item_shown_in_transcript(&item.id));
    assert!(!root.refresh.queue_item_shown_in_transcript("another-item"));
    release.send(()).unwrap();
}

#[test]
fn accepted_prompt_releases_send_before_turn_completion_and_skips_recent_duplicates() {
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    let thread = resume(&root);
    let supervisor = root.live.supervisor_handle().unwrap();
    root.focus_composer();
    root.composer.set_draft("working");
    root.handle_key("enter").unwrap();
    assert!(root.composer.draft.is_empty());
    assert!(root.pending_prompts.contains_key(&key));
    expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
    assert!(supervisor.status(&thread).is_some_and(queue_thread_busy));

    // Wait for the actual worker reply, but leave it for the next input event to apply.
    let send = root.sending_threads.get_mut(&key).unwrap();
    let accepted = send.job.0.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
    let (done, result) = mpsc::channel();
    done.send(Ok(accepted)).unwrap();
    send.job = ThreadJob(result);
    root.composer.set_draft(" working ");
    root.handle_key("enter").unwrap();
    assert!(!root.thread_send_pending(&key));
    assert!(supervisor.status(&thread).is_some_and(queue_thread_busy));
    assert!(root.queue.list(&key).is_empty());
    assert_eq!(root.composer.draft, " working ");

    root.composer.set_draft(MESSAGE);
    root.handle_key("enter").unwrap();
    assert_eq!(root.queue.list(&key)[0].text, MESSAGE);
    root.recent_sent_prompts.get_mut(&key).unwrap().at -= super::super::super::DUPLICATE_QUEUE_WINDOW;
    root.composer.set_draft("working");
    root.handle_key("enter").unwrap();
    assert_eq!(root.queue.list(&key)[1].text, "working");
}

#[test]
fn missing_queue_worker_result_preserves_the_item_and_allows_manual_resend() {
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    resume(&root);
    let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
    root.refresh.queue_sending.insert(key.clone(), PendingQueueSend {
        item: item.clone(),
        job: ThreadJob::spawn("test-queue", || panic!("queue worker panicked")).unwrap(),
        pending: None,
    });
    wait_agent_jobs(&mut root);
    assert!(!root.thread_send_pending(&key));
    assert!(root.queue.threads[&key].held);
    assert_eq!(root.queue.list(&key).as_slice(), std::slice::from_ref(&item));
    root.queue_selected = Some(item.id);
    root.dispatch("queue.sendNow").unwrap();
    wait_agent_jobs(&mut root);
    assert!(root.queue.list(&key).is_empty());
    expect_prompt(&events);
}

#[test]
fn send_errors_clear_jobs_and_preserve_the_draft_and_queue_item() {
    let (mut root, key, _) = queued_root(TurnStatus::Completed);
    let item = root.queue.enqueue(key.clone(), "/goal", 1).unwrap();
    assert!(root.try_start_queue_send(&key).is_err()); // No active provider for the slash command.
    assert!(!root.thread_send_pending(&key));
    assert_eq!(root.queue.list(&key).as_slice(), std::slice::from_ref(&item));

    resume(&root);
    root.composer.set_draft("/goal");
    root.dispatch("composer.send").unwrap();
    wait_agent_jobs(&mut root);
    assert!(root.shown_error().is_some());
    assert_eq!(root.composer.draft, "/goal");
    assert!(!root.thread_send_pending(&key));

    root.queue_selected = Some(item.id.clone());
    root.dispatch("queue.sendNow").unwrap();
    wait_agent_jobs(&mut root);
    assert!(root.shown_error().is_some());
    assert!(!root.thread_send_pending(&key));
    assert_eq!(root.queue.list(&key), [item]);
    assert!(root.queue.threads[&key].held);
}

#[gpui::test]
fn rejected_composer_prompt_removes_the_bubble_and_restores_the_draft(cx: &mut gpui::TestAppContext) {
    let (mut root, key, _) = queued_root(TurnStatus::Completed);
    resume(&root);
    // The fake live session rejects non-default turn options.
    root.turn_options.insert(key.clone(), TurnOptions { effort: Some("high".into()), ..Default::default() });
    let home = super::super::super::tests::temp_home("rejected-prompt");
    std::fs::create_dir_all(&home).unwrap();
    let attachment = home.join("prompt.txt");
    std::fs::write(&attachment, "draft attachment").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| root);
    view.update(cx, |root, cx| {
        root.composer.set_draft(MESSAGE);
        root.composer.attach(&attachment).unwrap();
        root.dispatch("composer.send").unwrap();
        assert!(root.composer.draft.is_empty());
        assert!(root.composer.attachments.is_empty());
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("pending-user-message").is_some());
    view.update(cx, |root, cx| {
        wait_agent_jobs(root);
        assert_eq!(root.composer.draft, MESSAGE);
        assert_eq!(root.composer.attachments[0].path, attachment);
        assert!(!root.pending_prompts.contains_key(&key));
        assert_eq!(root.shown_error().map(String::as_str), Some("この操作に未対応"));
        assert!(!root.poll_agent_jobs());
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("conversation-error-close").is_some());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn send_errors_stay_on_their_thread_until_a_send_succeeds() {
    let (mut root, key, _) = queued_root(TurnStatus::Completed);
    let other = super::super::super::test_session("h-other", "other", TurnStatus::Completed);
    let other_key = ThreadKey::of(&other);
    root.list.push(other);
    resume(&root);
    // The fake live session rejects non-default turn options.
    root.turn_options.insert(key.clone(), TurnOptions { effort: Some("high".into()), ..Default::default() });
    root.composer.set_draft(MESSAGE);
    root.dispatch("composer.send").unwrap();
    wait_agent_jobs(&mut root);
    assert_eq!(root.shown_error().map(String::as_str), Some("この操作に未対応"));
    assert!(root.last_error.is_none());

    root.select_key(&other_key);
    assert!(root.shown_error().is_none());
    root.select_key(&key);
    assert_eq!(root.shown_error().map(String::as_str), Some("この操作に未対応"));

    // A send that fails before reaching the agent belongs to the thread too.
    root.project_git.switching = true;
    root.composer.set_draft(MESSAGE);
    assert_eq!(root.dispatch("composer.send").unwrap_err(), "ブランチを切り替え中");
    assert_eq!(root.shown_error().map(String::as_str), Some("ブランチを切り替え中"));
    root.select_key(&other_key);
    assert!(root.shown_error().is_none());
    root.select_key(&key);
    root.project_git.switching = false;

    // A send that succeeds later clears the thread's earlier failure.
    root.turn_options.remove(&key);
    root.composer.set_draft(MESSAGE);
    root.dispatch("composer.send").unwrap();
    root.thread_errors.insert(key.clone(), "前の失敗".into());
    wait_agent_jobs(&mut root);
    assert!(root.shown_error().is_none());
    assert!(root.thread_errors.is_empty());
}

#[test]
fn switching_threads_dismisses_old_banners_and_ignores_background_announcements() {
    let (mut root, key, _) = queued_root(TurnStatus::Completed);
    let other = super::super::super::test_session("h-other", "other", TurnStatus::Completed);
    let other_key = ThreadKey::of(&other);
    root.list.push(other);
    root.last_error = Some("ファイルではありません".into());
    root.expanded_error = root.last_error.clone();
    root.fill.note("前の操作結果");
    root.fill.announce(hisyocode_core::desktop::announce::sent());

    root.select_key(&key);
    assert!(root.shown_error().is_some());
    assert!(root.fill.status.is_some());
    root.select_key(&other_key);
    assert!(root.shown_error().is_none());
    assert!(root.expanded_error.is_none());
    assert!(root.fill.status.is_none());
    assert!(root.fill.announcement.is_none());

    root.thread_failed(Some(key.clone()), "前のスレッドで失敗".into()).unwrap();
    assert!(root.shown_error().is_none());
    assert!(root.fill.announcement.is_none());
    root.select_key(&key);
    assert_eq!(root.shown_error().map(String::as_str), Some("前のスレッドで失敗"));
}

#[test]
fn closing_the_banner_dismisses_the_thread_error_first() {
    let (mut root, key, _) = queued_root(TurnStatus::Completed);
    root.last_error = Some("全体のエラー".into());
    root.thread_errors.insert(key.clone(), "スレッドのエラー".into());
    assert_eq!(root.shown_error().map(String::as_str), Some("スレッドのエラー"));
    root.dismiss_shown_error();
    assert_eq!(root.shown_error().map(String::as_str), Some("全体のエラー"));
    root.dismiss_shown_error();
    assert!(root.shown_error().is_none());
}

#[gpui::test]
fn thread_job_spawn_notifying_wakes_poll_immediately(cx: &mut gpui::TestAppContext) {
    let wakeup = Arc::new(super::super::super::terminal_worker::Wakeup::default());
    let waiter = wakeup.clone();
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_flag = finished.clone();
    let (release, gate) = mpsc::channel::<()>();
    let job = ThreadJob::spawn_notifying("test.wakeup", Some(wakeup), move || {
        let _ = gate.recv();
        Ok(42usize)
    }).unwrap();
    cx.spawn(async move |_| {
        assert!(waiter.wait().await);
        done_flag.store(true, std::sync::atomic::Ordering::Release);
    }).detach();
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !finished.load(std::sync::atomic::Ordering::Acquire) {
        cx.run_until_parked();
        assert!(Instant::now() < deadline, "wakeup did not fire");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(job.poll(), Some(Ok(42)));
}

#[test]
fn dedicated_queue_worker_saves_without_waiting_for_blocked_file_worker() {
    let home = tempfile::tempdir().unwrap();
    let mut root = RootView::new();
    root.start_state_writer(home.path().to_owned());
    let (entered, file_started) = mpsc::channel::<()>();
    let (release, file_gate) = mpsc::channel::<()>();
    root.save_state_file("test.stall", move || {
        let _ = entered.send(());
        let _ = file_gate.recv();
        Ok(())
    }).unwrap();
    file_started.recv_timeout(Duration::from_secs(2)).unwrap();

    let key = ThreadKey("codex/nonblock-queue".into());
    let started = Instant::now();
    let first = root.enqueue_queue_prompt(key.clone(), "first non-blocking", Vec::new(), 1).unwrap();
    assert!(started.elapsed() < Duration::from_millis(200));
    assert_eq!(root.queue.list(&key), [first]);

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if QueueStore::load(home.path()).unwrap().list(&key).len() == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "dedicated queue worker did not save while file worker was stalled");
        std::thread::sleep(Duration::from_millis(2));
    }

    root.enqueue_queue_prompt(key.clone(), "second non-blocking", Vec::new(), 2).unwrap();
    release.send(()).unwrap();
    drop(root);
    let saved = QueueStore::load(home.path()).unwrap();
    assert_eq!(saved.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), [
        "first non-blocking",
        "second non-blocking",
    ]);
}

#[test]
fn schedule_local_send_does_not_block_when_send_is_pending() {
    let (mut root, key, events) = queued_root(TurnStatus::Completed);
    resume(&root);
    let (release, gate) = mpsc::channel::<()>();
    root.sending_threads.insert(key.clone(), ComposerSend {
        job: ThreadJob::spawn("test.blocked.send", move || {
            let _ = gate.recv();
            Ok((super::super::super::AcceptedPrompt { text: "first".into(), at: Instant::now() }, None))
        }).unwrap(),
        draft: None,
        pending: None,
        open_new: false,
        diff_prompt: None,
    });
    assert!(root.thread_send_pending(&key));

    root.composer.set_draft(MESSAGE);
    root.schedule_local_send(MESSAGE.into(), Vec::new(), false, None).unwrap();
    assert!(root.composer.draft.is_empty());
    assert_eq!(root.queued_local_sends.get(&key).map(VecDeque::len), Some(1));
    assert!(root.pending_prompts.contains_key(&key));

    release.send(()).unwrap();
    wait_agent_jobs(&mut root);
    assert!(root.queued_local_sends.is_empty());
    assert!(!root.thread_send_pending(&key));
    expect_prompt(&events);
}

/// アカウントの切り替えで Claude が受け取らなかった文は、元の吹き出しと送信 ID のまま先に送り直す。
#[test]
fn undelivered_prompts_go_out_again_from_their_bubbles_before_waiting_sends() {
    let (mut root, key, events) = queued_root_with(TurnStatus::Completed, true);
    resume(&root);
    let bubble = root.show_pending_prompt(&key, "undelivered", &[], false);
    let send_id = root.track_pending_send(&key, bubble).unwrap();
    let waiting = root.show_pending_prompt(&key, MESSAGE, &[], false);
    root.queued_local_sends.entry(key.clone()).or_default().push_back(super::super::super::QueuedLocalSend {
        text: MESSAGE.into(), images: Vec::new(), open_new: false, diff_prompt: None, draft: None,
        pending: waiting, options: Default::default(), resend: false,
    });
    let sent = |text: &str, send_id: &str| hisyocode_core::agent::SentPrompt {
        text: text.into(), images: Vec::new(), send_id: Some(send_id.into()),
    };

    root.resend_undelivered(&key, vec![sent("undelivered", &send_id), sent("from another client", "elsewhere")]);
    assert_eq!(root.pending_prompts[&key].len(), 3, "only the prompt without a bubble gets a new one");
    wait_agent_jobs(&mut root);
    let users: Vec<_> = std::iter::from_fn(|| events.recv_timeout(Duration::from_secs(3)).ok())
        .filter_map(|event| match event {
            AgentEvent::Item { kind: ItemKind::UserMessage, text, item_id, .. } => Some((text, item_id)),
            _ => None,
        }).take(3).collect();
    assert_eq!(users.iter().map(|(text, _)| text.as_str()).collect::<Vec<_>>(), ["undelivered", "from another client", MESSAGE]);
    assert_eq!(users[0].1, format!("hisyocode-send:{send_id}"));
    // 送信元の吹き出しも、同じ送信 ID の記録で確定する。
    assert_eq!(users[1].1, "hisyocode-send:elsewhere");
}

#[test]
fn a_failed_resend_returns_every_prompt_in_order() {
    let (mut root, key, _events) = queued_root_with(TurnStatus::Completed, true);
    resume(&root);
    root.project_git.switching = true;
    root.composer.set_draft("書きかけ");
    let sent = |text: &str| hisyocode_core::agent::SentPrompt {
        text: text.into(), images: Vec::new(), send_id: Some(text.into()),
    };
    root.resend_undelivered(&key, vec![sent("一つ目"), sent("二つ目")]);
    assert_eq!(root.composer.draft, "一つ目\n\n二つ目\n\n書きかけ");
    assert!(root.queued_local_sends.is_empty() && !root.pending_prompts.contains_key(&key));

    // メニューから頼んだ圧縮は、入力欄に混ぜない。
    root.composer.set_draft("書きかけ");
    root.resend_undelivered(&key, vec![sent("/compact")]);
    assert_eq!(root.composer.draft, "書きかけ");
}

#[gpui::test]
fn composer_shows_clickable_stop_button_while_running_even_when_send_pending(cx: &mut gpui::TestAppContext) {
    let mut script = FakeScript::new("running-stop");
    script.provider_id = Some("codex".into());
    script.capabilities.interrupt = true;
    script.rules.push(FakeRule {
        text: "working".into(),
        events: vec![AgentEvent::TurnStarted { turn_id: "active-turn".into() }],
    });
    let mut live = LivePanel::fake(script);
    live.cwd = "/tmp/example".into();
    let thread = live.start().unwrap();
    let supervisor = live.supervisor_handle().unwrap();
    let (tx, events) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |record| { let _ = tx.send(record.event.clone()); }));
    supervisor.send(&thread, "working").unwrap();
    expect_event(&events, |event| matches!(event, AgentEvent::TurnStarted { .. }));
    live.refresh();

    let session = super::super::super::test_session(&thread.0, "Running stop", TurnStatus::Running);
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.live = live;
    root.list.select(0);
    let (release, gate) = mpsc::channel::<()>();
    root.sending_threads.insert(key.clone(), ComposerSend {
        job: ThreadJob::spawn("test.pending", move || {
            let _ = gate.recv();
            Ok((super::super::super::AcceptedPrompt { text: "sent".into(), at: Instant::now() }, None))
        }).unwrap(),
        draft: None,
        pending: None,
        open_new: false,
        diff_prompt: None,
    });

    let (view, cx) = cx.add_window_view(|_, _| root);
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("composer-send-pending").is_none());
    let button = cx.debug_bounds("composer-send").unwrap();
    cx.simulate_click(button.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        assert!(root.thread_controls.contains_key(&(thread.0.clone(), false)));
    });
    let _ = release.send(());
}
