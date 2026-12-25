use super::*;

pub(super) fn draw(cx: &mut VisualTestContext) {
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
}

pub(super) fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    draw(cx);
}

#[gpui::test]
fn split_layout_focus_swap_resize_and_restore(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![
            session("first", "First", TurnStatus::Completed),
            session("second", "Second", TurnStatus::Completed),
        ]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(1280.), px(800.)));
    draw(cx);
    let sidebar = cx.debug_bounds("thread-codex/first").unwrap();
    let composer = cx.debug_bounds("composer").unwrap();
    let second = ThreadKey("codex/second".into());
    let row = cx.debug_bounds("thread-codex/second").unwrap().center();
    cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(row, MouseButton::Right, Modifiers::default());
    draw(cx);
    click(cx, "conversation.split");
    let primary = cx.debug_bounds("conversation-primary").unwrap();
    let companion = cx.debug_bounds("conversation-secondary").unwrap();
    let divider = cx.debug_bounds("conversation-divider").unwrap();
    assert!(primary.right() <= divider.left() && divider.right() <= companion.left());
    assert_eq!(cx.debug_bounds("thread-codex/first"), Some(sidebar));
    assert!(view.read_with(cx, |root, _| root.conversations.companion_active));
    cx.simulate_keystrokes("f6");
    draw(cx);
    assert!(!view.read_with(cx, |root, _| root.conversations.companion_active));
    click(cx, "conversation-companion");
    assert!(view.read_with(cx, |root, _| root.conversations.companion_active));
    let start = divider.center();
    let end = point(start.x + px(100.), start.y);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    draw(cx);
    let expanded = cx.debug_bounds("conversation-primary").unwrap();
    assert!(expanded.size.width > primary.size.width + px(90.));
    view.update(cx, |root, cx| {
        root.dispatch("conversation.swap").unwrap();
        cx.notify();
    });
    draw(cx);
    assert!(
        cx.debug_bounds("conversation-secondary").unwrap().right()
            < cx.debug_bounds("conversation-primary").unwrap().left()
    );
    view.update(cx, |root, cx| {
        root.dispatch("conversation.full").unwrap();
        cx.notify();
    });
    draw(cx);
    assert_eq!(
        view.read_with(cx, |root, _| root.displayed_key()),
        Some(second)
    );
    assert!(view.read_with(cx, |root, _| root.conversations.split.is_none()));
    assert_eq!(cx.debug_bounds("composer"), Some(composer));
}

