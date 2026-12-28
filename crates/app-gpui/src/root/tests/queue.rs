use super::*;

#[test]
fn sending_while_reconnecting_holds_the_message_in_the_queue() {
    let mut root = RootView::with_sessions(vec![session("reconnect-send", "会話", TurnStatus::Completed)]);
    root.list.select(0);
    let key = ThreadKey::of(&root.list.sessions[0]);
    let (_done, result) = std::sync::mpsc::channel();
    root.refresh.reconnecting.insert(key.clone(), refresh::ThreadJob(result));
    root.composer.set_draft("はい");
    root.send_composer().unwrap();
    assert_eq!(root.composer.draft, "");
    let queued = root.queue.list(&key);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].text, "はい");
    assert!(root.last_error.is_none());
}

#[test]
fn remote_composer_queues_when_requested_and_keeps_immediate_send() {
    let mut root = RootView::with_sessions(Vec::new());
    root.set_remotes(vec![hisyocode_core::text::links::Remote {
        id: "mac".into(), name: "Mac".into(), origin: "http://127.0.0.1:1".into(),
        token: String::new(), routes: Vec::new(),
    }]);
    let thread = ThreadId("remote-running".into());
    root.remotes[0].panel.threads.push(hisyocode_core::agent::ThreadInfo {
        parent: None, delegated: false, thread_id: thread.clone(), provider: ProviderId("claude".into()),
        account_profile: None, native_session_id: None, status: SessionStatus::Running,
        pending_approvals_count: 0, started_at_ms: 1, location: Location::Native,
        supports_images: false, prompt_title: None, available_commands: None, sidebar: None,
        last_outcome: None,
    });
    root.select_remote("mac".into(), thread);
    root.composer.send_mode = "queue".into();
    root.composer.set_draft("続けて");
    root.send_remote(false).unwrap();
    assert_eq!(root.queue_items().len(), 1);
    assert_eq!(root.queue_items()[0].text, "続けて");
    assert!(root.composer.draft.is_empty());
    assert!(!root.has_pending_remote_job());

    root.composer.send_mode = "send".into();
    root.composer.set_draft("すぐ続けて");
    root.send_remote(false).unwrap();
    assert_eq!(root.queue_items().len(), 1);
    assert!(root.has_pending_remote_job());
}

#[test]
fn late_remote_send_preserves_the_new_selection_draft_and_attachments() {
    let mut root = RootView::with_sessions(vec![session("a", "A", TurnStatus::Completed), session("b", "B", TurnStatus::Completed)]);
    root.list.select(0);
    let sent_to = root.displayed_key();
    root.list.select(1);
    root.composer.set_draft("sent");
    root.finish_remote_composer(sent_to.clone(), "sent", &[], true).unwrap();
    assert_eq!(root.composer.draft, "sent");
    root.list.select(0);
    root.composer.attachments.push(Attachment { path: "later.png".into(), bytes: 1, is_dir: false });
    root.finish_remote_composer(sent_to, "sent", &[], true).unwrap();
    assert_eq!(root.composer.attachments.len(), 1);
    assert!(!root.new_thread.open);
}

