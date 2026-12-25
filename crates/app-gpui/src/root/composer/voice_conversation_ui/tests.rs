use super::*;
use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, ItemKind, ItemPhase, TurnOutcome};

#[test]
fn spoken_progress_examples_use_the_current_or_named_conversation() {
    let selected = test_session("selected", "作業", TurnStatus::Completed);
    let billing = test_session("billing", "請求", TurnStatus::Completed);
    let (selected_key, billing_key) = (ThreadKey::of(&selected), ThreadKey::of(&billing));
    let mut root = RootView::with_sessions(vec![selected, billing]);
    root.select_key(&selected_key);
    root.toggle_voice_conversation();

    for text in ["現在の進捗を教えて", "今の状況を教えて"] {
        root.handle_voice_request(text);
        assert_eq!(root.displayed_key().as_ref(), Some(&selected_key));
        assert!(root.voice_conversation.summary.as_deref().unwrap().contains("作業"));
    }
    root.handle_voice_request("請求に現在の進捗を教えて");
    assert_eq!(root.displayed_key().as_ref(), Some(&billing_key));
    assert!(root.voice_conversation.summary.as_deref().unwrap().contains("請求"));
}

#[test]
fn ordinary_instructions_keep_the_entire_utterance_and_exact_names_switch_conversations() {
    let selected = test_session("selected", "作業", TurnStatus::Completed);
    let tests = test_session("tests", "テスト計画", TurnStatus::Completed);
    let billing = test_session("billing", "請求", TurnStatus::Completed);
    let english = test_session("english", "Billing", TurnStatus::Completed);
    let (selected_key, billing_key, english_key) =
        (ThreadKey::of(&selected), ThreadKey::of(&billing), ThreadKey::of(&english));
    let mut root = RootView::with_sessions(vec![selected, tests, billing, english]);
    root.select_key(&selected_key);
    root.toggle_voice_conversation();
    for instruction in [
        "READMEに使い方を追記して",
        "次にテストを実行して",
        "テストに失敗した理由を調べて",
        "設定ファイルを開いて",
        "mainに切り替えて",
        "Open the config file and fix the typo.",
    ] {
        root.handle_voice_request(instruction);
        assert_eq!(root.displayed_key().as_ref(), Some(&selected_key));
        assert!(matches!(&root.voice_conversation.pending,
            Some(PendingVoice::Confirm { owner, text })
                if *owner == root.voice_selection() && text == instruction));
    }
    root.handle_voice_request("請求にテストも足して");
    assert_eq!(root.displayed_key().as_ref(), Some(&billing_key));
    assert!(matches!(&root.voice_conversation.pending,
        Some(PendingVoice::Confirm { text, .. }) if text == "テストも足して"));
    root.select_key(&selected_key);
    root.handle_voice_request("請求を開いて");
    assert_eq!(root.displayed_key().as_ref(), Some(&billing_key));
    assert!(root.voice_conversation.pending.is_none());
    root.handle_voice_request("open ＢＩＬＬＩＮＧ");
    assert_eq!(root.displayed_key().as_ref(), Some(&english_key));
    root.handle_voice_request("請求。");
    assert_eq!(root.displayed_key().as_ref(), Some(&billing_key));
    root.handle_voice_request("経理を選んで");
    assert!(matches!(&root.voice_conversation.pending,
        Some(PendingVoice::Choose { raw_text, action: VoiceAction::Select, .. }) if raw_text == "経理を選んで"));
    root.choose_voice_target(english_key);
    assert!(root.voice_conversation.pending.is_none());

    let instruction = "経理の会話にテストを足して";
    root.handle_voice_request(instruction);
    assert!(matches!(&root.voice_conversation.pending,
        Some(PendingVoice::Choose { raw_text, .. }) if raw_text == instruction));
    root.choose_voice_target(billing_key);
    assert!(matches!(&root.voice_conversation.pending,
        Some(PendingVoice::Confirm { text, .. }) if text == instruction));

    let progress = "経理の状況を教えて";
    root.handle_voice_request(progress);
    assert!(matches!(&root.voice_conversation.pending,
        Some(PendingVoice::Choose { raw_text, action: VoiceAction::Progress, .. }) if raw_text == progress));
}

