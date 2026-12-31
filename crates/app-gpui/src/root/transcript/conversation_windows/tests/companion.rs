use super::*;

#[gpui::test]
fn companion_attachment_wait_keeps_the_original_question(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("answer.txt");
    std::fs::write(&path, "attachment").unwrap();
    let (mut remote, id, key) = remote_fixture();
    remote.panel.pending.push((id.clone(), question_request("shown", false)));
    let root = cx.new(|_| {
        let mut root = RootView::with_sessions(Vec::new());
        root.remotes.push(remote);
        root
    });
    for next_call in [false, true] {
        let pane = root.update(cx, |root, cx| {
            root.remotes[0].panel.pending[0].1 = question_request("shown", false);
            root.input_answers.clear();
            root.new_companion(key.clone(), false, cx)
        });
        pane.update(cx, |pane, cx| {
            pane.composer.set_draft("answer to the original question");
            pane.attach_dropped_paths(std::slice::from_ref(&path), cx);
            pane.dispatch("composer.send").unwrap();
            assert!(pane.companion.as_ref().unwrap().inputs.is_empty());
        });
        root.update(cx, |root, cx| {
            if next_call {
                root.remotes[0].panel.pending[0].1 = question_request("next", false);
            } else {
                root.input_answers.entry((key.clone(), "shown".into())).or_default()
                    .insert("first".into(), vec!["previous answer".into()]);
            }
            cx.notify();
        });
        cx.run_until_parked();
        pane.update(cx, |pane, cx| {
            assert_eq!(pane.composer.attachments.len(), 1);
            pane.persist_companion_input(cx);
        });
        cx.run_until_parked();
        assert_eq!(pane.read_with(cx, |pane, _| pane.last_error.clone()).as_deref(),
            Some("質問または承認の要求が変わりました"));
        root.read_with(cx, |root, _| assert!(root.local_jobs.is_empty()));
    }
}

#[gpui::test]
fn companion_question_send_button_waits_for_attachments_and_keeps_the_shown_question(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("answer.txt");
    std::fs::write(&path, "attachment").unwrap();
    let (mut remote, id, key) = remote_fixture();
    remote.panel.pending.push((id, question_request("shown", false)));
    let (view, cx) = cx.add_window_view(|_, cx| {
        let mut root = RootView::with_sessions(vec![session("local", "Local", TurnStatus::Completed)]);
        root.list.select(0);
        root.remotes.push(remote);
        root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
        root
    });
    cx.simulate_resize(size(px(1280.), px(800.)));
    draw(cx);
    let pane = view.read_with(cx, |root, _| root.conversations.split.clone().unwrap());
    let send = cx.debug_bounds("companion-send").unwrap().center();
    cx.simulate_mouse_down(send, MouseButton::Left, Modifiers::default());
    let finish_attachment = pane.update(cx, |pane, _| {
        pane.composer.set_draft("answer to the first question");
        pane.hold_test_attachment(Attachment::read(&path, false).unwrap())
    });
    cx.simulate_mouse_up(send, MouseButton::Left, Modifiers::default());
    view.update(cx, |root, _| {
        assert!(root.input_answers.is_empty());
        root.input_answers.entry((key, "shown".into())).or_default()
            .insert("first".into(), vec!["previous answer".into()]);
    });
    cx.run_until_parked();
    pane.update(cx, |pane, cx| {
        assert!(pane.composer.attachments.is_empty());
        finish_attachment(pane);
        assert_eq!(pane.composer.attachments.len(), 1);
        pane.persist_companion_input(cx);
    });
    cx.run_until_parked();
    pane.read_with(cx, |pane, _| {
        assert_eq!(pane.last_error.as_deref(), Some("質問または承認の要求が変わりました"));
        assert_eq!(pane.composer.draft, "answer to the first question");
    });
    view.read_with(cx, |root, _| assert!(root.local_jobs.is_empty()));
}

#[gpui::test]
fn main_remote_send_consumes_the_draft_before_a_detached_send(cx: &mut TestAppContext) {
    let (remote, _, key) = remote_fixture();
    let root = cx.new(|_| {
        let mut root = RootView::with_sessions(Vec::new());
        root.remotes.push(remote);
        root.select_key(&key);
        root.composer.set_draft("one shared draft");
        root
    });
    let pane = root.update(cx, |root, cx| root.new_companion(key.clone(), true, cx));
    root.update(cx, |root, _| {
        root.dispatch("composer.send").unwrap();
        assert_eq!(root.conversation_draft(&key), PromptStash::default());
    });
    pane.update(cx, |pane, cx| {
        assert_eq!(pane.composer.draft, "one shared draft");
        pane.submit_companion_input(ConversationInput::Send(None), cx);
    });
    cx.run_until_parked();
    root.update(cx, |root, _| {
        assert!(root.local_jobs.is_empty());
        assert_eq!(root.conversation_draft(&key), PromptStash::default());
        root.take_remote_job().unwrap()().unwrap()(root).unwrap();
        assert_eq!(root.conversation_draft(&key).draft, "one shared draft");

        root.remote_busy = false;
        root.dispatch("composer.send").unwrap();
        root.composer.set_draft("new input");
        root.take_remote_job().unwrap()().unwrap()(root).unwrap();
        assert_eq!(root.conversation_draft(&key).draft, "new input");
    });
}