#[gpui::test]
fn split_and_detached_windows_send_and_approve_their_own_threads(cx: &mut TestAppContext) {
    let mut script = FakeScript::new("conversation");
    for (prompt, id) in [
        ("first prompt", "first-approval"),
        ("second prompt", "second-approval"),
        ("window prompt", "window-approval"),
    ] {
        script.rules.push(FakeRule {
            text: prompt.into(),
            events: vec![
                AgentEvent::Approval {
                    request: ApprovalRequest {
                        id: id.into(),
                        turn_id: "turn".into(),
                        item_id: None,
                        kind: ApprovalKind::Other { summary: id.into() },
                        detail: None,
                        reason: None,
                        diff: None,
                    },
                },
                AgentEvent::ApprovalResolved {
                    approval_id: id.into(),
                    decision: None,
                },
            ],
        });
    }
    let mut live = LivePanel::fake(script);
    live.cwd = "/tmp/example".into();
    let left = live.start().unwrap();
    let right = live.start().unwrap();
    let sessions = vec![
        session(&left.0, "Left", TurnStatus::Completed),
        session(&right.0, "Right", TurnStatus::Completed),
    ];
    let left_key = ThreadKey::of(&sessions[0]);
    let right_key = ThreadKey::of(&sessions[1]);
    let main = cx.add_window(|_, _| {
        let mut root = RootView::with_sessions(sessions);
        root.live = live;
        root.list.select(0);
        root
    });
    let view = main.root(cx).unwrap();
    let main_cx = VisualTestContext::from_window(*main, cx).into_mut();
    view.update(main_cx, |root, cx| {
        root.request_conversation("conversation.split", Some(right_key.clone()))
            .unwrap();
        cx.notify();
    });
    draw(main_cx);
    let companion =
        view.read_with(main_cx, |root, _| root.conversations.split.clone().unwrap());
    main_cx.simulate_input("second prompt");
    draw(main_cx);
    assert_eq!(
        companion.read_with(main_cx, |pane, _| pane.composer.draft.clone()),
        "second prompt"
    );
    click(main_cx, "companion-send");
    click(main_cx, "conversation-primary");
    main_cx.simulate_input("first prompt");
    draw(main_cx);
    assert_eq!(
        view.read_with(main_cx, |root, _| root.displayed_key()),
        Some(left_key)
    );
    click(main_cx, "composer-send");
    wait_for_approvals(
        &view,
        main_cx,
        &[(&left, "first-approval"), (&right, "second-approval")],
    );
    assert_eq!(
        companion.read_with(main_cx, |pane, _| pane
            .local_approvals()
            .next()
            .unwrap()
            .0
            .clone()),
        right
    );
    click(main_cx, "conversation-companion");
    main_cx.simulate_keystrokes("ctrl-k");
    view.update(main_cx, |root, cx| {
        assert!(root.palette.open);
        root.palette.items =
            crate::palette::collect_with("今回だけ許可", &[], 0, None, |_| None);
        assert_eq!(root.palette.selected_item().unwrap().id, "approval.allow");
        root.handle_key("enter").unwrap();
        cx.notify();
    });
    draw(main_cx);
    wait_for_approvals(&view, main_cx, &[(&left, "first-approval")]);
    view.update(main_cx, |root, cx| {
        root.dispatch("approval.allow").unwrap();
        cx.notify();
    });
    wait_for_approvals(&view, main_cx, &[]);
    view.update(main_cx, |root, cx| {
        root.request_conversation("conversation.window", Some(right_key.clone()))
            .unwrap();
        cx.notify();
    });
    draw(main_cx);
    let detached = cx
        .windows()
        .into_iter()
        .find(|window| window != &*main)
        .unwrap();
    let detached_view = detached.downcast::<RootView>().unwrap().root(cx).unwrap();
    let detached_cx = VisualTestContext::from_window(detached, cx).into_mut();
    draw(detached_cx);
    assert!(detached_cx.debug_bounds("conversation-companion").is_some());
    assert_eq!(
        detached_view.read_with(detached_cx, |pane, _| pane.displayed_key()),
        Some(right_key.clone())
    );
    view.update(main_cx, |root, cx| {
        root.list.sessions[1].turns[0]
            .items
            .push(TurnItem::AssistantMessage {
                text: "live update".into(),
            });
        cx.notify();
    });
    assert!(detached_view.read_with(detached_cx, |pane, _| {
        pane.transcript_session().unwrap().turns[0]
            .items
            .iter()
            .any(|item| matches!(item, TurnItem::AssistantMessage { text } if text == "live update"))
    }));
    detached_view.update(detached_cx, |pane, cx| {
        pane.composer.set_draft("window prompt");
        cx.notify();
    });
    draw(detached_cx);
    click(detached_cx, "companion-send");
    wait_for_approvals(&view, main_cx, &[(&right, "window-approval")]);
    draw(detached_cx);
    click(detached_cx, "approval-allow");
    wait_for_approvals(&view, main_cx, &[]);
    let back = detached_cx
        .debug_bounds("conversation-return")
        .unwrap()
        .center();
    detached_cx.simulate_click(back, Modifiers::default());
    draw(main_cx);
    assert!(cx.windows() == vec![*main]);
    assert_eq!(
        view.read_with(main_cx, |root, _| root.displayed_key()),
        Some(right_key)
    );
}

fn wait_for_approvals(
    root: &gpui::Entity<RootView>,
    cx: &mut VisualTestContext,
    expected: &[(&ThreadId, &str)],
) {
    let stop = Instant::now() + Duration::from_secs(3);
    loop {
        let matched = root.update(cx, |root, cx| {
            root.live.refresh();
            cx.notify();
            root.live.pending.len() == expected.len()
                && expected.iter().all(|(id, approval)| {
                    root.live
                        .pending
                        .iter()
                        .any(|(owner, request)| owner == *id && request.id == *approval)
                })
        });
        if matched {
            return;
        }
        assert!(
            Instant::now() < stop,
            "approvals did not match the selected conversations"
        );
        cx.run_until_parked();
        std::thread::yield_now();
    }
}

pub(super) fn remote_rpc_fixture(errors: Vec<Option<&'static str>>) -> (
    String, mpsc::Receiver<hisyocode_server::RpcRequest>, std::thread::JoinHandle<()>,
) {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (requests, received) = mpsc::channel();
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        for error in errors {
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
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line.trim_end().is_empty() {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let request: hisyocode_server::RpcRequest = serde_json::from_slice(&body).unwrap();
            let response = serde_json::json!({"id": request.id, "body": {}, "error": error}).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
            requests.send(request).unwrap();
        }
    });
    (origin, received, server)
}