#[test]
fn current_references_and_ordinary_english_requests_confirm_on_the_selected_conversation() {
    let selected = test_session("selected", "作業", TurnStatus::Completed);
    let readme = test_session("readme", "README 更新", TurnStatus::Completed);
    let selected_key = ThreadKey::of(&selected);
    let mut root = RootView::with_sessions(vec![selected, readme]);
    root.select_key(&selected_key);
    root.toggle_voice_conversation();

    let tell = "Tell me how to run the tests.";
    let ask = "Ask me to confirm before deleting files.";
    for (instruction, expected_text) in [
        ("この会話にテストを足して", "テストを足して"),
        ("今の会話にテストを足して", "テストを足して"),
        ("選択中の会話にテストを足して", "テストを足して"),
        (tell, tell),
        (ask, ask),
    ] {
        root.handle_voice_request(instruction);
        assert_eq!(root.displayed_key().as_ref(), Some(&selected_key), "{instruction}");
        assert!(matches!(&root.voice_conversation.pending,
            Some(PendingVoice::Confirm { owner, text })
                if owner.key.as_ref() == Some(&selected_key) && text == expected_text), "{instruction}");
    }
}

#[test]
fn failed_remote_voice_sends_preserve_the_typed_draft_and_return_to_confirmation() {
    use hisyocode_core::agent::{Availability, ProviderInfo};

    for (status, mode) in [(SessionStatus::Idle, "now"), (SessionStatus::Running, "steer")] {
        // A bound socket with no HTTP server rejects the request when the socket is closed.
        let endpoint = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut root = RootView::with_sessions(Vec::new());
        root.set_remotes(vec![Remote {
            id: "laptop".into(),
            name: "Laptop".into(),
            origin: format!("http://{}", endpoint.local_addr().unwrap()),
            token: String::new(),
            routes: Vec::new(),
        }]);
        let remote = &mut root.remotes[0];
        remote.state = crate::remote::RemoteState::Connected;
        let id = ThreadId("billing-remote".into());
        let key = remote.key(&id);
        let provider = ProviderId("codex".into());
        remote.panel.providers.push(ProviderInfo {
            id: provider.clone(),
            availability: Availability::Ready { version: "test".into() },
            capabilities: Capabilities::all(),
        });
        remote.panel.threads.push(ThreadInfo {
            thread_id: id,
            parent: None,
            delegated: false,
            provider,
            account_profile: None,
            native_session_id: None,
            status,
            pending_approvals_count: 0,
            started_at_ms: 0,
            location: Location::Native,
            supports_images: false,
            prompt_title: Some("請求".into()),
            available_commands: None,
            sidebar: None,
            last_outcome: None,
        });
        root.select_key(&key);
        root.toggle_voice_conversation();
        root.composer.set_draft("Typed draft");
        root.composer.send_mode = mode.into();
        root.handle_voice_request("テストも足して");
        root.confirm_voice_send();
        assert!(matches!(root.voice_conversation.deliveries[&0].state, VoiceDeliveryState::Sending));
        assert_eq!(root.composer.draft, "Typed draft");

        drop(endpoint);
        let complete = root.take_remote_job().unwrap()().unwrap();
        root.remote_busy = false;
        complete(&mut root).unwrap();
        let error = root.thread_errors[&key].clone();
        root.assert_voice_delivery_failed(0, &key, "テストも足して", &error);
        assert_eq!(root.composer.draft, "Typed draft");
        assert_eq!(root.voice_conversation.notice, None);
        root.retry_voice_delivery(0);
        assert!(!root.voice_delivery_exists(0));
        assert!(matches!(root.voice_conversation.deliveries[&1].state, VoiceDeliveryState::Sending));
    }
}