#[gpui::test]
fn split_and_detached_slash_commands_run_on_the_first_enter(cx: &mut TestAppContext) {
    for (detached, command) in [
        (false, "/new"),
        (false, "/resume"),
        (true, "/new"),
        (true, "/resume"),
    ] {
        let target = session("right", "Right", TurnStatus::Completed);
        let key = ThreadKey::of(&target);
        let main = cx.add_window(|_, _| {
            let mut root = RootView::with_sessions(vec![
                session("left", "Left", TurnStatus::Completed),
                target,
            ]);
            root.list.select(0);
            root.request_conversation(
                if detached { "conversation.window" } else { "conversation.split" },
                Some(key.clone()),
            )
            .unwrap();
            root
        });
        let owner = main.root(cx).unwrap();
        let main_cx = VisualTestContext::from_window(*main, cx);
        main_cx.simulate_resize(size(px(1280.), px(800.)));
        draw(main_cx.into_mut());
        let (pane, mut pane_cx) = if detached {
            let handle = owner.read_with(cx, |root, _| root.conversations.detached[0].1);
            (handle.root(cx).unwrap(), VisualTestContext::from_window(*handle, cx))
        } else {
            let pane = owner.read_with(cx, |root, _| root.conversations.split.clone().unwrap());
            (pane, VisualTestContext::from_window(*main, cx))
        };
        let pane_cx = &mut pane_cx;
        draw(pane_cx);
        pane_cx.simulate_input(command);
        pane.update(pane_cx, |pane, cx| {
            assert_eq!(pane.composer.draft, command);
            assert!(!pane.completion_items().is_empty(), "{command}");
            pane.open_window_picker().unwrap();
            assert!(pane.window_picker_key("escape", cx));
        });
        pane_cx.simulate_keystrokes("enter");
        draw(pane_cx);
        owner.read_with(pane_cx, |root, _| {
            assert!(root.conversation_draft(&key).draft.is_empty(), "{command}");
            if command == "/new" {
                assert!(root.new_thread.open);
            } else {
                assert!(root.palette.open && root.palette.threads_only);
            }
        });
    }
}

#[gpui::test]
fn companion_new_slash_opens_fresh_view_and_preserves_main_draft(cx: &mut TestAppContext) {
    let a = ThreadKey("codex/left".into());
    let b = ThreadKey("codex/right".into());
    let root = cx.new(|_| RootView::with_sessions(vec![
        session("left", "Left", TurnStatus::Completed),
        session("right", "Right", TurnStatus::Completed),
    ]));
    let pane = root.update(cx, |root, cx| {
        root.select_key(&a);
        root.open_new_thread().unwrap();
        root.composer.set_draft("existing fresh draft");
        root.close_new_thread();
        root.composer.set_draft("main draft");
        root.change_conversation("conversation.split", Some(b.clone()), cx).unwrap();
        root.conversations.split.clone().unwrap()
    });
    pane.update(cx, |pane, cx| {
        pane.composer.set_draft("/new");
        pane.dispatch("composer.send").unwrap();
        pane.persist_companion_input(cx);
    });
    cx.run_until_parked();
    root.update(cx, |root, _| {
        assert!(root.new_thread.open);
        assert_eq!(root.composer.draft, "existing fresh draft");
        assert_eq!(root.conversation_draft(&b), PromptStash::default());
        root.close_new_thread();
        assert_eq!(root.displayed_key(), Some(a));
        assert_eq!(root.composer.draft, "main draft");
    });
}

#[gpui::test]
fn app_quit_flushes_unrendered_split_and_detached_drafts(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let [a, b, c] = ["main", "split", "detached"].map(|id| ThreadKey(format!("codex/{id}")));
    let main = cx.add_window(|_, cx| {
        let rows = ["main", "split", "detached"].map(|id| session(id, id, TurnStatus::Completed));
        let mut root = RootView::with_sessions(rows.to_vec());
        root.select_key(&a);
        root.start_draft_store(home.path());
        cx.on_app_quit(|root: &mut RootView, cx| {
            let drafts = root.flush_conversation_drafts(cx);
            async move { drop(drafts) }
        }).detach();
        root
    });
    main.update(cx, |root, window, cx| {
        root.conversations.main_window = Some(window.window_handle());
        root.change_conversation("conversation.split", Some(b.clone()), cx).unwrap();
        root.conversations.split.as_ref().unwrap().update(cx, |pane, _| {
            pane.composer.set_draft("unrendered split draft");
        });
        root.open_conversation_window(c.clone(), cx).unwrap();
        root.conversations.detached[0].1.update(cx, |pane, _, _| {
            pane.composer.set_draft("unrendered detached draft");
        }).unwrap();
    }).unwrap();
    cx.quit();
    let mut restored = RootView::with_sessions(Vec::new());
    restored.start_draft_store(home.path());
    assert_eq!(restored.conversation_draft(&b).draft, "unrendered split draft");
    assert_eq!(restored.conversation_draft(&c).draft, "unrendered detached draft");
}

