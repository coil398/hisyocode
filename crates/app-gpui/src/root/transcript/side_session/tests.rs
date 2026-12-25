use super::*;

fn fake_root() -> RootView {
    let mut root = RootView::new();
    root.live = LivePanel::fake(hisyocode_core::agent::FakeScript::new("side-native"));
    root.live.refresh();
    root
}

fn two_main_threads(root: &mut RootView) -> (ThreadKey, ThreadKey) {
    let a = super::super::tests::session("main-a", "A", TurnStatus::Completed);
    let b = super::super::tests::session("main-b", "B", TurnStatus::Completed);
    let a_key = ThreadKey::of(&a);
    let b_key = ThreadKey::of(&b);
    root.list = SessionList::new(vec![a, b]);
    root.select_key(&a_key);
    (a_key, b_key)
}

#[test]
fn side_sessions_are_restored_per_main_thread() {
    let mut root = fake_root();
    let (a, b) = two_main_threads(&mut root);

    root.open_side_session();
    root.side.draft = "A の質問".into();
    root.send_side_session().unwrap();
    let a_side = root.side.key().expect("A side thread started");
    root.side.draft = "A の下書き".into();
    root.select_key(&b);
    root.sync_side_owner();
    assert_eq!(root.side.key(), None);
    assert!(root.side.draft.is_empty());

    root.side.draft = "B の質問".into();
    root.send_side_session().unwrap();
    let b_side = root.side.key().expect("B side thread started");
    root.side.draft = "B の下書き".into();
    assert_ne!(a_side, b_side);

    root.select_key(&a);
    root.sync_side_owner();
    assert_eq!(root.side.key(), Some(a_side));
    assert_eq!(root.side.draft, "A の下書き");
    root.select_key(&b);
    root.sync_side_owner();
    assert_eq!(root.side.key(), Some(b_side));
    assert_eq!(root.side.draft, "B の下書き");
}

#[test]
fn side_session_carry_over_keeps_one_session_when_switching_threads() {
    let mut root = fake_root();
    let (_, b) = two_main_threads(&mut root);
    root.fill.prefs.side.carry_over = true;
    let side_key = ThreadKey::of(&super::super::tests::session("side", "サイド", TurnStatus::Completed));
    root.side.key = Some(side_key.clone());
    root.side.draft = "下書き".into();

    root.select_key(&b);
    root.sync_side_owner();

    assert_eq!(root.side.key(), Some(side_key));
    assert_eq!(root.side.draft, "下書き");
}

#[test]
fn side_start_result_returns_to_parked_owner_after_thread_switch() {
    let mut root = fake_root();
    let (a, b) = two_main_threads(&mut root);
    root.desktop_services = true;
    root.open_side_session();
    root.side.draft = "起動中の質問".into();
    root.send_side_session().unwrap();
    let (_, launch) = root.local_jobs.pop().unwrap();
    let complete = launch().unwrap();

    root.select_key(&b);
    root.sync_side_owner();
    complete(&mut root).unwrap();

    let parked = root.side.parked.get(&Some(a)).expect("A side slot parked");
    assert!(parked.thread.is_some());
    assert!(parked.key.is_some());
    assert!(root.side.thread.is_none());
    assert!(root.side.key.is_none());
    assert_eq!(root.displayed_key(), Some(b));
}

#[test]
fn side_session_starts_a_real_thread_and_maximizes_into_it() {
    let home = tempfile::tempdir().unwrap();
    let mut root = fake_root();
    let supervisor = root.live.supervisor_handle().unwrap();
    hisyocode_core::event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    root.dispatch("side.toggle").unwrap();
    assert!(root.side.open);
    assert_eq!(root.focus, Focus::Side);
    assert_eq!(root.input_target(), Some(InputField::Side));
    assert!(root.side.provider.is_some());

    root.type_text("調べて");
    assert_eq!(root.side.draft, "調べて");
    root.handle_key("enter").unwrap();
    assert!(root.side.draft.is_empty());
    let key = root.side.key().expect("thread started");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !root.side.session.as_ref().is_some_and(|session| session.turns.iter()
        .flat_map(|turn| &turn.items)
        .any(|item| matches!(item, TurnItem::UserMessage { text } if text == "調べて")))
    {
        assert!(std::time::Instant::now() < deadline, "side transcript never showed the prompt");
        std::thread::sleep(std::time::Duration::from_millis(20));
        root.drive_side_session();
    }

    root.maximize_side_session().unwrap();
    assert!(!root.side.open);
    assert_eq!(root.selected_key(), Some(key));
    let thread = root.side.thread.as_ref().unwrap();
    assert!(supervisor.start_meta(thread).unwrap().1.side_session);
    let saved = hisyocode_core::event_replay::load_meta(home.path(), &thread.0).unwrap();
    assert!(saved.side_session);
}