#[test]
fn ambiguous_local_and_remote_targets_require_a_choice_and_confirmation() {
    let local = test_session("billing-local", "Billing", TurnStatus::Completed);
    let local_key = ThreadKey::of(&local);
    let mut root = RootView::with_sessions(vec![local]);
    root.select_key(&local_key);
    root.set_remotes(vec![Remote {
        id: "laptop".into(),
        name: "Laptop".into(),
        origin: "http://127.0.0.1:1".into(),
        token: String::new(),
        routes: Vec::new(),
    }]);
    let remote = &mut root.remotes[0];
    remote.state = crate::remote::RemoteState::Connected;
    let remote_thread = ThreadId("billing-remote".into());
    let remote_key = remote.key(&remote_thread);
    remote.panel.threads.push(ThreadInfo {
        thread_id: remote_thread,
        parent: None,
        delegated: false,
        provider: ProviderId("codex".into()),
        account_profile: None,
        native_session_id: None,
        status: SessionStatus::Running,
        pending_approvals_count: 0,
        started_at_ms: 0,
        location: Location::Native,
        supports_images: false,
        prompt_title: Some("Billing".into()),
        available_commands: None,
        sidebar: None,
        last_outcome: None,
    });
    root.fill.prefs.voice.conversation_auto_send = true;
    root.toggle_voice_conversation();
    root.handle_voice_request("Tell Billing to summarize your progress");
    let Some(PendingVoice::Choose { candidates, .. }) = &root.voice_conversation.pending else {
        panic!("expected local and remote choices");
    };
    assert_eq!(candidates, &[local_key, remote_key.clone()]);
    assert!(root.queue.threads.is_empty());
    root.handle_voice_request("select Laptop");
    assert_eq!(root.displayed_key(), Some(remote_key.clone()));
    assert!(matches!(
        root.voice_conversation.pending,
        Some(PendingVoice::Confirm { .. })
    ));
    assert!(root.queue.threads.is_empty());
    root.composer.send_mode = "queue".into();
    root.confirm_voice_send();
    let queued = &root.queue.threads[&remote_key].items;
    assert_eq!(queued[0].text, "summarize your progress");
}

#[test]
fn finishing_old_recordings_and_confirmations_cannot_send_after_selection_changes() {
    let first = test_session("first", "First", TurnStatus::Running);
    let second = test_session("second", "Second", TurnStatus::Running);
    let (first_key, second_key) = (ThreadKey::of(&first), ThreadKey::of(&second));
    let mut root = RootView::with_sessions(vec![first, second]);
    root.select_key(&first_key);
    root.toggle_voice_conversation();
    let capture = root.voice_selection();
    root.handle_voice_request("Keep working");
    assert!(root.voice_conversation.pending.is_some());
    root.select_key(&second_key);
    root.select_key(&first_key);
    root.confirm_voice_send();
    root.finish_voice_transcript(capture, "Keep working");
    assert!(root.voice_conversation.pending.is_none());
    assert!(root.queue.threads.is_empty());

    let capture = root.voice_selection();
    root.toggle_voice_conversation();
    root.toggle_voice_conversation();
    root.finish_voice_transcript(capture, "Keep working");
    assert!(root.voice_conversation.pending.is_none());
}

#[test]
fn waits_for_approval_and_keeps_destructive_requests_for_manual_confirmation() {
    let waiting = test_session("waiting", "Waiting", TurnStatus::WaitingApproval);
    let key = ThreadKey::of(&waiting);
    let mut root = RootView::with_sessions(vec![waiting]);
    root.select_key(&key);
    root.fill.prefs.voice.conversation_auto_send = true;
    root.toggle_voice_conversation();
    root.handle_voice_request("Summarize your progress");
    assert!(matches!(
        root.voice_conversation.pending,
        Some(PendingVoice::Confirm { .. })
    ));
    assert_eq!(root.voice_conversation.notice, Some("確認が終わってから送ってください"));
    assert_eq!(root.voice_conversation.spoken.len(), 1);
    root.confirm_voice_send();
    assert!(root.queue.threads.is_empty());

    root.list.selected_session_mut().unwrap().turns[0].status = TurnStatus::Running;
    root.handle_voice_request("Delete the repository");
    assert!(matches!(
        root.voice_conversation.pending,
        Some(PendingVoice::Confirm { .. })
    ));
    assert!(root.queue.threads.is_empty());
    root.composer.send_mode = "queue".into();
    root.handle_voice_request("Summarize your progress");
    assert_eq!(root.queue.threads[&key].items[0].text, "Summarize your progress");
}