#[gpui::test]
fn split_remote_question_interrupt_and_queue_use_the_remote_thread(cx: &mut TestAppContext) {
    use hisyocode_core::agent::{InputOption, InputQuestion};
    let (origin, received, server) = remote_rpc_fixture(vec![None; 3]);
    let remote_id = ThreadId("remote-conversation".into());
    let target = ThreadKey("@test:remote-conversation".into());
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root =
            RootView::with_sessions(vec![session("local", "Local", TurnStatus::Completed)]);
        root.list.select(0);
        let mut remote = RemotePanel::new(Remote {
            id: "test".into(),
            name: "PC".into(),
            origin,
            token: "test".into(),
            routes: Vec::new(),
        });
        remote.state = crate::remote::RemoteState::Connected;
        remote.panel.threads.push(ThreadInfo {
            thread_id: remote_id.clone(),
            parent: None,
            delegated: false,
            provider: ProviderId("claude".into()),
            account_profile: None,
            native_session_id: None,
            status: SessionStatus::WaitingApproval,
            pending_approvals_count: 1,
            started_at_ms: 0,
            location: Location::Native,
            supports_images: false,
            prompt_title: Some("Remote".into()),
            available_commands: None,
            sidebar: None,
            last_outcome: None,
        });
        remote.panel.pending.push((
            remote_id.clone(),
            ApprovalRequest {
                id: "remote-question".into(),
                turn_id: "turn".into(),
                item_id: None,
                kind: ApprovalKind::UserInput {
                    prompt: "Pick one".into(),
                    questions: vec![InputQuestion {
                        id: "answer".into(),
                        header: "Choice".into(),
                        question: "Pick one".into(),
                        options: vec![InputOption {
                            label: "Yes".into(),
                            description: "Confirm".into(),
                        }],
                        is_secret: false,
                        is_other: false,
                        multi_select: false,
                    }],
                },
                reason: None,
                diff: None,
                detail: None,
            },
        ));
        root.remotes.push(remote);
        root.request_conversation("conversation.split", Some(target.clone()))
            .unwrap();
        root
    });
    draw(cx);
    click(cx, "question-option-0");
    view.update(cx, |root, cx| {
        assert_eq!(root.local_jobs.len(), 1);
        root.drive_local_jobs(cx);
    });
    cx.run_until_parked();
    let answer = received.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(answer.method, "agent.answerInput");
    assert_eq!(answer.body["threadId"], remote_id.0);
    assert_eq!(answer.body["answers"]["answer"], serde_json::json!(["Yes"]));
    cx.run_until_parked();
    click(cx, "companion-interrupt");
    let interrupt = received.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(interrupt.method, "agent.interrupt");
    assert_eq!(interrupt.body["threadId"], remote_id.0);
    let pane = view.update(cx, |root, cx| {
        root.remotes[0].panel.pending.clear();
        root.remotes[0].panel.threads[0].status = SessionStatus::Idle;
        cx.notify();
        root.conversations.split.clone().unwrap()
    });
    pane.update(cx, |pane, cx| {
        pane.composer.set_draft("remote queued prompt");
        cx.notify();
    });
    draw(cx);
    click(cx, "companion-enqueue");
    view.update(cx, |root, _| {
        assert_eq!(root.displayed_key(), Some(ThreadKey("codex/local".into())));
        assert_eq!(
            root.queue.threads[&target].items[0].text,
            "remote queued prompt"
        );
        assert!(root.flush_remote_child_queue());
    });
    let send = received.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(send.method, "agent.sendPrompt");
    assert_eq!(send.body["threadId"], remote_id.0);
    assert_eq!(send.body["parts"][0]["text"], "remote queued prompt");
    server.join().unwrap();
}

fn palette_command(root: &mut RootView, command: &str) {
    root.palette.items = crate::palette::collect_with(command, &[], 0, None, |_| None);
    assert_eq!(root.palette.selected_item().unwrap().id, command);
    root.dispatch("confirm").unwrap();
}