#[gpui::test]
fn companion_remote_goal_consumes_and_restores_its_own_draft(cx: &mut TestAppContext) {
    let (origin, requests, server) = remote_rpc_fixture(vec![None, Some("goal rejected")]);
    let (mut remote, id, key) = remote_fixture_at(origin);
    let mut script = FakeScript::new("goal");
    script.provider_id = Some("codex".into());
    script.capabilities.goal_pause = true;
    remote.panel.providers = LivePanel::fake(script).providers.clone();
    let root = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![session("local", "Local", TurnStatus::Completed)]);
        root.list.select(0);
        root.remotes.push(remote);
        root.composer.set_draft("main draft");
        root
    });
    let pane = root.update(cx, |root, cx| {
        root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
        root.conversations.split.clone().unwrap()
    });
    for expected in ["", "/goal resume"] {
        pane.update(cx, |pane, cx| {
            pane.composer.set_draft("/goal resume");
            pane.dispatch("composer.send").unwrap();
            pane.persist_companion_input(cx);
        });
        cx.run_until_parked();
        root.update(cx, |root, cx| {
            assert_eq!(root.conversation_draft(&key), PromptStash::default());
            root.take_remote_job().unwrap()().unwrap()(root).unwrap();
            root.remote_busy = false;
            assert_eq!(root.composer.draft, "main draft");
            assert_eq!(root.conversation_draft(&key).draft, expected);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(pane.read_with(cx, |pane, _| pane.composer.draft.clone()), expected);
        let request = requests.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(request.method, "agent.resumeGoal");
        assert_eq!(request.body["threadId"], id.0);
    }
    server.join().unwrap();
}

#[gpui::test]
fn local_companion_goal_completion_clears_only_the_submitted_draft(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("local-goal");
    script.provider_id = Some("codex".into());
    script.capabilities.goal_pause = true;
    let mut live = LivePanel::fake(script);
    live.cwd = home.path().display().to_string();
    let id = live.start().unwrap();
    live.client().set_goal(&id, "finish the task").unwrap();
    let source = session(&id.0, "Goal", TurnStatus::Completed);
    let key = ThreadKey::of(&source);
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![session("local", "Main", TurnStatus::Completed), source]);
        root.list.select(0);
        root.live = live;
        root.desktop_services = true;
        root.composer.set_draft("main draft");
        root
    });
    let pane = view.update(cx, |root, cx| {
        root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
        root.conversations.split.clone().unwrap()
    });
    for changed in [false, true] {
        pane.update(cx, |pane, cx| {
            pane.composer.set_draft("/goal pause");
            pane.dispatch("composer.send").unwrap();
            pane.persist_companion_input(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert_eq!(root.conversation_draft(&key).draft, "/goal pause");
            let (command, job) = root.manual_jobs.pop_front().unwrap();
            assert_eq!(command, "thread.goalPause");
            if changed {
                root.save_conversation_draft(&key, PromptStash { draft: "new draft".into(), attachments: vec![] });
            }
            job().unwrap()(root).unwrap();
            assert_eq!(root.conversation_draft(&key).draft, if changed { "new draft" } else { "" });
            assert_eq!(root.composer.draft, "main draft");
            assert!(!root.thread_errors.contains_key(&key));
            cx.notify();
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.composer.draft, if changed { "new draft" } else { "" });
        });
    }
}

#[gpui::test]
fn companion_queue_actions_match_the_owners_running_thread(cx: &mut TestAppContext) {
    for (steer, label) in [(true, "作業中に送る"), (false, "中断して送る")] {
        let mut script = FakeScript::new("queue-capabilities");
        script.capabilities.steer = steer;
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "turn".into() }],
        });
        let mut live = LivePanel::fake(script);
        live.cwd = "/tmp".into();
        let id = live.start().unwrap();
        let supervisor = live.supervisor_handle().unwrap();
        let (events, received) = mpsc::channel();
        let subscription = supervisor.subscribe(Arc::new(move |event| {
            events.send(event.event.clone()).unwrap();
        }));
        supervisor.send(&id, "working").unwrap();
        while !matches!(received.recv_timeout(Duration::from_secs(3)).unwrap(), AgentEvent::TurnStarted { .. }) {}
        supervisor.unsubscribe(subscription);
        let row = session(&id.0, "Busy", TurnStatus::Running);
        let key = ThreadKey::of(&row);
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![row]);
            root.live = live;
            root.select_key(&key);
            root.queue.enqueue(key.clone(), "queued message", 1).unwrap();
            root
        });
        root.update(cx, |root, cx| {
            let item = &root.queue_items()[0];
            assert_eq!(root.queue_send_plan(item).unwrap().0.label(), label);
            for detached in [false, true] {
                let pane = root.new_companion(key.clone(), detached, cx);
                let pane = pane.read(cx);
                assert_eq!(pane.queue_send_plan(&pane.queue_items()[0]).unwrap().0.label(), label);
            }
        });
    }
}