#[test]
fn desktop_side_history_is_applied_after_the_background_read() {
    let mut root = fake_root();
    root.open_side_session();
    root.side.draft = "調べて".into();
    root.send_side_session().unwrap();
    root.desktop_services = true;

    assert!(!root.drive_side_session());
    assert!(root.side.history_job.is_some());
    assert!(root.side.session.is_none());

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !root.drive_side_session() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(root.side.session.is_some());
    assert!(root.side.history_job.is_none());
}

#[test]
fn side_session_updates_when_the_event_ring_stays_full() {
    use hisyocode_core::agent::{AgentEvent, EVENT_RING, FakeRule, FakeScript, ItemKind, ItemPhase};

    let mut script = FakeScript::new("side-native");
    let mut bulk: Vec<_> = (0..EVENT_RING).map(|_| AgentEvent::Warning { message: "bulk".into() }).collect();
    bulk.push(AgentEvent::Warning { message: "bulk finished".into() });
    script.rules.push(FakeRule { text: "bulk".into(), events: bulk });
    script.rules.push(FakeRule {
        text: "tail".into(),
        events: vec![
            AgentEvent::Item {
                turn_id: "tail".into(), item_id: "reply".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: "new reply".into(), exit_code: None, outcome: None,
            },
            AgentEvent::Warning { message: "tail finished".into() },
        ],
    });
    let mut root = RootView::new();
    root.live = LivePanel::fake(script);
    root.live.refresh();
    let supervisor = root.live.supervisor_handle().unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    let subscription = supervisor.subscribe(std::sync::Arc::new(move |event| {
        if let AgentEvent::Warning { message } = &event.event {
            if message.ends_with("finished") {
                let _ = sent.send(message.clone());
            }
        }
    }));

    root.open_side_session();
    root.side.draft = "bulk".into();
    root.send_side_session().unwrap();
    let thread = root.side.thread.clone().unwrap();
    let timeout = std::time::Duration::from_secs(3);
    assert_eq!(received.recv_timeout(timeout).unwrap(), "bulk finished");
    root.drive_side_session();
    assert_eq!(supervisor.events_since(&thread, 0).unwrap().events.len(), EVENT_RING);
    let previous = root.side.last_seq;
    assert!(previous > 0);
    assert!(!root.drive_side_session());

    supervisor.send(&thread, "tail").unwrap();
    assert_eq!(received.recv_timeout(timeout).unwrap(), "tail finished");
    assert_eq!(supervisor.events_since(&thread, 0).unwrap().events.len(), EVENT_RING);
    assert!(root.drive_side_session());
    assert!(root.side.last_seq > previous);
    assert!(root.side.session.as_ref().unwrap().turns.iter().flat_map(|turn| &turn.items)
        .any(|item| matches!(item, TurnItem::AssistantMessage { text } if text == "new reply")));
    assert!(!root.drive_side_session());

    root.close_side_session();
    assert_eq!(root.side.last_seq, 0);
    assert!(!root.drive_side_session());
    root.open_side_session();
    assert!(root.drive_side_session());
    assert!(!root.drive_side_session());
    supervisor.unsubscribe(subscription);
    supervisor.stop(&thread).unwrap();
}