#[gpui::test]
fn palette_uses_the_conversation_focused_at_open_for_send_and_delete(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("palette");
    for (text, id) in [("keep left", "left-send"), ("send right", "right-send")] {
        script.rules.push(FakeRule {
            text: text.into(),
            events: vec![AgentEvent::Approval {
                request: question_request(id, false),
            }],
        });
    }
    let mut live = LivePanel::fake(script);
    live.cwd = dir.path().display().to_string();
    let left = live.start().unwrap();
    let right = live.start().unwrap();
    let rows = [
        session(&left.0, "Left", TurnStatus::Completed),
        session(&right.0, "Right", TurnStatus::Completed),
    ];
    let [a, b] = rows.each_ref().map(ThreadKey::of);
    let (view, cx) = cx.add_window_view(|_, cx| {
        let mut root = RootView::with_sessions(rows.to_vec());
        root.live = live;
        root.select_key(&a);
        root.composer.set_draft("keep left");
        root.change_conversation("conversation.split", Some(b.clone()), cx)
            .unwrap();
        root
    });
    draw(cx);
    view.update(cx, |root, cx| {
        let pane = root.conversations.split.clone().unwrap();
        pane.update(cx, |pane, _| pane.composer.set_draft("send right"));
        root.dispatch("palette.open").unwrap();
        assert_eq!(root.palette.conversation.as_ref(), Some(&b));
        root.conversations.companion_active = false;
        palette_command(root, "composer.sendAndNew");
        let action = root.conversations.palette_input.take().unwrap();
        root.apply_palette_conversation(action, cx).unwrap();
        assert_eq!(root.conversation_draft(&a).draft, "keep left");
        assert!(root.new_thread.open);
    });
    wait_for_approvals(&view, cx, &[(&right, "right-send")]);
    view.update(cx, |root, cx| {
        assert!(
            !root
                .live
                .events_since(&left, 0)
                .unwrap()
                .events
                .iter()
                .any(|event| matches!(
                    event.event,
                    AgentEvent::Item {
                        kind: hisyocode_core::agent::ItemKind::UserMessage,
                        ..
                    }
                ))
        );
        root.close_new_thread();
        root.close_conversation_split();
        root.select_key(&a);
        root.change_conversation("conversation.split", Some(b.clone()), cx)
            .unwrap();
        root.dispatch("palette.open").unwrap();
        palette_command(root, "thread.rename");
        root.palette.edit_query("Renamed right".into());
        root.conversations.companion_active = false;
        root.dispatch("confirm").unwrap();
        let action = root.conversations.palette_input.take().unwrap();
        root.apply_palette_conversation(action, cx).unwrap();
        assert_eq!(
            root.sidebar.store.threads[&b].title.as_deref(),
            Some("Renamed right")
        );
        assert!(
            root.sidebar
                .store
                .threads
                .get(&a)
                .is_none_or(|meta| meta.title.is_none())
        );
        root.close_conversation_split();
        root.select_key(&a);
        root.change_conversation("conversation.split", Some(b.clone()), cx)
            .unwrap();
        root.dispatch("palette.open").unwrap();
        root.conversations.companion_active = false;
        palette_command(root, "thread.delete");
        assert!(root.conversation_exists(&a));
        assert!(!root.conversation_exists(&b));
    });
}

pub(super) fn question_request(id: &str, secret: bool) -> ApprovalRequest {
    use hisyocode_core::agent::InputQuestion;
    ApprovalRequest {
        id: id.into(),
        turn_id: "turn".into(),
        item_id: None,
        kind: ApprovalKind::UserInput {
            prompt: "Two questions".into(),
            questions: ["first", "second"]
                .map(|id| InputQuestion {
                    id: id.into(),
                    header: id.into(),
                    question: "What is the answer?".into(),
                    options: Vec::new(),
                    is_secret: secret,
                    is_other: false,
                    multi_select: false,
                })
                .into(),
        },
        reason: None,
        diff: None,
        detail: None,
    }
}

pub(super) fn remote_fixture() -> (RemotePanel, ThreadId, ThreadKey) {
    remote_fixture_at("http://127.0.0.1:9".into())
}

pub(super) fn remote_fixture_at(origin: String) -> (RemotePanel, ThreadId, ThreadKey) {
    let mut remote = RemotePanel::new(Remote {
        id: "remote".into(),
        name: "Other PC".into(),
        origin,
        token: "test".into(),
        routes: Vec::new(),
    });
    remote.state = crate::remote::RemoteState::Connected;
    let id = ThreadId("remote-thread".into());
    remote.panel.threads.push(ThreadInfo {
        thread_id: id.clone(),
        parent: None,
        delegated: false,
        provider: ProviderId("codex".into()),
        account_profile: None,
        native_session_id: None,
        status: SessionStatus::Idle,
        pending_approvals_count: 0,
        started_at_ms: 0,
        location: Location::Native,
        supports_images: false,
        prompt_title: Some("Remote conversation".into()),
        available_commands: None,
        sidebar: None,
        last_outcome: None,
    });
    let key = remote.key(&id);
    (remote, id, key)
}