#[gpui::test]
fn companion_syncs_send_when_ready_during_owner_reconnect(cx: &mut TestAppContext) {
    let row = session("reconnecting", "Reconnect", TurnStatus::Completed);
    let key = ThreadKey::of(&row);
    let root = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.desktop_services = true;
        root.queue.enqueue(key.clone(), "send after reconnect", 1).unwrap();
        let (_done, reconnecting) = std::sync::mpsc::channel();
        root.refresh.reconnecting.insert(key.clone(), crate::root::refresh::ThreadJob(reconnecting));
        root
    });
    root.update(cx, |root, cx| {
        assert_eq!(root.queue_send_plan(&root.queue_items()[0]).unwrap().0.label(), "今すぐ送る");
        let pane = root.new_companion(key.clone(), false, cx);
        let pane = pane.read(cx);
        assert_eq!(pane.queue_send_plan(&pane.queue_items()[0]).unwrap().0.label(), "今すぐ送る");
    });
}

#[gpui::test]
fn owned_update_refreshes_a_split_while_the_main_selection_stays_the_same(cx: &mut TestAppContext) {
    let main = session("main", "Main", TurnStatus::Completed);
    let mut secondary = session("secondary", "Secondary", TurnStatus::Completed);
    let main_key = ThreadKey::of(&main);
    let secondary_key = ThreadKey::of(&secondary);
    let root = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![main.clone(), secondary.clone()]);
        root.list.select(0);
        root.refresh.revision = 1;
        root.show_panel_tab(PanelTab::Diff);
        root
    });
    let pane = root.update(cx, |root, cx| {
        root.init_window_regions(cx);
        root.change_conversation("conversation.split", Some(secondary_key.clone()), cx).unwrap();
        root.conversations.split.clone().unwrap()
    });
    pane.read_with(cx, |pane, _| assert_eq!(pane.transcript_session(), Some(&secondary)));

    secondary.turns[0].items.push(TurnItem::AssistantMessage { text: "new reply".into() });
    root.update(cx, |root, cx| {
        root.apply_owned_list(
            SessionList::new(vec![main, secondary.clone()]),
            BTreeSet::from([secondary_key]),
            cx,
        );
    });
    cx.run_until_parked();
    root.read_with(cx, |root, _| assert_eq!(root.selected_key(), Some(main_key)));
    pane.read_with(cx, |pane, _| assert_eq!(pane.transcript_session(), Some(&secondary)));
}

#[gpui::test]
fn companions_refresh_provisional_desktop_history_without_a_file(cx: &mut TestAppContext) {
    let row = session("provisional", "Provisional", TurnStatus::Running);
    let key = ThreadKey::of(&row);
    let root = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![row.clone()]);
        root.desktop_services = true;
        root
    });
    let panes = root.update(cx, |root, cx| [false, true].map(|detached|
        root.new_companion(key.clone(), detached, cx)));
    let mut updated = row;
    updated.turns[0].items.push(TurnItem::AssistantMessage { text: "streamed".into() });
    for text in ["streamed", "streamed update"] {
        updated.turns[0].items[0] = TurnItem::AssistantMessage { text: text.into() };
        updated.updated_at = Some(1);
        root.update(cx, |root, cx| {
            assert!(root.list.upsert_provisional(&key, updated.clone()));
            assert!(root.owned_history_target(&updated).is_none());
            cx.notify();
        });
        cx.run_until_parked();
        for pane in &panes {
            pane.read_with(cx, |pane, _| {
                assert_eq!(pane.transcript_session(), Some(&updated));
                assert!(pane.companion_transcript_plan().is_some());
            });
        }
    }
}

#[gpui::test]
fn opening_and_editing_a_shared_draft_preserves_an_in_progress_queue_edit(
    cx: &mut TestAppContext,
) {
    let home = tempfile::tempdir().unwrap();
    let row = session("queued", "Queued", TurnStatus::Completed);
    let key = ThreadKey::of(&row);
    let root = cx.new(|_| RootView::with_sessions(vec![row]));
    root.update(cx, |root, cx| {
        root.select_key(&key);
        root.start_draft_store(home.path());
        root.composer.set_draft("normal draft");
        root.queue.enqueue(key.clone(), "queued item", 1).unwrap();
        root.queue_edit().unwrap();
        root.composer.set_draft("editing queued item");
        let detached = root.new_companion(key.clone(), true, cx);
        detached.update(cx, |pane, _| {
            assert_eq!(pane.composer.draft, "normal draft");
            pane.composer.set_draft("new normal draft");
        });
        root.save_unshared_pane_draft(&detached, cx);
        assert_eq!(root.composer.draft, "editing queued item");
        assert_eq!(root.queue_items()[0].text, "queued item");
        drop(root.take_draft_flush());
        assert!(
            std::fs::read_to_string(home.path().join(".hisyocode/drafts.json"))
                .unwrap()
                .contains("new normal draft")
        );
        root.cancel_queue_edit();
        assert_eq!(root.composer.draft, "new normal draft");
    });
}