#[gpui::test]
fn running_thread_composer_stays_at_the_bottom_while_editing(cx: &mut gpui::TestAppContext) {
    let (mut live, id) = start_waiting_child();
    let pending = std::mem::take(&mut live.pending);
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut row = session(&id.0, "Layout", TurnStatus::Running);
        row.agent = AgentKind::Other("agy".into());
        row.turns[0].items.push(TurnItem::AssistantMessage { text: "Transcript".into() });
        for index in 1..40 {
            let mut turn = row.turns[0].clone();
            turn.index = index;
            row.turns.push(turn);
        }
        let mut root = RootView::with_sessions(vec![row]);
        root.live = live;
        root.list.select(0);
        root.queue = QueueStore::default();
        root.queue.enqueue(root.queue_key().unwrap(), "queued follow-up", 1).unwrap();
        root.focus_composer();
        root.live.threads[0].available_commands = Some(vec![slash_command("zyx-skill", "独自手順")]);
        root
    });
    cx.simulate_resize(size(px(3456.), px(1408.)));
    let measure = |cx: &mut gpui::VisualTestContext, state| {
        let window_bottom = cx.update(|window, app| {
            crate::ui_diagnostics::draw_for_bounds(window, app);
            window.viewport_size().height
        });
        let composer = cx.debug_bounds("composer").unwrap();
        let detail = cx.debug_bounds("detail").unwrap();
        let queue = cx.debug_bounds("queue-panel").unwrap();
        let progress = cx.debug_bounds("turn-progress").unwrap();
        assert_eq!(
            composer.bottom(),
            window_bottom - crate::theme::SP_6,
            "{state}: window bottom={window_bottom:?}, detail={detail:?}, composer={composer:?}",
        );
        assert!(queue.bottom() <= progress.top() && progress.bottom() <= composer.top(), "{state}");
        (composer, detail)
    };

    let (empty, detail) = measure(cx, "empty");
    view.update(cx, |root, cx| {
        root.composer.set_draft("Antigra");
        cx.notify();
    });
    assert_eq!(measure(cx, "set draft"), (empty, detail));

    view.update(cx, |root, cx| {
        root.composer.set_draft("");
        cx.notify();
    });
    measure(cx, "reset");
    cx.simulate_keystrokes("shift-a");
    cx.simulate_input("ntigra");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "Antigra"));
    assert_eq!(measure(cx, "platform input"), (empty, detail));

    view.update(cx, |root, cx| {
        root.toggle_composer_menu(ComposerMenu::Actions);
        cx.notify();
    });
    assert_eq!(measure(cx, "actions menu"), (empty, detail));
    assert!(cx.debug_bounds("composer.sendAndNew").is_some());
    cx.simulate_keystrokes("escape");

    view.update(cx, |root, cx| {
        root.live.pending = pending;
        cx.notify();
    });
    let (with_dock, dock_detail) = measure(cx, "approval dock");
    assert_eq!(with_dock, empty);
    assert!(dock_detail.bottom() < detail.bottom());
    let dock = cx.debug_bounds("approval-dock").unwrap();
    assert!(dock_detail.bottom() <= dock.top() && dock.bottom() <= with_dock.top());

    view.update(cx, |root, cx| {
        root.suggestions = vec!["状況を確認".into()];
        cx.notify();
    });
    let suggestions_layout = measure(cx, "suggestions");
    assert!(cx.debug_bounds("prompt-suggestions").unwrap().bottom() <= dock_detail.bottom());
    view.update(cx, |root, cx| {
        root.composer.set_draft("/zyx");
        cx.notify();
    });
    let slash_layout = measure(cx, "slash completion");
    assert!(cx.debug_bounds("slash-item-0").unwrap().bottom() <= dock_detail.bottom());

    view.update(cx, |root, cx| {
        root.suggestions.clear();
        root.composer.set_draft("first line\nsecond line\nthird line\nfourth line\nfifth line");
        cx.notify();
    });
    let (multiline, multiline_detail) = measure(cx, "multiline");
    assert!(multiline.size.height > empty.size.height);
    assert!(multiline_detail.bottom() < dock_detail.bottom());
    cx.simulate_resize(size(px(720.), px(480.)));
    measure(cx, "multiline with approval at minimum window size");
    assert_eq!(suggestions_layout, (with_dock, dock_detail));
    assert_eq!(slash_layout, (with_dock, dock_detail));
}