#[gpui::test]
fn delayed_approval_and_typed_answer_require_the_rendered_request_and_question(
    cx: &mut TestAppContext,
) {
    let (mut remote, id, key) = remote_fixture();
    remote
        .panel
        .pending
        .push((id.clone(), question_request("shown", false)));
    let root = cx.new(|_| {
        let mut root =
            RootView::with_sessions(vec![session("local", "Local", TurnStatus::Completed)]);
        root.list.select(0);
        root.remotes.push(remote);
        root
    });
    root.update(cx, |root, cx| {
        for detached in [false, true] {
            let pane = root.new_companion(key.clone(), detached, cx);
            let shown = pane.read(cx).conversation_approval_target();
            let draft = || {
                let mut composer = Composer::new();
                composer.set_draft("typed answer");
                composer
            };
            let answer = |root: &mut RootView, action| {
                root.dispatch_to_conversation(&key, draft(), None, None, action)
                    .3
            };
            root.remotes[0].panel.pending[0].1 = question_request("next", false);
            for action in [
                ConversationInput::Approval("approval.deny".into(), shown.clone()),
                ConversationInput::Approval("approval.allow".into(), shown.clone()),
                ConversationInput::Approval("approval.always".into(), shown.clone()),
                ConversationInput::Approval("approval.answer".into(), shown.clone()),
                ConversationInput::Send(shown.clone()),
            ] {
                assert!(answer(root, action).is_err());
            }
            root.remotes[0].panel.pending[0].1 = question_request("shown", false);
            let answers = (key.clone(), "shown".into());
            root.input_answers
                .entry(answers.clone())
                .or_default()
                .insert("first".into(), vec!["accepted answer".into()]);
            assert!(answer(root, ConversationInput::Send(shown)).is_err());
            assert!(root.local_jobs.is_empty());
            assert_eq!(root.input_answers.remove(&answers).unwrap().len(), 1);
        }
    });
}

#[gpui::test]
fn secret_answer_in_queue_edit_is_excluded_from_saved_drafts(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let (mut remote, id, key) = remote_fixture();
    remote.panel.pending.push((id, question_request("secret", true)));
    let root = cx.new(|_| RootView::with_sessions(Vec::new()));
    root.update(cx, |root, _| {
        root.remotes.push(remote);
        root.select_key(&key);
        root.start_draft_store(home.path());
        root.save_conversation_draft(&key, PromptStash {
            draft: "ordinary draft".into(), attachments: vec![],
        });
        root.composer.set_draft("private answer");
        root.queue.enqueue(key.clone(), "queued item", 1).unwrap();
        root.queue_edit().unwrap();
        assert_eq!(root.queue_editing.as_ref().unwrap().previous.draft, "private answer");
        assert_eq!(root.conversation_draft(&key).draft, "ordinary draft");
        drop(root.take_draft_flush());
        let saved = std::fs::read_to_string(home.path().join(".hisyocode/drafts.json")).unwrap();
        assert!(saved.contains("ordinary draft"));
        assert!(!saved.contains("private answer"));
        root.cancel_queue_edit();
        assert_eq!(root.composer.draft, "private answer");
    });
}