#[gpui::test]
fn switched_companions_use_the_active_history_and_secret_question(cx: &mut TestAppContext) {
    use hisyocode_core::providers::provider_switch::{SwitchChain, SwitchSegment};
    let mut live = LivePanel::fake(FakeScript::new("switch"));
    live.cwd = "/tmp/example".into();
    let anchor_id = live.start().unwrap();
    let active_id = live.start().unwrap();
    let anchor = session(&anchor_id.0, "Anchor", TurnStatus::Completed);
    let mut active = session(&active_id.0, "New AI", TurnStatus::Completed);
    active.agent = hisyocode_core::session::AgentKind::Claude;
    active.turns[0].items.push(TurnItem::AssistantMessage {
        text: "active segment history".into(),
    });
    let key = ThreadKey::of(&anchor);
    let active_key = ThreadKey::of(&active);
    let root = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![anchor, active]);
        root.live = live;
        root
    });
    root.update(cx, |root, cx| {
        let panes = [root.new_companion(key.clone(), false, cx), root.new_companion(key.clone(), true, cx)];
        root.provider_switch.store.chains.insert(key.clone(), SwitchChain {
            anchor: key.clone(),
            segments: [(key.clone(), "codex"), (active_key, "claude")].map(|(key, provider)| SwitchSegment {
                key, provider: provider.into(), model: None, started_at: None,
            }).into(),
            pending: None,
        });
        root.live.pending.push((anchor_id, question_request("old", false)));
        root.live.pending.push((active_id.clone(), question_request("active", true)));
        for pane in panes {
            pane.update(cx, |pane, _| {
                pane.sync_conversation(root);
                assert_eq!(pane.displayed_key(), Some(key.clone()));
                assert!(pane.transcript_session().unwrap().turns.iter().flat_map(|turn| &turn.items)
                    .any(|item| matches!(item, TurnItem::AssistantMessage { text } if text == "active segment history")));
                assert_eq!(pane.local_approval_thread(), Some(active_id.clone()));
                assert_eq!(pane.conversation_approval_target().unwrap().call_id, "active");
                assert!(pane.composer_secret());
                pane.composer.set_draft("secret token");
                assert!(pane.unshared_conversation_draft().is_none());
                root.live.pending.retain(|(_, request)| request.id != "active");
                pane.sync_conversation(root);
                assert!(pane.composer.draft.is_empty());
                root.live.pending.push((active_id.clone(), question_request("active", true)));
            });
        }
        assert_eq!(root.conversation_draft(&key), PromptStash::default());
    });
}

#[gpui::test]
fn closing_main_closes_its_detached_window_and_flushes_the_unrendered_draft(
    cx: &mut TestAppContext,
) {
    let home = tempfile::tempdir().unwrap();
    let row = session("detached", "Detached", TurnStatus::Completed);
    let key = ThreadKey::of(&row);
    let main = cx.add_window(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.start_draft_store(home.path());
        root
    });
    main.update(cx, |root, window, cx| {
        root.conversations.main_window = Some(window.window_handle());
        root.open_conversation_window(key.clone(), cx).unwrap();
    })
    .unwrap();
    let popup = cx
        .windows()
        .into_iter()
        .find(|window| window != &*main)
        .unwrap();
    popup
        .downcast::<RootView>()
        .unwrap()
        .update(cx, |pane, _, _| {
            pane.composer.set_draft("unrendered draft");
        })
        .unwrap();
    main.update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert!(cx.windows().is_empty());
    let mut restored = RootView::with_sessions(Vec::new());
    restored.start_draft_store(home.path());
    assert_eq!(restored.conversation_draft(&key).draft, "unrendered draft");
}

#[gpui::test]
fn companion_remote_send_consumes_once_and_restores_only_a_failed_draft(
    cx: &mut TestAppContext,
) {
    let (remote, _, key) = remote_fixture();
    let (mut second, _, _) = remote_fixture();
    second.remote.id = "second".into();
    let other = second.key(&second.panel.threads[0].thread_id);
    let root = cx.new(|_| {
        let mut root = RootView::with_sessions(Vec::new());
        root.remotes = vec![remote, second];
        root
    });
    let (first, second) = root.update(cx, |root, cx| {
        (
            root.new_companion(key.clone(), false, cx),
            root.new_companion(other.clone(), true, cx),
        )
    });
    first.update(cx, |pane, cx| {
        pane.composer.set_draft("first remote draft");
        pane.submit_companion_input(ConversationInput::Send(None), cx);
        pane.submit_companion_input(ConversationInput::Send(None), cx);
    });
    second.update(cx, |pane, cx| {
        pane.composer.set_draft("second remote draft");
        pane.submit_companion_input(ConversationInput::Send(None), cx);
    });
    cx.run_until_parked();
    root.update(cx, |root, _| {
        let jobs = std::mem::take(&mut root.local_jobs);
        assert_eq!(jobs.len(), 2);
        assert_eq!(root.conversation_draft(&key), PromptStash::default());
        assert_eq!(root.conversation_draft(&other), PromptStash::default());
        let mut jobs = jobs.into_iter();
        (jobs.next().unwrap().1)().unwrap()(root).unwrap();
        assert_eq!(root.conversation_draft(&key).draft, "first remote draft");
        root.save_conversation_draft(
            &other,
            PromptStash {
                draft: "new draft".into(),
                attachments: vec![],
            },
        );
        (jobs.next().unwrap().1)().unwrap()(root).unwrap();
        assert_eq!(root.conversation_draft(&other).draft, "new draft");
    });
}