#[gpui::test]
fn queue_row_edit_targets_its_item_and_escape_restores_draft(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let first = session("first", "First", TurnStatus::Running);
        let second = session("second", "Second", TurnStatus::Running);
        let mut root = RootView::with_sessions(vec![first, second]);
        root.list.select(0);
        let key = root.queue_key().unwrap();
        root.queue.enqueue(key.clone(), "first prompt", 0).unwrap();
        root.queue.enqueue(key, "second prompt", 0).unwrap();
        root.queue.enqueue(ThreadKey::of(&root.list.sessions[1]), "other thread", 0).unwrap();
        root.queue_selected = Some("q0".into());
        root.composer.set_draft("unsent draft");
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let row = cx.debug_bounds("queue-row-q1").unwrap().center();
    cx.simulate_mouse_move(row, None, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    let edit = cx.debug_bounds("queue.edit-q1").unwrap().center();
    cx.simulate_click(edit, gpui::Modifiers::default());
    cx.simulate_keystrokes("a enter");
    view.read_with(cx, |root, _| {
        let items = root.queue_items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "first prompt");
        assert_eq!(items[1].id, "q1");
        assert_eq!(items[1].text, "second prompta");
        assert_eq!(root.composer.draft, "unsent draft");
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let row = cx.debug_bounds("queue-row-q1").unwrap().center();
    cx.simulate_mouse_move(row, None, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    let edit = cx.debug_bounds("queue.edit-q1").unwrap().center();
    cx.simulate_click(edit, gpui::Modifiers::default());
    cx.simulate_keystrokes("b escape");
    view.read_with(cx, |root, _| {
        assert_eq!(root.queue_items()[1].text, "second prompta");
        assert_eq!(root.composer.draft, "unsent draft");
        assert_eq!(root.queue.list(&ThreadKey::of(&root.list.sessions[1]))[0].text, "other thread");
    });
}

#[test]
fn held_queue_send_now_uses_the_selected_item_and_preserves_other_queues() {
    let mut live = LivePanel::fake(hisyocode_core::agent::FakeScript::new("provider-native-id"));
    live.cwd = "/tmp/example".into();
    let thread = live.start().unwrap();
    let mut root = RootView::with_sessions(vec![session(&thread.0, "Selected", TurnStatus::Completed)]);
    root.live = live;
    root.list.select(0);
    let key = root.queue_key().unwrap();
    let other = ThreadKey("codex/other".into());
    let first = root.queue.enqueue(key.clone(), "leave queued", 1).unwrap();
    let chosen = root.queue.enqueue(key.clone(), "send this", 2).unwrap();
    let foreign = root.queue.enqueue(other.clone(), "other thread", 3).unwrap();
    root.queue.hold(&key);
    root.queue_selected = Some(chosen.id);
    root.dispatch("queue.sendNow").unwrap();
    assert!(root.queue_is_held());
    assert_eq!(root.queue_items(), [first]);
    assert_eq!(root.queue.list(&other), [foreign]);
}

#[test]
fn queue_writer_restores_items_and_hold_by_thread() {
    let home = temp_home("queue-writer");
    let sessions = vec![session("one", "One", TurnStatus::Running), session("two", "Two", TurnStatus::Running)];
    let mut root = RootView::with_sessions(sessions.clone());
    root.start_state_writer(home.clone());
    root.list.select(0);
    root.composer.set_draft("first");
    root.dispatch("composer.send").unwrap();
    root.dispatch("queue.hold").unwrap();
    root.list.select(1);
    root.composer.set_draft("second");
    root.dispatch("composer.send").unwrap();
    drop(root);

    let mut restored = RootView::with_sessions(sessions);
    restored.queue = QueueStore::load(&home).unwrap();
    for (index, (text, held)) in [("first", true), ("second", false)].into_iter().enumerate() {
        restored.list.select(index);
        assert_eq!(restored.queue_items()[0].text, text);
        assert_eq!(restored.queue_is_held(), held);
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn queue_send_now_on_reconnected_idle_thread_starts_send_without_a_refresh() {
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind, StartParams};
    use std::sync::{mpsc, Arc};

    let mut script = FakeScript::new("native-agy");
    script.provider_id = Some("agy".into());
    script.capabilities.steer = false;
    let mut root = RootView::new();
    root.live = LivePanel::fake(script);
    let supervisor = root.live.supervisor_handle().unwrap();
    let thread = ThreadId("h-queue-reconnected".into());
    supervisor.resume_owned(&ProviderId("agy".into()), StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: Some("native-agy".into()),
        fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native,
    }, thread.clone(), 0).unwrap();
    let (tx, rx) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |event| {
        if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
            let _ = tx.send(text.clone());
        }
    }));
    let mut row = session(&thread.0, "queue", TurnStatus::Completed);
    row.agent = AgentKind::Other("agy".into());
    root.list = SessionList::new(vec![row]);
    root.list.select(0);
    root.desktop_services = true;
    let item = root.queue.enqueue(root.selected_key().unwrap(), "send now", 1).unwrap();
    root.queue.send_now(&item.id).unwrap();
    root.queue_selected = Some(item.id);
    root.dispatch("queue.sendNow").unwrap();
    assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), "send now");
}

#[test]
fn queue_send_now_without_desktop_services_sends_mid_turn_without_interrupting() {
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, StartParams, TurnOutcome};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    let mut script = FakeScript::new("native-queue");
    script.capabilities = Capabilities { steer: false, mid_turn_prompt: true, ..Capabilities::all() };
    script.rules.push(FakeRule {
        text: "working".into(),
        events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
    });
    let mut root = RootView::new();
    root.live = LivePanel::fake(script);
    let supervisor = root.live.supervisor_handle().unwrap();
    let (tx, rx) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
    let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
        project: None,
        service_tier: None,
        side_session: false,
        account_profile: None,
        cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
        effort: None, location: Location::Native,
    }).unwrap();
    supervisor.send(&thread, "working").unwrap();
    while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
    root.live.refresh();
    root.list = SessionList::new(vec![session(&thread.0, "queue", TurnStatus::Running)]);
    root.list.select(0);
    let key = root.selected_key().unwrap();
    let first = root.queue.enqueue(key.clone(), "wait in queue", 1).unwrap();
    let selected = root.queue.enqueue(key.clone(), "change direction", 2).unwrap();
    root.queue_selected = Some(selected.id);
    root.dispatch("queue.sendNow").unwrap();
    loop {
        let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(!matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
        if matches!(&event, AgentEvent::Item { text, .. } if text == "change direction") { break; }
    }
    assert_eq!(root.queue.list(&key), [first]);
    assert!(root.queue_send_now_item.is_empty());
}