#[gpui::test]
fn palette_diff_comments_use_the_opening_conversation(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let mut live = LivePanel::fake(FakeScript::new("diff-palette"));
    live.cwd = home.path().display().to_string();
    let left = live.start().unwrap();
    let right = live.start().unwrap();
    let rows = [(&left, "left"), (&right, "right")].map(|(id, name)| {
        let mut row = session(&id.0, name, TurnStatus::Completed);
        let cwd = home.path().join(name);
        std::fs::create_dir(&cwd).unwrap();
        hisyocode_core::git::diff_comments::add_range(home.path(), &cwd, "file.rs", 1, None, None, None, name).unwrap();
        row.cwd = Some(cwd);
        row
    });
    let [a, b] = rows.each_ref().map(ThreadKey::of);
    let supervisor = live.supervisor_handle().unwrap();
    let (sent, received) = mpsc::channel();
    let subscription = supervisor.subscribe(Arc::new(move |event| {
        if let AgentEvent::Item { kind: hisyocode_core::agent::ItemKind::UserMessage, text, .. } = &event.event {
            sent.send((event.thread_id.clone(), text.clone())).unwrap();
        }
    }));
    let root = cx.new(|_| {
        let mut root = RootView::with_sessions(rows.to_vec());
        root.live = live;
        root.term_base = Some(home.path().to_path_buf());
        root
    });
    root.update(cx, |root, cx| {
        for command in ["diff.insertComments", "diff.sendComments"] {
            root.close_conversation_split();
            root.select_key(&a);
            root.composer.set_draft("main draft");
            root.change_conversation("conversation.split", Some(b.clone()), cx).unwrap();
            root.dispatch("palette.open").unwrap();
            root.conversations.companion_active = false;
            palette_command(root, command);
            let action = root.conversations.palette_input.take().unwrap();
            root.apply_palette_conversation(action, cx).unwrap();
            assert_eq!(root.displayed_key().as_ref(), Some(&b));
            assert_eq!(root.conversation_draft(&a).draft, "main draft");
            assert!(root.composer.draft.contains("right"));
            assert!(!root.composer.draft.contains("left"));
        }
    });
    let (thread, text) = received.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(thread, right);
    assert!(text.contains("right"));
    assert!(!text.contains("left"));
    assert!(received.try_recv().is_err());
    supervisor.unsubscribe(subscription);
}

#[gpui::test]
fn palette_clears_comments_only_in_the_opening_conversation_folder(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let rows = ["left", "right"].map(|name| {
        let mut row = session(name, name, TurnStatus::Completed);
        let cwd = home.path().join(name);
        std::fs::create_dir(&cwd).unwrap();
        hisyocode_core::git::diff_comments::add_range(home.path(), &cwd, "file.rs", 1, None, None, None, name).unwrap();
        row.cwd = Some(cwd);
        row
    });
    let [left, right] = rows.each_ref().map(ThreadKey::of);
    let view = cx.new(|_| RootView::with_sessions(rows.to_vec()));
    view.update(cx, |root, cx| {
        root.term_base = Some(home.path().to_path_buf());
        root.select_key(&left);
        root.change_conversation("conversation.split", Some(right.clone()), cx).unwrap();
        root.dispatch("palette.open").unwrap();
        root.conversations.companion_active = false;
        palette_command(root, "diff.clearComments");
        let action = root.conversations.palette_input.take().unwrap();
        root.apply_palette_conversation(action, cx).unwrap();
    });
    assert_eq!(hisyocode_core::git::diff_comments::list(home.path(), &home.path().join("left")).len(), 1);
    assert!(hisyocode_core::git::diff_comments::list(home.path(), &home.path().join("right")).is_empty());
}

#[gpui::test]
fn slash_permissions_from_a_companion_apply_to_the_opening_conversation(cx: &mut TestAppContext) {
    let (origin, requests, server) = remote_rpc_fixture(vec![None]);
    let (remote, id, key) = remote_fixture_at(origin);
    let (view, cx) = cx.add_window_view(|_, cx| {
        let mut local = session("local", "Local", TurnStatus::Completed);
        local.agent = AgentKind::Claude;
        let mut root = RootView::with_sessions(vec![local]);
        root.list.select(0);
        root.remotes.push(remote);
        root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
        root
    });
    cx.simulate_resize(size(px(1280.), px(800.)));
    draw(cx);
    let primary = view.read_with(cx, |root, _| root.displayed_key().unwrap());
    cx.simulate_input("/permissions");
    draw(cx);
    click(cx, "companion-send");
    assert!(cx.debug_bounds("permission-option-2").is_some());
    cx.simulate_keystrokes("down down enter");
    view.update(cx, |root, _| {
        assert!(root.composer_menu.is_none());
        assert_eq!(root.displayed_key().as_ref(), Some(&primary));
        assert_eq!(root.saved_thread_permission(&primary), None);
        assert_eq!(root.saved_thread_permission(&key), Some(PermissionMode::AutoReview));
        root.take_remote_job().unwrap()().unwrap()(root).unwrap();
    });
    let request = requests.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(request.method, "agent.setPermissionMode");
    assert_eq!(request.body["threadId"], id.0);
    assert_eq!(request.body["mode"], serde_json::json!(PermissionMode::AutoReview));
    server.join().unwrap();
}