#[gpui::test]
fn failed_companion_remote_send_restores_text_attachments_and_reply(cx: &mut TestAppContext) {
    let (origin, requests, server) = remote_rpc_fixture(vec![Some("send rejected")]);
    let (remote, _, key) = remote_fixture_at(origin);
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("note.txt");
    std::fs::write(&path, "attachment").unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![session("local", "Main", TurnStatus::Completed)]);
        root.list.select(0);
        root.composer.set_draft("main draft");
        root.remotes.push(remote);
        root
    });
    let pane = view.update(cx, |root, cx| {
        root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
        root.conversations.split.clone().unwrap()
    });
    pane.update(cx, |pane, cx| {
        pane.composer.set_draft("remote reply");
        pane.composer.reply = Some("original excerpt".into());
        pane.composer.attach(&path).unwrap();
        pane.dispatch("composer.send").unwrap();
        pane.persist_companion_input(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert_eq!(root.conversation_draft(&key), PromptStash::default());
        let (_, job) = root.local_jobs.pop().unwrap();
        job().unwrap()(root).unwrap();
        assert_eq!(root.composer.draft, "main draft");
        assert!(root.composer.reply.is_none());
        cx.notify();
    });
    cx.run_until_parked();
    pane.read_with(cx, |pane, _| {
        assert_eq!(pane.composer.draft, "remote reply");
        assert_eq!(pane.composer.attachments[0].path, path);
        assert_eq!(pane.composer.reply.as_deref(), Some("original excerpt"));
    });
    assert_eq!(requests.recv_timeout(Duration::from_secs(3)).unwrap().method, "agent.sendPrompt");
    server.join().unwrap();
}

#[gpui::test]
fn side_slash_from_a_companion_never_sends_to_its_source_thread(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut live = LivePanel::fake(FakeScript::new("side"));
    live.cwd = dir.path().display().to_string();
    let id = live.start().unwrap();
    let row = session(&id.0, "Source", TurnStatus::Completed);
    let key = ThreadKey::of(&row);
    let root = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![row]);
        root.live = live;
        root.side.provider = Some(ProviderId("fake".into()));
        root
    });
    for detached in [false, true] {
        let pane = root.update(cx, |root, cx| root.new_companion(key.clone(), detached, cx));
        pane.update(cx, |pane, cx| {
            pane.composer.set_draft("/side companion question");
            pane.submit_companion_input(ConversationInput::Send(None), cx);
        });
        cx.run_until_parked();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let found = root.read_with(cx, |root, _| {
                let side = root.side.thread.as_ref().expect("side thread");
                root.live.events_since(side, 0).unwrap().events.iter().any(|event| {
                    format!("{event:?}").contains("companion question")
                })
            });
            if found {
                break;
            }
            assert!(Instant::now() < deadline, "companion event was not recorded");
            std::thread::sleep(Duration::from_millis(5));
        }
        root.read_with(cx, |root, _| {
            assert!(root.side.open);
            let side = root.side.thread.as_ref().expect("side thread");
            assert_ne!(side, &id);
            let side_events = root.live.events_since(side, 0).unwrap();
            assert!(format!("{:?}", side_events.events).contains("companion question"));
            let events = root.live.events_since(&id, 0).unwrap();
            assert!(!format!("{:?}", events.events).contains("/side companion question"));
        });
        assert!(pane.read_with(cx, |pane, _| pane.composer.draft.is_empty()));
    }
}

#[gpui::test]
fn collapsed_sidebar_focus_and_remote_removal_keep_the_split_consistent(
    cx: &mut TestAppContext,
) {
    let (remote, _, remote_key) = remote_fixture();
    let a = ThreadKey("codex/left".into());
    let b = ThreadKey("codex/right".into());
    let (view, cx) = cx.add_window_view(|_, cx| {
        let mut root = RootView::with_sessions(vec![
            session("left", "Left", TurnStatus::Completed),
            session("right", "Right", TurnStatus::Completed),
        ]);
        root.remotes.push(remote);
        root.select_key(&a);
        root.change_conversation("conversation.split", Some(b.clone()), cx)
            .unwrap();
        root
    });
    cx.simulate_resize(size(px(1280.), px(800.)));
    draw(cx);
    view.update(cx, |root, cx| {
        root.dispatch("sidebar.toggle").unwrap();
        cx.notify();
    });
    draw(cx);
    click(cx, "rail-codex/right");
    view.update(cx, |root, cx| {
        assert_eq!(root.displayed_key().as_ref(), Some(&a));
        assert_eq!(root.active_conversation_key().as_ref(), Some(&b));
        root.open_conversation_window(remote_key.clone(), cx)
            .unwrap();
        root.change_conversation("conversation.split", Some(remote_key.clone()), cx)
            .unwrap();
        root.set_remotes(Vec::new());
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.conversation_split_shown());
        assert!(root.conversations.split_key.is_none());
        assert_eq!(root.displayed_key().as_ref(), Some(&a));
    });
    assert_eq!(cx.windows().len(), 1);
}