#[test]
fn queue_send_now_matches_the_displayed_action() {
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, SessionStatus, StartParams, TurnOutcome};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    for (can_steer, attach_image) in [(true, false), (false, false), (true, true)] {
        let mut script = FakeScript::new("native-queue");
        script.capabilities.steer = can_steer;
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
        });
        let mut root = RootView::new();
        root.live = LivePanel::fake(script);
        let supervisor = root.live.supervisor_handle().unwrap();
        let (tx, rx) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
        let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None,
            effort: None, location: Location::Native,
        }).unwrap();
        supervisor.send(&thread, "working").unwrap();
        while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
        root.live.refresh();
        root.list = SessionList::new(vec![session(&thread.0, "queue", TurnStatus::Running)]);
        root.list.select(0);
        let key = root.selected_key().unwrap();
        root.composer.send_mode = "steer".into();
        root.composer.set_draft("adjust the plan");
        root.dispatch("composer.send").unwrap();
        if can_steer {
            loop {
                let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
                if matches!(event, AgentEvent::Title { .. }) { continue; }
                assert_eq!(event, AgentEvent::Warning { message: "adjust the plan".into() });
                break;
            }
        } else {
            let queued = root.queue.list(&key);
            assert_eq!(queued[0].text, "adjust the plan");
            root.queue.remove(&queued[0].id).unwrap();
        }
        assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
        let first = root.queue.enqueue(key.clone(), "wait in queue", 1).unwrap();
        let images = if attach_image { vec!["queued.png".into()] } else { Vec::new() };
        let selected = root.queue.enqueue_prompt(key.clone(), "change direction", images, 2).unwrap();
        root.queue_selected = Some(selected.id.clone());
        let (action, _) = root.queue_send_plan(root.selected_queue_item().unwrap()).unwrap();
        assert_eq!(action.label(), if can_steer { "作業中に送る" } else { "中断して送る" });
        let result = root.dispatch_with_queue_action("queue.sendNow", Some(action));
        if attach_image {
            // FakeLive advertises steering but rejects a multipart steering prompt.
            assert_eq!(result.unwrap_err(), "この操作に未対応");
            assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
            assert!(root.queue_is_held());
            assert_eq!(root.queue.list(&key), [selected, first]);
            continue;
        }
        result.unwrap();

        let event = loop {
            let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            if !matches!(event, AgentEvent::Title { .. }) {
                break event;
            }
        };
        if can_steer {
            assert_eq!(event, AgentEvent::Warning {
                message: "change direction".into(),
            });
            assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
        } else {
            assert_eq!(event, AgentEvent::TurnCompleted {
                turn_id: "original".into(), outcome: TurnOutcome::Interrupted,
            });
            assert_eq!(root.queue.list(&key)[0].text, "change direction");
            root.live.refresh();
            root.flush_queue();
            assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
                AgentEvent::Item { text, .. } if text == "change direction"));
        }
        assert_eq!(root.queue.list(&key), [first]);
    }
}