#[gpui::test]
fn transcript_new_thread_uses_the_parent_composer_for_split_and_detached_views(cx: &mut TestAppContext) {
    for detached in [false, true] {
        let main = cx.add_window(|_, cx| {
            let mut source = session("quoted", "Quoted", TurnStatus::Completed);
            source.agent = AgentKind::Claude;
            source.cwd = Some("/tmp/quoted-project".into());
            source.turns[0].items.push(hisyocode_core::session::TurnItem::AssistantMessage {
                text: "Quoted response".into(),
            });
            let key = ThreadKey::of(&source);
            let mut root = RootView::with_sessions(vec![session("main", "Main", TurnStatus::Completed), source]);
            root.list.select(0);
            root.composer.set_draft("main draft");
            if detached {
                root.request_conversation("conversation.window", Some(key)).unwrap();
            } else {
                root.change_conversation("conversation.split", Some(key), cx).unwrap();
            }
            root
        });
        let view = main.root(cx).unwrap();
        let main_cx = VisualTestContext::from_window(*main, cx).into_mut();
        main_cx.simulate_resize(size(px(1280.), px(800.)));
        draw(main_cx);
        let pane = view.read_with(main_cx, |root, _| {
            if detached { None } else { root.conversations.split.clone() }
        });
        let click_quote = |cx: &mut VisualTestContext| {
            draw(cx);
            let message = cx.debug_bounds("assistant-message").unwrap();
            cx.simulate_mouse_move(message.center(), None, Modifiers::default());
            draw(cx);
            click(cx, "transcript-new-thread");
        };
        let pane = if let Some(pane) = pane {
            click_quote(main_cx);
            pane
        } else {
            let handle = view.read_with(main_cx, |root, _| root.conversations.detached[0].1);
            let pane = handle.root(cx).unwrap();
            click_quote(VisualTestContext::from_window(*handle, cx).into_mut());
            pane
        };
        draw(main_cx);
        view.update(main_cx, |root, _| {
            assert!(root.new_thread.open);
            assert_eq!(root.new_thread.cwd, "/tmp/quoted-project");
            assert_eq!(root.new_thread.provider.as_ref().unwrap().as_str(), "claude");
            assert_eq!(root.composer.draft, "> Quoted response\n\n");
            root.close_new_thread();
            assert_eq!(root.composer.draft, "main draft");
        });
        pane.read_with(main_cx, |pane, _| {
            assert!(!pane.new_thread.open);
            assert!(pane.composer.draft.is_empty());
        });
    }
}

#[gpui::test]
fn detached_conversation_takes_over_app_control_from_shortcut_and_palette(
    cx: &mut TestAppContext,
) {
    let home = tempfile::tempdir().unwrap();
    let (controller, target) = app_control_ui::tests::app_control_fixture(home.path());
    controller.allow(&target).unwrap();
    let conversation = session("detached-takeover", "Detached", TurnStatus::Completed);
    let key = ThreadKey::of(&conversation);
    let owner = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![conversation]);
        root.app_control.controller = Some(controller.clone());
        root
    });
    owner.update(cx, |root, cx| {
        root.open_conversation_window(key, cx).unwrap()
    });
    let window = cx.windows()[0];
    let pane = window.downcast::<RootView>().unwrap().root(cx).unwrap();
    let cx = VisualTestContext::from_window(window, cx).into_mut();
    draw(cx);
    cx.update(|window, cx| assert!(window.focused(cx).is_some()));

    cx.simulate_keystrokes("ctrl-alt-shift-i");
    assert!(controller.preferences().paused);

    controller.set_paused(false).unwrap();
    cx.simulate_keystrokes("ctrl-k");
    draw(cx);
    cx.simulate_input(app_control_ui::TAKE);
    draw(cx);
    pane.read_with(cx, |pane, _| {
        assert_eq!(
            pane.palette.selected_item().unwrap().id,
            app_control_ui::TAKE
        );
    });
    cx.simulate_keystrokes("enter");
    assert!(controller.preferences().paused);
    pane.read_with(cx, |pane, _| assert!(!pane.palette.open));
}