#[gpui::test]
fn split_picker_searches_other_pcs_and_sidebar_offers_split_actions(cx: &mut TestAppContext) {
    let (remote, _, key) = remote_fixture();
    let a = ThreadKey("codex/left".into());
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root =
            RootView::with_sessions(vec![session("left", "Left", TurnStatus::Completed)]);
        root.remotes.push(remote);
        root.select_key(&a);
        root
    });
    cx.simulate_resize(size(px(1280.), px(800.)));
    draw(cx);
    click(cx, "header-conversation.split");
    view.update(cx, |root, cx| {
        assert!(root.palette.threads_only);
        root.palette.edit_query("other pc".into());
        root.refresh_palette_history(cx);
        cx.notify();
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(40));
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert!(root.palette.search_complete);
        assert_eq!(
            root.palette.selected_item().unwrap().thread_key.as_ref(),
            Some(&key)
        );
        root.dispatch("confirm").unwrap();
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("conversation-secondary").is_some());
    let row = cx.debug_bounds("thread-codex/left").unwrap().center();
    cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(row, MouseButton::Right, Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("conversation.swap").is_some());
    assert!(cx.debug_bounds("conversation.full").is_some());
    let full = cx.debug_bounds("conversation.full").unwrap();
    let menu = cx.debug_bounds("thread-menu").unwrap();
    assert!(menu.contains(&full.center()), "{menu:?} {full:?}");
    cx.simulate_mouse_move(full.center(), None, Modifiers::default());
    click(cx, "conversation.full");
    assert!(
        view.read_with(cx, |root, _| root.conversations.split.is_none()),
        "Full width action did not close the split"
    );
}

#[test]
fn language_translates_companion_queue_and_approval_controls() {
    let en = UiLanguage::En;
    for (ja, expected) in [
        ("キュー", "Queue"),
        ("反映", "Apply"),
        ("保留", "Pause"),
        ("再開", "Resume"),
        ("送信中", "Sending…"),
        ("コピー", "Copy"),
        ("編集", "Edit"),
        ("上へ", "Move up"),
        ("下へ", "Move down"),
        ("削除", "Delete"),
        ("今すぐ送る", "Send now"),
        ("送信を予約", "Queue message"),
        ("作業中に送る", "Send while working"),
        ("中断して送る", "Interrupt and send"),
        ("実行コマンド", "Command"),
        ("ファイル", "Files"),
        ("権限", "Permissions"),
        ("入力", "Input"),
        ("質問", "Question"),
        ("承認", "Approval"),
        ("スキップ", "Skip"),
        ("送信", "Send"),
    ] {
        assert_eq!(i18n::ui_label(en, ja), expected, "{ja}");
    }
    let mut pane = RootView::with_sessions(Vec::new());
    pane.fill.prefs.language = en;
    for (label, expected) in [
        (keys::approval_deny_label(), "Deny"),
        (keys::approval_allow_label(), "Allow once"),
        (keys::approval_always_label(), "Allow for this session"),
    ] {
        let actual = pane.localized_approval_button_label(&label);
        assert_eq!(split_button_shortcut(&actual).0, expected);
        assert_eq!(
            split_button_shortcut(&actual).1,
            split_button_shortcut(&label).1
        );
    }
    assert_eq!(i18n::queue_item_count(en, 1), "1 item");
    assert_eq!(i18n::queue_item_count(en, 2), "2 items");
    assert_eq!(i18n::queue_image_count(en, 2), "2 images");
    assert_eq!(i18n::approval_remaining(en, 2), "Approval · 2 more");
}

#[test]
fn language_translates_conversation_commands_and_tooltips() {
    let en = UiLanguage::En;
    for (id, label) in crate::palette::commands()
        .iter()
        .filter(|(id, _)| id.starts_with("conversation."))
    {
        assert_ne!(i18n::ui_label(en, label), *label, "{id}");
    }
    for label in [
        RETURN_LABEL,
        "横に並べて開く",
        "会話の幅を調整",
        "キューに追加",
    ] {
        assert_ne!(i18n::ui_label(en, label), label);
    }
    assert_eq!(
        i18n::format_error(en, "別ウィンドウを開けませんでした: test"),
        "Could not open a separate window: test"
    );
}