#[test]
fn confirmed_voice_prompt_and_reply_replay_in_the_original_conversation() {
    use hisyocode_core::event_replay;
    let base = tempfile::tempdir().unwrap();
    let thread = ThreadId("voice-original".into());
    let mut script = FakeScript::new("native-voice");
    script.rules.push(FakeRule {
        text: "Continue with the tests.".into(),
        events: vec![
            AgentEvent::TurnStarted {
                turn_id: "voice-reply".into(),
            },
            AgentEvent::Item {
                turn_id: "voice-reply".into(),
                item_id: "answer".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage,
                text: "The tests passed.".into(),
                exit_code: None,
                outcome: None,
            },
            AgentEvent::TurnCompleted {
                turn_id: "voice-reply".into(),
                outcome: TurnOutcome::Completed,
            },
        ],
    });
    let mut original = test_session(&thread.0, "Billing", TurnStatus::Completed);
    original.agent = AgentKind::Other("fake".into());
    let key = ThreadKey::of(&original);
    let mut root =
        RootView::with_sessions(vec![original, test_session("other", "Other", TurnStatus::Completed)]);
    root.live = LivePanel::fake(script);
    root.term_base = Some(base.path().to_path_buf());
    let supervisor = root.live.supervisor_handle().unwrap();
    event_replay::persist_supervised(base.path().to_path_buf(), &supervisor);
    let (tx, rx) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |event| {
        if matches!(event.event, AgentEvent::TurnCompleted { .. }) {
            let _ = tx.send(event.thread_id.clone());
        }
    }));
    supervisor
        .start_reserved(
            &ProviderId("fake".into()),
            StartParams {
                project: None,
                account_profile: None,
                side_session: false,
                cwd: base.path().to_path_buf(),
                additional_folders: Vec::new(),
                model: None,
                effort: None,
                permission_mode: hisyocode_core::session::PermissionMode::Supervised,
                initial_prompt: None,
                resume_native_id: None,
                fork_from_native_id: None,
                service_tier: None,
                location: Location::Native,
            },
            thread.clone(),
        )
        .unwrap();
    root.live.refresh();
    root.select_key(&key);
    root.fill.prefs.language = UiLanguage::En;
    root.fill.prefs.voice.conversation_auto_send = false;
    root.composer.set_draft("My typed draft");
    root.toggle_voice_conversation();
    root.handle_voice_request("Tell Billing to Continue with the tests.");
    assert!(matches!(
        root.voice_conversation.pending,
        Some(PendingVoice::Confirm { .. })
    ));
    assert!(rx.try_recv().is_err());
    root.confirm_voice_send();
    assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), thread);
    assert_eq!(root.composer.draft, "My typed draft");
    let session = event_replay::replay(base.path(), &thread.0).unwrap();
    assert!(
        session.turns.iter().flat_map(|turn| &turn.items).any(|item| {
            matches!(item, TurnItem::UserMessage { text } if text == "Continue with the tests.")
        })
    );
    assert_eq!(spoken::latest_reply(&session), Some("The tests passed."));
    let (session, _) = session_list::finish_owned_thread(base.path(), &thread.0, session);
    root.list.set_detail(session);
    root.poll_voice_conversation();
    assert!(
        root.voice_conversation
            .spoken
            .last()
            .unwrap()
            .ends_with("The tests passed.")
    );
    let spoke = root.voice_conversation.spoken.len();
    root.poll_voice_conversation();
    assert_eq!(root.voice_conversation.spoken.len(), spoke);
    root.handle_voice_request("status of Billing");
    assert_eq!(root.voice_conversation.spoken.len(), spoke + 1);
    assert!(
        root.voice_conversation
            .summary
            .as_deref()
            .unwrap()
            .contains("Latest reply")
    );
}

#[gpui::test]
fn shortcut_opens_panel_and_english_controls(cx: &mut gpui::TestAppContext) {
    let mut root = RootView::with_sessions(vec![test_session("local", "Billing", TurnStatus::Completed)]);
    root.list.select(0);
    root.fill.prefs.language = UiLanguage::En;
    let (view, cx) = cx.add_window_view(|_, _| root);
    view.update(cx, |root, cx| {
        assert_eq!(root.label("音声会話"), "Voice conversation");
        assert_eq!(root.label("もう一度読み上げる"), "Read aloud again");
        assert_eq!(
            root.label("音声の指示を送信できませんでした"),
            "Could not send the spoken instruction"
        );
        assert!(root.render_voice_conversation(cx).is_none());
        root.handle_key("f8").unwrap();
        assert!(root.render_voice_conversation(cx).is_some());
        root.handle_key("f8").unwrap();
        assert!(root.render_voice_conversation(cx).is_none());
    });
}