#[test]
fn queue_interrupt_and_send_overrides_steer_and_mid_turn_actions() {
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, SessionStatus, StartParams, TurnOutcome};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    for (steer, mid_turn_prompt) in [(true, false), (false, true)] {
        let mut script = FakeScript::new("native-queue-interrupt");
        script.capabilities = Capabilities { steer, mid_turn_prompt, interrupt: true, ..Capabilities::all() };
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
        });
        script.rules.push(FakeRule {
            text: "after interrupt".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "after-interrupt".into() }],
        });
        let mut root = RootView::new();
        root.live = LivePanel::fake(script);
        root.desktop_services = true;
        let supervisor = root.live.supervisor_handle().unwrap();
        let (tx, rx) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
        let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
            project: None,
            side_session: false, account_profile: None,
            cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
            service_tier: None, effort: None, location: Location::Native,
        }).unwrap();
        supervisor.send(&thread, "working").unwrap();
        while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
        root.live.refresh();
        root.list = SessionList::new(vec![session(&thread.0, "queue", TurnStatus::Running)]);
        root.list.select(0);
        let key = root.selected_key().unwrap();
        let item = root.queue.enqueue(key.clone(), "after interrupt", 1).unwrap();
        root.queue_selected = Some(item.id.clone());
        assert!(root.queue_can_interrupt_send(root.selected_queue_item().unwrap()));
        root.dispatch("queue.interruptAndSend").unwrap();
        refresh::wait_agent_jobs(&mut root);
        assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted, ..
        }));
        assert_eq!(root.queue.list(&key)[0].text, "after interrupt");
        root.live.refresh();
        root.flush_queue();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::Item { text, .. }
            if text == "after interrupt"));
        while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
        assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
        assert!(root.queue.list(&key).is_empty());
    }
}

#[test]
fn just_do_restarts_codex_waiting_under_previous_permissions() {
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, TurnOutcome};
    use hisyocode_core::session::PermissionMode;

    let mut script = FakeScript::new("native-codex-approval");
    script.provider_id = Some("codex".into());
    script.rules.push(FakeRule {
        text: "working".into(),
        events: vec![
            AgentEvent::TurnStarted { turn_id: "original".into() },
            AgentEvent::Status { status: hisyocode_core::agent::RunStatus::WaitingApproval },
            AgentEvent::Approval { request: ApprovalRequest {
                id: "command".into(), turn_id: "original".into(), item_id: None,
                kind: ApprovalKind::Command { command: "pwd".into(), cwd: "/tmp".into() },
                detail: None, reason: None, diff: None,
            } },
        ],
    });
    let mut root = RootView::new();
    root.live = LivePanel::fake(script);
    let supervisor = root.live.supervisor_handle().unwrap();
    let (tx, rx) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
    let thread = supervisor.start(&ProviderId("codex".into()), StartParams {
        project: None, side_session: false, account_profile: None,
        cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
        permission_mode: PermissionMode::Supervised, initial_prompt: None,
        resume_native_id: None, fork_from_native_id: None, service_tier: None,
        effort: None, location: Location::Native,
    }).unwrap();
    supervisor.send(&thread, "working").unwrap();
    while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::Approval { .. }) {}
    root.live.refresh();
    let mut row = session(&thread.0, "Codex", TurnStatus::WaitingApproval);
    row.agent = AgentKind::Codex;
    root.list = SessionList::new(vec![row]);
    root.list.select(0);
    let key = root.selected_key().unwrap();
    root.save_thread_permission(key.clone(), PermissionMode::FullAccess);
    root.composer.set_draft("下書き");
    let edit = root.queue.enqueue(key.clone(), "後で送る", 1).unwrap();
    root.queue_selected = Some(edit.id.clone());
    root.queue_edit().unwrap();
    root.composer.set_draft("編集中の文");
    root.desktop_services = true;

    assert!(root.just_do_interrupts_for_permission());
    root.dispatch("composer.justDo").unwrap();
    root.dispatch("composer.justDo").unwrap();
    refresh::wait_agent_jobs(&mut root);

    assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnCompleted {
        outcome: TurnOutcome::Interrupted, ..
    }));
    assert_eq!(root.composer.draft, "編集中の文");
    assert_eq!(root.queue_editing.as_ref().unwrap().id, edit.id);
    assert_eq!(root.queue.list(&key).len(), 2);
    let next = root.next_queued_prompt(&key, ThreadState::Idle).unwrap();
    assert_eq!(next.text, JUST_DO_PROMPT);
    assert_eq!(root.thread_turn_options(&key).permission_mode, Some(PermissionMode::FullAccess));
}