#[gpui::test]
fn remote_sends_allow_concurrent_threads_and_same_thread_followup_with_optimistic_pending(
    cx: &mut TestAppContext,
) {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn accept_http(listener: &TcpListener) -> (std::net::TcpStream, hisyocode_server::RpcRequest) {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    break stream;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "remote RPC did not arrive");
                    std::thread::yield_now();
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let request: hisyocode_server::RpcRequest = serde_json::from_slice(&body).unwrap();
        (stream, request)
    }

    let listener1 = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin1 = format!("http://{}", listener1.local_addr().unwrap());
    let (pc1_entered_tx, pc1_entered_rx) = mpsc::channel();
    let (pc1_release_tx, pc1_release_rx) = mpsc::channel();
    let (pc1_req_tx, pc1_req_rx) = mpsc::channel();
    let server1 = std::thread::spawn(move || {
        let mut gated = false;
        let mut send_prompts = 0usize;
        while send_prompts < 2 {
            let (mut stream, req) = accept_http(&listener1);
            let id = req.id.clone();
            if req.method == "agent.sendPrompt" {
                send_prompts += 1;
                pc1_req_tx.send(req).unwrap();
                if !gated {
                    gated = true;
                    pc1_entered_tx.send(()).unwrap();
                    pc1_release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }
            let resp = serde_json::json!({"id": id, "body": {}, "error": null}).to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}", resp.len()).unwrap();
            stream.flush().unwrap();
        }
    });

    let (origin2, pc2_req_rx, server2) = remote_rpc_fixture(vec![Some("送信エラー")]);

    let mut r1 = RemotePanel::new(Remote {
        id: "pc1".into(), name: "PC 1".into(), origin: origin1, token: "t1".into(), routes: Vec::new(),
    });
    r1.state = crate::remote::RemoteState::Connected;
    let id1 = ThreadId("t1".into());
    r1.panel.threads.push(ThreadInfo {
        thread_id: id1.clone(), parent: None, delegated: false, provider: ProviderId("codex".into()),
        account_profile: None, native_session_id: None, status: SessionStatus::Idle,
        pending_approvals_count: 0, started_at_ms: 0, location: Location::Native,
        supports_images: false, prompt_title: Some("Remote 1".into()), available_commands: None, sidebar: None,
        last_outcome: None,
    });
    let key1 = r1.key(&id1);
    r1.insert_test_session(id1.clone(), session(&key1.0, "Remote 1", TurnStatus::Completed));

    let mut r2 = RemotePanel::new(Remote {
        id: "pc2".into(), name: "PC 2".into(), origin: origin2, token: "t2".into(), routes: Vec::new(),
    });
    r2.state = crate::remote::RemoteState::Connected;
    let id2 = ThreadId("t2".into());
    r2.panel.threads.push(ThreadInfo {
        thread_id: id2.clone(), parent: None, delegated: false, provider: ProviderId("codex".into()),
        account_profile: None, native_session_id: None, status: SessionStatus::Idle,
        pending_approvals_count: 0, started_at_ms: 0, location: Location::Native,
        supports_images: false, prompt_title: Some("Remote 2".into()), available_commands: None, sidebar: None,
        last_outcome: None,
    });
    let key2 = r2.key(&id2);
    r2.insert_test_session(id2.clone(), session(&key2.0, "Remote 2", TurnStatus::Completed));

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.fill.prefs.thread_info.visible = false;
        root.remotes = vec![r1, r2];
        root.select_key(&key1);
        root
    });
    cx.simulate_resize(size(px(1200.), px(800.)));
    draw(cx);

    // 1. Send first message on remote 1; verify optimistic pending bubble & draft cleared.
    view.update(cx, |root, cx| {
        root.composer.set_draft("first-1");
        root.dispatch("composer.send").unwrap();
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.pending_prompts[&key1].len(), 1);
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("pending-user-message").is_some());
    pc1_entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let req1 = pc1_req_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(req1.body["parts"][0]["text"], "first-1");

    // 2. While first-1 is blocked on PC 1, send a follow-up to the SAME remote thread AND send to PC 2!
    view.update(cx, |root, _| {
        assert_eq!(root.pending_prompts[&key1].len(), 1);
        root.composer.set_draft("first-2");
        root.dispatch("composer.send").unwrap();
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.pending_prompts[&key1].len(), 2);

        root.select_key(&key2);
        root.composer.set_draft("second-1");
        root.dispatch("composer.send").unwrap();
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.pending_prompts[&key2].len(), 1);
    });
    cx.run_until_parked();
    let req2 = pc2_req_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(req2.body["parts"][0]["text"], "second-1");
    // first-2 must still wait for first-1 (per-thread FIFO).
    assert!(pc1_req_rx.try_recv().is_err());

    // PC 2 fails: removes its pending prompt and restores its conversation draft.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        cx.run_until_parked();
        let done = view.read_with(cx, |root, _| !root.pending_prompts.contains_key(&key2));
        if done {
            break;
        }
        assert!(Instant::now() < deadline, "pc2 failure did not clear pending prompt");
        std::thread::sleep(Duration::from_millis(2));
    }
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "second-1");
        assert!(root.thread_errors.contains_key(&key2));
    });

    // Release PC 1 so first-1 completes and first-2 dispatches automatically in FIFO order.
    pc1_release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let req1_followup = loop {
        cx.run_until_parked();
        match pc1_req_rx.try_recv() {
            Ok(req) => break req,
            Err(mpsc::TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "pc1 followup did not dispatch");
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("{error}"),
        }
    };
    assert_eq!(req1_followup.body["parts"][0]["text"], "first-2");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        cx.run_until_parked();
        let settled = view.read_with(cx, |root, _| !root.has_pending_remote_job() && root.remote_sending.is_empty());
        if settled {
            break;
        }
        assert!(Instant::now() < deadline, "pc1 followup did not settle");
        std::thread::sleep(Duration::from_millis(2));
    }
    view.read_with(cx, |root, _| {
        assert!(!root.thread_errors.contains_key(&key1));
    });
    server1.join().unwrap();
    server2.join().unwrap();
}