#[gpui::test]
fn detached_palette_blocks_global_shortcuts_and_keeps_search_and_navigation(cx: &mut TestAppContext) {
    let target = session("detached-palette", "Detached", TurnStatus::Completed);
    let key = ThreadKey::of(&target);
    let owner = cx.new(|_| RootView::with_sessions(vec![target]));
    owner.update(cx, |root, cx| root.open_conversation_window(key, cx).unwrap());
    let window = cx.windows()[0];
    let pane = window.downcast::<RootView>().unwrap().root(cx).unwrap();
    let cx = VisualTestContext::from_window(window, cx).into_mut();
    draw(cx);
    cx.simulate_input("keep this draft");
    cx.simulate_keystrokes("ctrl-k");
    draw(cx);
    pane.read_with(cx, |pane, _| {
        assert!(pane.palette.open);
        assert_eq!(pane.composer.draft, "keep this draft");
        assert!(pane.palette.items.len() > 1);
    });

    cx.simulate_keystrokes("ctrl-n ctrl-s ctrl-, down");
    pane.read_with(cx, |pane, _| {
        assert!(pane.palette.open);
        assert_eq!(pane.palette.selected, 1);
        assert_eq!(pane.composer.draft, "keep this draft");
        assert!(!pane.new_thread.open && !pane.settings.open);
        assert!(pane.companion.as_ref().unwrap().inputs.is_empty());
    });
    cx.simulate_keystrokes("up");
    pane.read_with(cx, |pane, _| assert_eq!(pane.palette.selected, 0));
    cx.simulate_input("composer.attachWindow");
    draw(cx);
    pane.read_with(cx, |pane, _| {
        assert_eq!(pane.palette.query, "composer.attachWindow");
        assert_eq!(pane.palette.selected_item().unwrap().id, window_capture_ui::COMMAND);
    });
    cx.simulate_keystrokes("escape");
    pane.read_with(cx, |pane, _| {
        assert!(pane.palette.open);
        assert!(pane.palette.query.is_empty());
    });
    cx.simulate_keystrokes("escape");
    pane.read_with(cx, |pane, _| assert!(!pane.palette.open));

    cx.simulate_keystrokes("ctrl-k");
    draw(cx);
    cx.simulate_input("composer.attachWindow");
    draw(cx);
    cx.simulate_keystrokes("enter");
    pane.read_with(cx, |pane, _| {
        assert!(!pane.palette.open);
        assert!(pane.window_picker.is_some());
        assert_eq!(pane.composer.draft, "keep this draft");
    });
}

#[gpui::test]
fn window_capture_palette_keeps_split_and_detached_drafts_in_their_own_conversations(cx: &mut TestAppContext) {
    let main = session("main-capture", "Main", TurnStatus::Completed);
    let target = session("window-capture", "Other", TurnStatus::Completed);
    let key = ThreadKey::of(&target);
    let owner = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![main, target]);
        root.list.select(0);
        root.composer.set_draft("main draft");
        root
    });
    let split = owner.update(cx, |root, cx| {
        root.change_conversation("conversation.split", Some(key.clone()), cx).unwrap();
        root.dispatch_palette_conversation(Some(key.clone()), window_capture_ui::COMMAND, None, None).unwrap();
        let action = root.conversations.palette_input.take().unwrap();
        root.apply_palette_conversation(action, cx).unwrap();
        assert!(root.window_picker.is_none());
        root.conversations.split.clone().unwrap()
    });
    split.update(cx, |pane, cx| {
        let finish = pane.hold_test_window_capture("split capture");
        finish(pane);
        assert_eq!(pane.composer.draft, "split capture");
        assert!(pane.companion.as_ref().unwrap().inputs.is_empty());
        pane.persist_companion_input(cx);
    });
    cx.run_until_parked();
    let detached = owner.update(cx, |root, cx| {
        assert_eq!(root.composer.draft, "main draft");
        assert_eq!(root.conversation_draft(&key).draft, "split capture");
        root.new_companion(key.clone(), true, cx)
    });
    detached.update(cx, |pane, cx| {
        pane.dispatch("palette.open").unwrap();
        pane.palette.edit_query("composer.attachWindow".into());
        pane.palette.refresh_pane_commands(UiLanguage::En, |command| command == window_capture_ui::COMMAND);
        pane.dispatch("confirm").unwrap();
        let finish = pane.hold_test_window_capture("detached capture");
        finish(pane);
        assert_eq!(pane.composer.draft, "split capture\n\ndetached capture");
        assert!(pane.companion.as_ref().unwrap().inputs.is_empty());
        pane.persist_companion_input(cx);
    });
    cx.run_until_parked();
    owner.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "main draft");
        assert_eq!(root.conversation_draft(&key).draft, "split capture\n\ndetached capture");
    });
}