#[test]
fn composer_now_steers_and_explicit_interrupt_overrides_provider_capabilities() {
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, SessionStatus, StartParams, TurnOutcome};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    for (steer, mid_turn_prompt, mode) in [
        (true, false, "now"),
        (false, false, "interrupt"),
        (true, false, "interrupt"),
        (false, true, "interrupt"),
    ] {
        let mut script = FakeScript::new("native-composer-send");
        script.capabilities = Capabilities { steer, mid_turn_prompt, interrupt: true, ..Capabilities::all() };
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
        });
        let mut root = RootView::new();
        root.live = LivePanel::fake(script);
        let supervisor = root.live.supervisor_handle().unwrap();
        let (tx, rx) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
        let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
            project: None,
            side_session: false, account_profile: None,
            cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
            service_tier: None, effort: None, location: Location::Native,
        }).unwrap();
        supervisor.send(&thread, "working").unwrap();
        while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
        root.live.refresh();
        root.list = SessionList::new(vec![session(&thread.0, "composer", TurnStatus::Running)]);
        root.list.select(0);
        root.composer.send_mode = mode.into();
        root.composer.set_draft("new direction");
        root.dispatch(if mode == "interrupt" { "composer.interruptAndSend" } else { "composer.send" }).unwrap();
        if steer && mode == "now" {
            assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::Warning {
                message: "new direction".into(),
            });
            assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
        } else {
            assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Interrupted, ..
            }));
            assert_eq!(root.composer.draft, "");
            root.live.refresh();
            root.flush_queue();
            assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::Item { text, .. }
                if text == "new direction"));
        }
    }

    for (steer, mid_turn_prompt, send_mode) in [(false, false, "steer"), (false, true, "now")] {
        let mut script = FakeScript::new("native-composer-capability-send");
        script.capabilities = Capabilities { steer, mid_turn_prompt, interrupt: true, ..Capabilities::all() };
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "original".into() }],
        });
        let mut root = RootView::new();
        root.live = LivePanel::fake(script);
        let supervisor = root.live.supervisor_handle().unwrap();
        let (tx, rx) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
        let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
            project: None,
            side_session: false, account_profile: None,
            cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
            service_tier: None, effort: None, location: Location::Native,
        }).unwrap();
        supervisor.send(&thread, "working").unwrap();
        while !matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
        root.live.refresh();
        root.list = SessionList::new(vec![session(&thread.0, "composer", TurnStatus::Running)]);
        root.list.select(0);
        root.composer.send_mode = send_mode.into();
        root.composer.set_draft("new direction");
        root.dispatch("composer.send").unwrap();
        if send_mode == "steer" {
            let key = root.selected_key().unwrap();
            assert_eq!(root.queue.list(&key).len(), 1);
            assert_eq!(root.queue.list(&key)[0].text, "new direction");
            assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
            assert!(rx.try_recv().is_err());
        } else {
            assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::Item { text, .. }
                if text == "new direction"));
        }
    }

    let mut root = RootView::new();
    root.live = LivePanel::fake(FakeScript::new("native-composer-idle"));
    let supervisor = root.live.supervisor_handle().unwrap();
    let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
        project: None,
        side_session: false, account_profile: None,
        cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
        service_tier: None, effort: None, location: Location::Native,
    }).unwrap();
    let (tx, rx) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
    root.live.refresh();
    root.list = SessionList::new(vec![session(&thread.0, "composer", TurnStatus::Completed)]);
    root.list.select(0);
    root.composer.set_draft("send while idle");
    root.dispatch("composer.interruptAndSend").unwrap();
    assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::Item { text, .. }
        if text == "send while idle"));
}

#[test]
fn composer_interrupt_and_send_respects_edit_new_thread_and_app_slash_routes() {
    let mut root = RootView::with_sessions(vec![session("queue-edit", "queue", TurnStatus::Completed)]);
    root.list.select(0);
    let key = root.selected_key().unwrap();
    let item = root.queue.enqueue(key, "before edit", 1).unwrap();
    root.queue_selected = Some(item.id.clone());
    root.queue_edit().unwrap();
    root.composer.set_draft("edited once");
    root.dispatch("composer.interruptAndSend").unwrap();
    assert_eq!(root.queue.list(&item.thread).len(), 1);
    assert_eq!(root.queue.list(&item.thread)[0].text, "edited once");
    assert!(root.queue_editing.is_none());

    root.composer.set_draft("/mcp");
    root.dispatch("composer.interruptAndSend").unwrap();
    assert_eq!(root.composer.draft, "");
    assert_eq!(root.queue.list(&item.thread).len(), 1);

    root.new_thread.open = true;
    root.fresh_starting = true;
    root.composer.set_draft("new thread prompt");
    root.dispatch("composer.interruptAndSend").unwrap();
    assert!(root.new_thread.open);
    assert_eq!(root.queue.list(&item.thread).len(), 1);
    assert_eq!(root.composer.draft, "new thread prompt");
}