#[test]
fn side_session_slash_sends_only_to_the_side_thread_and_discard_stops_only_that_thread() {
    let mut root = fake_root();
    let dir = tempfile::tempdir().unwrap();
    root.live.cwd = dir.path().display().to_string();
    let main = root.live.start().unwrap();
    let mut row = super::super::tests::session(&main.0, "元の会話", TurnStatus::Running);
    row.agent = hisyocode_core::session::AgentKind::Other("fake".into());
    row.turns[0].items = vec![TurnItem::UserMessage { text: "元の依頼".into() }];
    root.list = SessionList::new(vec![row]);
    root.list.select(0);
    root.refresh_provisional_owned();
    let main_key = root.displayed_key().unwrap();
    let main_events = root.live.events_since(&main, 0).unwrap().events.len();

    root.composer.set_draft("/btw この関数の役割は");
    root.dispatch("composer.send").unwrap();
    assert!(root.composer.draft.is_empty());
    assert!(root.side.open);
    assert_eq!(root.focus, Focus::Side);
    assert_eq!(last_side_prompt(&mut root, "この関数の役割は"), "この関数の役割は");
    assert_eq!(root.displayed_key(), Some(main_key.clone()));
    let side = root.side.thread.clone().unwrap();
    let side_key = root.side.key().unwrap();
    assert_ne!(side, main);
    assert!(!root.project_sections().iter().any(|(_, _, keys)| keys.contains(&side_key)));

    root.dispatch("side.discard").unwrap();
    assert!(!root.side.open);
    assert!(root.side.key().is_none() && root.side.draft.is_empty());
    assert_eq!(root.fill.status.as_deref(), Some(SIDE_DISCARDED));
    assert!(root.sidebar.toast.is_none());
    assert_eq!(root.focus, Focus::Composer);
    assert_eq!(root.displayed_key(), Some(main_key.clone()));
    let selected = root.sidebar_session(&main_key).unwrap();
    assert_eq!(selected.turns[0].status, TurnStatus::Running);
    assert!(matches!(selected.turns[0].items.as_slice(), [TurnItem::UserMessage { text }] if text == "元の依頼"));
    assert!(!root.project_sections().iter().any(|(_, _, keys)| keys.contains(&side_key)));
    assert!(root.project_sections().iter().any(|(_, _, keys)| keys.contains(&main_key)));
    assert_eq!(root.live.events_since(&main, 0).unwrap().events.len(), main_events);
    let client = root.live.client();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let live = client.list().unwrap();
        assert!(live.iter().any(|info| info.thread_id == main && !info.status.is_exited()));
        if live.iter().any(|info| info.thread_id == side && info.status.is_exited()) { break; }
        assert!(std::time::Instant::now() < deadline, "side thread did not stop");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn side_session_discard_preserves_the_maximized_thread() {
    let mut root = fake_root();
    root.open_side_session();
    root.side.draft = "メインで続ける質問".into();
    root.send_side_session().unwrap();
    let key = root.side.key().unwrap();
    let thread = root.side.thread.clone().unwrap();
    assert!(!root.project_sections().iter().any(|(_, _, keys)| keys.contains(&key)));
    root.maximize_side_session().unwrap();
    assert_eq!(root.displayed_key(), Some(key.clone()));

    root.discard_side_session().unwrap();

    assert!(!root.side.open && root.side.key().is_none() && root.side.draft.is_empty());
    assert_eq!(root.displayed_key(), Some(key.clone()));
    assert!(root.project_sections().iter().any(|(_, _, keys)| keys.contains(&key)));
    assert!(root.live.client().list().unwrap().iter()
        .any(|info| info.thread_id == thread && !info.status.is_exited()));
}

#[test]
fn side_session_first_slash_question_reads_the_working_diff_without_a_panel_cache() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    std::fs::write(cwd.join("tracked.txt"), "original line\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "tracked.txt"],
        &["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "initial"],
    ] {
        let output = std::process::Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }
    std::fs::write(cwd.join("tracked.txt"), "changed tracked content\n").unwrap();
    std::fs::write(cwd.join("untracked.txt"), "new untracked content\n").unwrap();
    let mut root = fake_root();
    let mut row = super::super::tests::session("diff-owner", "元の会話", TurnStatus::Completed);
    row.cwd = Some(cwd.to_owned());
    root.list = SessionList::new(vec![row]);
    root.list.select(0);
    root.fill.prefs.side.watch = false;
    root.fill.prefs.side.watch_diff = true;
    root.desktop_services = true;
    assert!(!root.side.open && root.panel_tab() != Some(PanelTab::Diff));
    assert!(root.project_git.files.unread());

    root.composer.set_draft("/btw この差分は安全？");
    root.dispatch("composer.send").unwrap();
    assert!(root.side.starting && root.side.shared_diff.is_none());
    let (name, send) = root.local_jobs.pop().unwrap();
    assert_eq!(name, "side.send");
    send().unwrap()(&mut root).unwrap();

    let prompt = last_side_prompt(&mut root, "この差分は安全？");
    assert!(prompt.contains("tracked.txt") && prompt.contains("+changed tracked content"), "{prompt}");
    assert!(prompt.contains("untracked.txt") && prompt.contains("+new untracked content"), "{prompt}");
    assert_eq!(prompt.matches(DIFF_CONTEXT_OPEN).count(), 1);
    assert_eq!(side_input(&prompt), "この差分は安全？");
    assert!(root.side.shared_diff.is_some());

    let key = root.side.key().unwrap();
    root.sidebar.store.threads.get_mut(&key).unwrap().permission_mode = None;
    root.composer.set_draft("/btw もう一度確認して");
    root.dispatch("composer.send").unwrap();
    let (_, send) = root.local_jobs.pop().unwrap();
    send().unwrap()(&mut root).unwrap();
    assert_eq!(last_side_prompt(&mut root, "もう一度確認して"), "もう一度確認して");

    let project = root.terminal_project().unwrap();
    let diff = hisyocode_core::git::project_git::refresh(&project, true, &[])
        .unwrap().unwrap().diff.unwrap().unwrap();
    assert!(diff.files.iter().any(|file| file.untracked && file.hunks.is_empty()));
    root.project_git.project = Some(root.project_target().unwrap());
    root.project_git.files.data = Some(diff.files);
    std::fs::write(cwd.join("untracked.txt"), "updated untracked content\n").unwrap();
    root.composer.set_draft("/btw 追加の変更は安全？");
    root.dispatch("composer.send").unwrap();
    let (_, send) = root.local_jobs.pop().unwrap();
    send().unwrap()(&mut root).unwrap();
    let prompt = last_side_prompt(&mut root, "追加の変更は安全？");
    assert!(prompt.contains("+updated untracked content"), "{prompt}");
}

#[test]
fn side_session_slash_without_a_main_thread_opens_and_retains_a_failed_question() {
    let mut root = fake_root();
    root.composer.set_draft("/btw");
    root.dispatch("composer.send").unwrap();
    assert!(root.side.open && root.side.thread.is_none() && !root.new_thread.open);
    assert!(root.composer.draft.is_empty());
    root.live.providers.clear();
    root.composer.set_draft("/side この質問を残す");
    assert!(root.dispatch("composer.send").is_err());
    assert_eq!(root.side.draft, "この質問を残す");
    assert!(root.side.thread.is_none() && !root.new_thread.open);
    root.discard_side_session().unwrap();
    assert!(!root.side.open && root.side.draft.is_empty());
}

#[test]
fn side_session_discard_hides_a_thread_whose_start_result_has_not_arrived() {
    let mut root = fake_root();
    root.desktop_services = true;
    root.open_side_session();
    root.side.draft = "起動直後に閉じる".into();
    root.send_side_session().unwrap();
    let (_, launch) = root.local_jobs.pop().unwrap();
    let complete = launch().unwrap();
    let thread = root.live.client().list().unwrap().into_iter().next().unwrap().thread_id;
    assert!(root.side.starting && root.side.thread.is_none());

    root.discard_side_session().unwrap();
    complete(&mut root).unwrap();
    assert!(!root.side.open && root.side.thread.is_none());
    let (command, stop) = root.local_jobs.pop().unwrap();
    assert_eq!(command, "side.discard");
    stop().unwrap()(&mut root).unwrap();
    assert!(root.sidebar.store.threads.values().any(|meta| hisyocode_core::threads::is_deleted(Some(meta))));
    assert!(root.live.events_since(&thread, 0).is_ok());
}

#[test]
fn side_session_new_thread_hides_the_previous_thread_still_starting() {
    let mut root = fake_root();
    root.desktop_services = true;
    root.open_side_session();
    root.side.draft = "最初のスレッド".into();
    root.send_side_session().unwrap();
    let (_, launch) = root.local_jobs.pop().unwrap();
    let complete = launch().unwrap();
    assert!(root.side.starting && root.side.thread.is_none());

    root.new_side_session();
    complete(&mut root).unwrap();

    assert!(root.side.open && !root.side.starting && root.side.thread.is_none());
    let (command, stop) = root.local_jobs.pop().unwrap();
    assert_eq!(command, "side.discard");
    stop().unwrap()(&mut root).unwrap();
    assert!(root.sidebar.store.threads.values().any(|meta| hisyocode_core::threads::is_deleted(Some(meta))));
    assert!(root.sidebar.toast.is_none());
}

#[test]
fn side_session_attaches_working_diff_once_and_passes_selected_diff() {
    use hisyocode_core::git::project_git::{FileDiff, Hunk, Line};

    let dir = tempfile::tempdir().unwrap();
    let mut root = fake_root();
    let mut row = super::super::tests::session("diff-owner", "元の会話", TurnStatus::Completed);
    row.cwd = Some(dir.path().to_owned());
    row.turns[0].items = vec![TurnItem::UserMessage { text: "元の依頼".into() }];
    root.list = SessionList::new(vec![row]);
    root.list.select(0);
    root.project_git.project = Some(root.project_target().unwrap());
    root.project_git.files.data = Some(vec![FileDiff {
        path: "watched.rs".into(), deleted: false, untracked: false, added: 1, removed: 0,
        hunks: vec![Hunk { header: "@@ -1 +1,2 @@".into(), lines: vec![
            Line { old: None, new: Some(2), mark: '+', text: "fn watched() {}".into() },
        ] }],
        summary: vec![],
    }]);
    root.open_side_session();
    root.fill.prefs.side.watch = false;
    root.fill.prefs.side.watch_diff = false;
    root.toggle_side_watch();
    root.toggle_side_diff_watch();
    root.side.draft = "最初の質問".into();
    root.send_side_session().unwrap();
    let first = last_side_prompt(&mut root, "最初の質問");
    assert!(first.contains("<hisyocode-diff-context title=\"作業ツリーの差分\">") && first.contains("fn watched() {}"));
    assert!(first.contains("元の依頼"));
    assert_eq!(side_input(&first), "最初の質問");

    // FakeLive only accepts default turn options.
    let key = root.side.key().unwrap();
    root.sidebar.store.threads.get_mut(&key).unwrap().permission_mode = None;
    root.side.draft = "二つ目の質問".into();
    root.send_side_session().unwrap();
    assert_eq!(last_side_prompt(&mut root, "二つ目の質問"), "二つ目の質問");

    root.close_side_session();
    root.side.shared_diff = None;
    root.side.draft = "選んだ差分への質問".into();
    root.pass_diff_to_side_session("selected.rs".into(), "+fn selected() {}".into());
    assert!(root.side.open);
    assert_eq!(root.focus, Focus::Side);
    assert_eq!(root.side.draft, "選んだ差分への質問");
    root.send_side_session().unwrap();
    let selected = last_side_prompt(&mut root, "選んだ差分への質問");
    assert!(selected.contains("selected.rs") && selected.contains("fn selected() {}"));
    assert_eq!(selected.matches(DIFF_CONTEXT_OPEN).count(), 1);
    assert_eq!(side_input(&selected), "選んだ差分への質問");
    assert!(root.side.pending_diff.is_none());
}

#[test]
fn main_messages_and_drafts_flow_into_the_side_session() {
    let mut root = fake_root();
    root.pass_to_side_session("ここを設定してください\n手順は2つ");
    assert!(root.side.open);
    assert_eq!(root.side.draft, "> ここを設定してください\n> 手順は2つ\n\n");

    root.close_side_session();
    root.composer.set_draft("別の AI でやって");
    root.dispatch("side.sendDraft").unwrap();
    assert!(root.side.open);
    assert!(root.composer.draft.is_empty());
    assert!(root.side.key().is_some());
}

#[test]
fn escape_closes_the_side_session_and_returns_to_the_composer() {
    let mut root = fake_root();
    root.open_side_session();
    root.handle_key("escape").unwrap();
    assert!(!root.side.open);
    assert_eq!(root.focus, Focus::Composer);
}

#[test]
fn escape_in_the_side_session_keeps_the_new_thread_open() {
    let mut root = fake_root();
    root.open_new_thread().unwrap();
    root.open_side_session();
    root.handle_key("escape").unwrap();
    assert!(!root.side.open);
    assert!(root.new_thread.open);
}

#[test]
fn side_choices_flow_into_start_params() {
    let mut root = fake_root();
    let provider = root.side_providers()[0].clone();
    root.choose_side_provider(provider.clone());
    root.new_side_session();
    let permission = hisyocode_core::providers::mode_filter::allowed(
        hisyocode_core::providers::mode_filter::declared_for(provider.as_str()).as_deref(),
    )[0].clone();
    root.fill.prefs.side.providers.insert(provider.as_str().into(), hisyocode_core::ui_prefs::SideProviderChoice {
        model: Some("side-model-choice".into()),
        effort: Some("high".into()),
        permission: Some(permission.clone()),
    });
    let (_, params) = root.side_start_params().unwrap();
    assert_eq!(params.model.as_deref(), Some("side-model-choice"));
    assert_eq!(params.effort.as_deref(), Some("high"));
    assert_eq!(params.permission_mode, permission);
}

#[test]
fn new_side_thread_inherits_main_permission_until_changed_or_reset() {
    let mut root = fake_root();
    root.list.sessions = vec![super::super::tests::session("main", "Main", TurnStatus::Completed)];
    root.list.select(0);
    let key = root.displayed_key().unwrap();
    root.save_thread_permission(key, PermissionMode::Auto);
    assert_eq!(root.current_permission(), PermissionMode::Auto);

    root.choose_side_provider(ProviderId("claude".into()));
    let (_, params) = root.side_start_params().unwrap();
    assert!(params.side_session);
    assert_eq!(params.permission_mode, PermissionMode::Auto);

    root.set_side_permission(PermissionMode::FullAccess);
    assert_eq!(root.side_start_params().unwrap().1.permission_mode, PermissionMode::FullAccess);
    root.new_side_session();
    assert_eq!(root.side_start_params().unwrap().1.permission_mode, PermissionMode::Auto);

    root.choose_side_provider(ProviderId("grok".into()));
    root.set_side_permission(PermissionMode::AutoEdits);
    root.new_side_session();
    assert_eq!(root.side_start_params().unwrap().1.permission_mode, PermissionMode::AutoEdits);
}

#[test]
fn side_permission_changes_are_saved_for_the_started_thread() {
    let mut root = fake_root();
    root.open_side_session();
    let provider = root.side.provider.clone().unwrap();
    root.side.draft = "start".into();
    root.send_side_session().unwrap();
    let key = root.side.key().expect("thread started");
    let permission = hisyocode_core::providers::mode_filter::allowed(
        hisyocode_core::providers::mode_filter::declared_for(provider.as_str()).as_deref(),
    )[0].clone();
    root.set_side_permission(permission.clone());
    assert_eq!(root.thread_turn_options(&key).permission_mode, Some(permission));
}

#[test]
fn escape_closes_an_open_side_menu_without_closing_the_panel() {
    let mut root = fake_root();
    root.open_side_session();
    root.side.menu = Some(SideMenu::Model);
    root.handle_key("escape").unwrap();
    assert_eq!(root.side.menu, None);
    assert!(root.side.open);
}

#[test]
fn saved_side_provider_is_selected_when_reopening() {
    let mut root = fake_root();
    let provider = root.side_providers()[0].clone();
    root.fill.prefs.side.provider = Some(provider.clone());
    root.side.provider = None;
    root.open_side_session();
    assert_eq!(root.side.provider, Some(provider));
}

fn last_side_prompt(root: &mut RootView, needle: &str) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        root.drive_side_session();
        let found = root.side.session.as_ref().and_then(|session| session.turns.iter()
            .flat_map(|turn| &turn.items)
            .filter_map(|item| match item { TurnItem::UserMessage { text } if text.contains(needle) => Some(text.clone()), _ => None })
            .last());
        if let Some(text) = found { return text; }
        assert!(std::time::Instant::now() < deadline, "side prompt never arrived: {needle}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn watching_attaches_the_open_session_once_and_then_only_new_messages() {
    let mut row = super::super::tests::session("watched", "設定の相談", TurnStatus::Completed);
    row.turns[0].items = vec![
        TurnItem::UserMessage { text: "ポートを変えたい".into() },
        TurnItem::AssistantMessage { text: "config.toml の port を 8080 にしてください".into() },
    ];
    let mut root = RootView::with_sessions(vec![row]);
    root.live = LivePanel::fake(hisyocode_core::agent::FakeScript::new("side-native"));
    root.live.refresh();
    root.list.select(0);
    root.open_side_session();
    root.toggle_side_watch();
    assert!(root.fill.prefs.side.watch);

    root.side.draft = "これあってる？".into();
    root.send_side_session().unwrap();
    let first = last_side_prompt(&mut root, "これあってる？");
    assert!(first.contains("port を 8080"), "{first}");
    assert!(first.contains("設定の相談"), "{first}");
    assert_eq!(side_input(&first), "これあってる？");

    assert!(root.side_watch_context().and_then(|read| read()).is_none(), "nothing new to attach");

    let key = root.displayed_key().unwrap();
    let index = root.list.index_of(&key).unwrap();
    root.list.sessions[index].turns[0].items.push(TurnItem::AssistantMessage { text: "再起動も必要です".into() });
    let block = root.side_watch_context().and_then(|read| read()).expect("new message attached");
    assert!(block.contains("再起動も必要です"), "{block}");
    assert!(!block.contains("port を 8080"), "{block}");
    assert!(block.contains("増えた発言だけ"), "{block}");
}

#[test]
fn context_block_keeps_the_newest_messages_within_budget() {
    let big = "あ".repeat(WATCH_BUDGET);
    let messages = vec![("ユーザー", "最初の質問".to_owned()), ("エージェント", big), ("ユーザー", "最新".to_owned())];
    let block = context_block("t", None, &messages, false);
    assert!(block.contains("最新"));
    assert!(!block.contains("最初の質問"));
    assert!(block.contains("古い発言は省いています"));
}

#[gpui::test]
fn side_transcript_keeps_user_and_long_reply_inside_panel(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| fake_root());
    cx.simulate_resize(gpui::size(px(1600.), px(900.)));
    view.update(cx, |root, cx| {
        root.open_side_session();
        let mut session = super::super::tests::session("side-layout", "幅の確認", TurnStatus::Completed);
        session.turns[0].items = vec![
            TurnItem::UserMessage { text: "表の確認をお願いします".into() },
            TurnItem::AssistantMessage {
                text: format!("|{}|\n|{}|\n|{}|\n\n{}",
                    (0..10).map(|i| format!(" 列{i} ")).collect::<String>(),
                    (0..10).map(|_| " --- |").collect::<String>(),
                    (0..10).map(|i| format!(" 値{i} ")).collect::<String>(),
                    "長い行".repeat(80)),
            },
        ];
        root.side.session = Some(session);
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let panel = cx.debug_bounds("side-session-panel").expect("サイド列が描画されています");
    let user = cx.debug_bounds("side-user-bubble-0-0").expect("自分の発言が描画されています");
    let reply = cx.debug_bounds("side-reply-0-1").expect("返答が描画されています");
    assert!(user.right() <= panel.right(), "user={user:?}, panel={panel:?}");
    assert!(reply.right() <= panel.right(), "reply={reply:?}, panel={panel:?}");
}

#[test]
fn side_send_shows_prompt_until_it_arrives_in_history() {
    let mut root = fake_root();
    root.open_side_session();
    root.side.draft = "すぐ見える発言".into();
    root.send_side_session().unwrap();
    assert_eq!(root.side.sent.iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>(), ["すぐ見える発言"]);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !root.side.sent.is_empty() {
        assert!(std::time::Instant::now() < deadline, "送信した発言が履歴へ移りませんでした");
        root.drive_side_session();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(root.side.session.as_ref().is_some_and(|session| session.turns.iter()
        .flat_map(|turn| &turn.items)
        .any(|item| matches!(item, TurnItem::UserMessage { text } if text == "すぐ見える発言"))));
}

#[test]
fn side_slash_command_is_not_shown_as_a_user_bubble() {
    let mut root = fake_root();
    root.open_side_session();
    root.side.draft = "/compact".into();
    root.send_side_session().unwrap();
    assert!(root.side.sent.is_empty());
}

#[gpui::test]
fn side_panel_flows_beside_the_conversation_and_folds_the_right_panel(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| fake_root());
    cx.simulate_resize(gpui::size(px(900.), px(800.)));
    view.update(cx, |root, cx| {
        root.toggle_side_session();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let widths = cx.update(|window, cx| view.read(cx).window_widths(window));
    assert!(widths.side > 0. && widths.panel == 0.);
    assert!(widths.conversation >= 300., "{}", widths.conversation);
    let panel = cx.debug_bounds("side-session-panel").expect("panel drawn");
    assert!(panel.right() <= px(900.), "{panel:?}");
}

#[gpui::test]
fn side_session_column_resizes_and_saves_its_width(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| fake_root());
    cx.simulate_resize(gpui::size(px(1600.), px(900.)));
    view.update(cx, |root, cx| {
        root.toggle_side_session();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let start = cx.debug_bounds("side-session-resize").expect("resize handle drawn").center();
    let end = gpui::point(start.x - px(80.), start.y);
    cx.simulate_event(gpui::MouseDownEvent { position: start, click_count: 1, ..Default::default() });
    cx.simulate_event(gpui::MouseMoveEvent {
        position: end, pressed_button: Some(gpui::MouseButton::Left), ..Default::default()
    });
    cx.simulate_event(gpui::MouseUpEvent { position: end, click_count: 1, ..Default::default() });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let widths = cx.update(|window, cx| view.read(cx).window_widths(window));
    assert_eq!(widths.side, 440.);
    view.read_with(cx, |root, _| assert_eq!(root.fill.prefs.side.width, Some(440)));
}

#[gpui::test]
fn side_session_column_can_shrink_after_growing(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| fake_root());
    cx.simulate_resize(gpui::size(px(1600.), px(900.)));
    view.update(cx, |root, cx| {
        root.toggle_side_session();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    let start = cx.debug_bounds("side-session-resize").expect("resize handle drawn").center();
    let wide_end = gpui::point(start.x - px(200.), start.y);
    cx.simulate_event(gpui::MouseDownEvent { position: start, click_count: 1, ..Default::default() });
    cx.simulate_event(gpui::MouseMoveEvent {
        position: wide_end, pressed_button: Some(gpui::MouseButton::Left), ..Default::default()
    });
    cx.simulate_event(gpui::MouseUpEvent { position: wide_end, click_count: 1, ..Default::default() });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let wide = cx.update(|window, cx| view.read(cx).window_widths(window).side);

    let start = cx.debug_bounds("side-session-resize").expect("resize handle redrawn").center();
    let narrow_end = gpui::point(start.x + px(120.), start.y);
    cx.simulate_event(gpui::MouseDownEvent { position: start, click_count: 1, ..Default::default() });
    cx.simulate_event(gpui::MouseMoveEvent {
        position: narrow_end, pressed_button: Some(gpui::MouseButton::Left), ..Default::default()
    });
    cx.simulate_event(gpui::MouseUpEvent { position: narrow_end, click_count: 1, ..Default::default() });

    let final_width = cx.update(|window, cx| view.read(cx).window_widths(window).side);
    assert_eq!(final_width, wide - 120., "wide={wide}, final={final_width}");
    view.read_with(cx, |root, _| assert_eq!(root.fill.prefs.side.width, Some(final_width as u32)));
}

#[gpui::test]
fn side_session_column_keeps_right_panel_before_widening(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = fake_root();
        root.show_panel_tab(PanelTab::Subagents);
        root.toggle_side_session();
        root.fill.prefs.side.width = Some(2000);
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(900.)));
    let widths = cx.update(|window, cx| view.read(cx).window_widths(window));
    assert!(widths.panel > 0., "panel={}, conversation={}", widths.panel, widths.conversation);
    assert!(widths.conversation >= f32::from(crate::theme::SIDE_FLOW_MIN_W),
        "panel={}, conversation={}", widths.panel, widths.conversation);
}