#[test]
fn existing_send_waits_for_cache_compaction_and_sends_after_failure() {
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, ItemKind, SessionStatus, StartParams, TurnOutcome};
    use hisyocode_core::session::ContextWindow;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    for outcome in [TurnOutcome::Completed, TurnOutcome::Failed { message: "圧縮のテストエラー".into() }] {
        let mut script = FakeScript::new("native-cache");
        script.provider_id = Some("claude".into());
        script.rules.push(FakeRule {
            text: "/compact".into(),
            events: vec![
                AgentEvent::TurnStarted { turn_id: "compact".into() },
                AgentEvent::Item {
                    turn_id: "compact".into(), item_id: "compact-command".into(),
                    phase: hisyocode_core::agent::ItemPhase::Completed, kind: ItemKind::UserMessage,
                    text: "/compact".into(), exit_code: None, outcome: None,
                },
                AgentEvent::Approval { request: ApprovalRequest {
                    id: "compact-gate".into(), turn_id: "compact".into(),
                    item_id: None, kind: ApprovalKind::Other { summary: "hold compaction".into() }, detail: None, reason: None, diff: None,
                } },
                AgentEvent::TurnCompleted { turn_id: "compact".into(), outcome: outcome.clone() },
            ],
        });
        script.rules.push(FakeRule {
            text: "続きの質問".into(),
            events: vec![AgentEvent::TurnCompleted { turn_id: "send".into(), outcome: TurnOutcome::Completed }],
        });
        let mut root = RootView::with_sessions(Vec::new());
        root.live = LivePanel::fake(script);
        let supervisor = root.live.supervisor_handle().unwrap();
        let thread = supervisor.start(&ProviderId("claude".into()), StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None,
            effort: None, location: Location::Native,
        }).unwrap();
        let mut history = session(&thread.0, "cache", TurnStatus::Completed);
        history.agent = AgentKind::Claude;
        history.context = Some(ContextWindow { used: 250_000, max: None, auto_compact_threshold: None });
        history.turns[0].items.push(TurnItem::AssistantMessage { text: "前の応答".into() });
        history.turns[0].completed_at = Some(hisyocode_core::sys::now_ms() - 61 * 60_000);
        root.list = SessionList::new(vec![history]);
        root.list.select(0);
        root.live.refresh();
        root.desktop_services = true;
        root.composer.set_draft("続きの質問");
        let key = root.selected_key().unwrap();
        let (tx, rx) = mpsc::channel();
        let subscription = supervisor.subscribe(Arc::new(move |event| {
            if !matches!(&event.event, AgentEvent::Title { .. })
                && !matches!(&event.event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "/compact")
            {
                let _ = tx.send(event.event.clone());
            }
        }));
        root.send_composer_inner(false).unwrap();
        assert!(root.thread_send_pending(&key));
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::CacheCompactionStarted);
        assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            AgentEvent::TurnStarted { turn_id } if turn_id == "compact"));
        assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::Approval { .. }));
        assert!(root.is_selected_busy());
        assert!(matches!(supervisor.status(&thread), Some(SessionStatus::Running | SessionStatus::WaitingApproval)));
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "prompt sent during compaction");
        supervisor.approve(&thread, "compact-gate", ApprovalDecision::Accept).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            AgentEvent::TurnCompleted { turn_id: "compact".into(), outcome: outcome.clone() });
        assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "続きの質問"));
        refresh::wait_agent_jobs(&mut root);
        assert!(!root.thread_send_pending(&key));
        assert!(root.composer.draft.is_empty());
        assert!(root.fill.status.is_none());

        let events = supervisor.events_since(&thread, 0).unwrap().events;
        let transcript = hisyocode_core::event_replay::session_from_events(&thread.0, None, &events);
        let items = transcript.turns.iter().flat_map(|turn| &turn.items).collect::<Vec<_>>();
        assert!(!items.iter().any(|item| matches!(item, TurnItem::UserMessage { text } if text == "/compact")));
        assert_eq!(items.iter().filter(|item| matches!(item, TurnItem::Notice { text }
            if text == "送信前に圧縮")).count(), 1);
        assert_eq!(items.iter().filter(|item| matches!(item, TurnItem::Error { message, .. }
            if message == "圧縮のテストエラー")).count(), usize::from(matches!(outcome, TurnOutcome::Failed { .. })));
        supervisor.unsubscribe(subscription);
    }
}

#[test]
fn prompts_reach_claude_in_order_while_cache_compaction_runs() {
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, ItemKind, SessionStatus, StartParams};
    use hisyocode_core::session::ContextWindow;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    let mut script = FakeScript::new("native-cache");
    script.provider_id = Some("claude".into());
    script.capabilities = Capabilities { steer: false, mid_turn_prompt: true, ..Capabilities::all() };
    script.rules.push(FakeRule {
        text: "/compact".into(), events: vec![AgentEvent::TurnStarted { turn_id: "compact".into() }],
    });
    for text in ["1番目", "2番目", "3番目"] {
        script.rules.push(FakeRule { text: text.into(), events: Vec::new() });
    }
    let mut root = RootView::with_sessions(Vec::new());
    root.live = LivePanel::fake(script);
    let supervisor = root.live.supervisor_handle().unwrap();
    let thread = supervisor.start(&ProviderId("claude".into()), StartParams {
        project: None, side_session: false, account_profile: None,
        cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None,
        effort: None, location: Location::Native,
    }).unwrap();
    let mut history = session(&thread.0, "cache", TurnStatus::Completed);
    history.agent = AgentKind::Claude;
    history.context = Some(ContextWindow { used: 250_000, max: None, auto_compact_threshold: None });
    history.turns[0].items.push(TurnItem::AssistantMessage { text: "前の応答".into() });
    history.turns[0].completed_at = Some(hisyocode_core::sys::now_ms() - 61 * 60_000);
    root.list = SessionList::new(vec![history]);
    root.list.select(0);
    root.live.refresh();
    root.desktop_services = true;
    let key = root.selected_key().unwrap();
    let (tx, rx) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
    let expect_prompt = |expected: &str| loop {
        match rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } => { assert_eq!(text, expected); break; }
            AgentEvent::TurnCompleted { .. } => panic!("compaction ended before {expected}"),
            _ => {}
        }
    };

    root.composer.send_mode = "now".into();
    for text in ["1番目", "2番目"] {
        root.composer.set_draft(text);
        root.dispatch("composer.send").unwrap();
        refresh::wait_agent_jobs(&mut root);
        expect_prompt(text);
        assert!(root.queue.list(&key).is_empty());
        assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
    }

    root.composer.send_mode = "queue".into();
    root.composer.set_draft("3番目");
    root.dispatch("composer.send").unwrap();
    let item = root.queue.list(&key)[0].clone();
    assert_eq!(root.queue_send_plan(&item).unwrap().0.label(), "作業中に送る");
    root.dispatch("queue.sendNow").unwrap();
    refresh::wait_agent_jobs(&mut root);
    expect_prompt("3番目");
    assert!(root.queue.list(&key).is_empty());
}

#[test]
fn created_owned_thread_keeps_its_key_when_history_loads() {
    use hisyocode_core::agent::{FakeScript, location::Location};
    let mut root = RootView::with_sessions(vec![session("old", "old", TurnStatus::Completed)]);
    let mut script = FakeScript::new("native-9");
    script.provider_id = Some("codex".into());
    root.live = crate::live::LivePanel::fake(script);
    root.dispatch("thread.new").unwrap();
    root.new_thread.cwd = "/home/work".into();
    root.composer.set_draft("最初の質問");
    root.dispatch("composer.send").unwrap();
    let id = root.live.threads[0].thread_id.clone();
    let first_key = root.selected_key().unwrap();
    assert_eq!(root.list.selected_session().unwrap().id.0, id.0);
    assert!(root.visible_sidebar_keys().contains(&first_key));
    assert_eq!(root.local_approval_thread(), Some(id.clone()));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while root.live.threads[0].native_session_id.is_none() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
        root.live.refresh();
    }
    root.live.threads[0].location = Location::Wsl { distro: "Ubuntu".into() };
    root.refresh_provisional_owned();
    assert_eq!(root.list.selected_session().unwrap().title.as_deref(), Some("最初の質問"));

    let mut recorded = session(&id.0, "最初の質問", TurnStatus::Running);
    root.list = SessionList::new(vec![session("old", "old", TurnStatus::Completed), recorded.clone()]);
    root.reconcile_owned_list();
    root.select_key(&first_key);
    assert!(matches!(&root.pending_prompts[&first_key][0].item,
        TurnItem::UserMessage { text } if text == "最初の質問"));

    recorded.turns[0].items.push(TurnItem::UserMessage { text: "最初の質問".into() });
    root.list = SessionList::new(vec![session("old", "old", TurnStatus::Completed), recorded]);
    root.reconcile_owned_list();
    root.select_key(&first_key);
    assert_eq!(root.list.selected_session().unwrap().id.0, id.0);
    assert_eq!(root.list.sessions.len(), 2);
    assert!(root.provisional_owned.is_empty());
}
