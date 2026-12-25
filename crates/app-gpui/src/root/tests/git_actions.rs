use super::*;

#[test]
fn diff_comment_batch_sends_once_to_existing_thread_and_keeps_comments_on_rejection() {
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};
    use hisyocode_core::git::diff_comments;

    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let mut root = RootView::new();
    root.term_base = Some(home.path().to_owned());
    root.live = LivePanel::fake(FakeScript::new("review-existing"));
    root.live.cwd = cwd.display().to_string();
    let thread = root.live.start().unwrap();
    let mut row = session(&thread.0, "既存", TurnStatus::Completed);
    row.agent = AgentKind::Other("fake".into());
    row.cwd = Some(cwd.clone());
    root.list = SessionList::new(vec![row]);
    root.list.select(0);
    let key = root.selected_key().unwrap();
    for (file, body) in [("src/b.rs", "確認"), ("src/a.rs", "修正")] {
        root.command_with_value("diff.comment", &format!("{file}:8-12 {body}")).unwrap();
    }
    let comments = diff_comments::list(home.path(), &cwd);
    let prompt = diff_comments::format_batch_prompt(&comments).unwrap();
    root.composer.set_draft("別の下書き");
    root.composer.reply = Some("別の引用".into());

    let supervisor = root.live.supervisor_handle().unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    let subscription = supervisor.subscribe(Arc::new(move |event| {
        if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
            sent.send((event.thread_id.clone(), text.clone())).unwrap();
        }
    }));

    root.desktop_services = true;
    let wait_for_send = |root: &mut RootView| {
        let until = Instant::now() + Duration::from_secs(4);
        loop {
            if let Some(result) = root.poll_thread_send(&key) {
                break result;
            }
            assert!(Instant::now() < until, "送信結果がありません");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    root.turn_options.insert(key.clone(), TurnOptions { model: Some("unsupported".into()), ..Default::default() });
    root.dispatch("diff.sendComments").unwrap();
    assert!(!wait_for_send(&mut root));
    assert!(root.shown_error().is_some());
    assert!(root.manual_jobs.is_empty());
    assert_eq!(diff_comments::list(home.path(), &cwd), comments);
    assert_eq!(root.composer.draft, "別の下書き");
    assert!(received.try_recv().is_err());

    root.turn_options.remove(&key);
    root.dispatch("diff.sendComments").unwrap();
    assert!(wait_for_send(&mut root));
    assert_eq!(received.recv_timeout(Duration::from_secs(4)).unwrap(), (thread, prompt));
    let (_, persist) = root.manual_jobs.pop_front().unwrap();
    persist().unwrap()(&mut root).unwrap();
    assert!(received.try_recv().is_err());
    assert!(root.cached_diff_comments().is_empty());
    assert!(diff_comments::list(home.path(), &cwd).is_empty());
    assert_eq!(root.composer.draft, "別の下書き");
    assert_eq!(root.composer.reply.as_deref(), Some("別の引用"));
    assert_eq!(root.fill.status.as_deref(), Some("コメント 2 件を送信しました"));
    supervisor.unsubscribe(subscription);
}

#[test]
fn diff_comment_batch_starts_selected_provider_and_preserves_fresh_draft() {
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};
    use hisyocode_core::git::diff_comments;

    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let mut root = RootView::new();
    root.term_base = Some(home.path().to_owned());
    let mut script = FakeScript::new("review-fresh");
    script.provider_id = Some("codex".into());
    root.live = LivePanel::fake(script);
    root.open_folder_path(&cwd).unwrap();
    root.new_thread.provider = Some(ProviderId("codex".into()));
    root.new_thread.worktree = Some(false);
    root.composer.set_draft("新規スレッドの下書き");

    for file in ["a.rs", "b.rs"] {
        root.command_with_value("diff.comment", &format!("{file}:4 確認")).unwrap();
    }
    let prompt = diff_comments::format_batch_prompt(&diff_comments::list(home.path(), &cwd)).unwrap();
    let supervisor = root.live.supervisor_handle().unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    let subscription = supervisor.subscribe(Arc::new(move |event| {
        if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
            sent.send((event.thread_id.clone(), text.clone())).unwrap();
        }
    }));
    root.dispatch("diff.sendComments").unwrap();
    let (thread, text) = received.recv_timeout(Duration::from_secs(4)).unwrap();
    assert_eq!(text, prompt);
    assert!(received.try_recv().is_err());
    let selected = root.list.selected_session().unwrap();
    assert_eq!(selected.id.0, thread.0);
    assert_eq!(selected.cwd.as_deref(), Some(cwd.as_path()));
    assert_eq!(selected.agent, AgentKind::Codex);
    assert!(diff_comments::list(home.path(), &cwd).is_empty());
    assert_eq!(root.fill.status.as_deref(), Some("コメント 2 件を送信しました"));
    root.open_new_thread().unwrap();
    assert_eq!(root.composer.draft, "新規スレッドの下書き");
    supervisor.unsubscribe(subscription);
}

#[test]
fn schedule_automatic_actions_respect_folder_permission_across_reopens() {
    let home = temp_home("folder-permission");
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let action = project_actions::add(&project, "確認", "echo", vec!["ok".into()]).unwrap();
    project_actions::set_when(&project, &action.id, Some("settle")).unwrap();
    let job = hisyocode_core::automation::schedule::add(&home, &project, &action.id, 1, 0).unwrap();
    let open = || {
        let mut row = session("folder-action", "確認", TurnStatus::Completed);
        row.cwd = Some(project.clone());
        let mut root = RootView::with_sessions(vec![row]);
        root.term_base = Some(home.clone());
        root.list.select(0);
        root.sidebar.now_ms = job.next_ms;
        root
    };
    let mut root = open();
    root.poll_schedule();
    assert_eq!(root.pending_confirm.as_ref().unwrap().command, "action.trust");
    assert!(root.last_action.is_none());
    root.handle_key("escape").unwrap();
    let mut root = open();
    root.poll_schedule();
    assert!(root.pending_confirm.is_none());
    root.settle_selected().unwrap();
    root.palette.query = action.id.clone();
    assert!(root.start_project_action().is_err());
    assert!(root.running_actions.is_empty() && root.last_action.is_none());
    assert!(hisyocode_core::automation::schedule::history(&home, &project).unwrap().runs.is_empty());
    assert_eq!(hisyocode_core::automation::schedule::load(&home, &project).jobs[0].next_ms, job.next_ms);
    root.allow_project_actions().unwrap();
    root.confirm_pending().unwrap();
    let mut root = open();
    root.poll_schedule();
    assert!(root.pending_confirm.is_none());
    assert_eq!(root.last_action.take().unwrap().stdout.trim(), "ok");
    root.desktop_services = true;
    root.settle_selected().unwrap();
    assert!(root.last_action.is_none());
    let (_, run) = root.manual_jobs.pop_front().unwrap();
    run().unwrap()(&mut root).unwrap();
    assert_eq!(root.last_action.unwrap().stdout.trim(), "ok");
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(unix)]
#[test]
fn starting_a_running_action_by_label_keeps_the_original_child() {
    let home = temp_home("resident");
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let mut row = session("resident", "確認", TurnStatus::Completed);
    row.cwd = Some(project.clone());
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.term_base = Some(home.clone());
    let action = project_actions::add(&project, "常駐", "sleep", vec!["10".into()]).unwrap();
    root.palette.query = action.id.clone();
    root.start_project_action().unwrap();
    assert!(root.running_actions.is_empty());
    root.confirm_pending().unwrap();
    let first = root.running_actions.values().next().unwrap().id();
    root.palette.query = action.label;
    assert_eq!(root.start_project_action().unwrap_err(), "すでに動いています");
    assert_eq!(root.running_actions.values().next().unwrap().id(), first);
    root.palette.query = action.id;
    root.stop_project_action().unwrap();
    std::fs::remove_dir_all(home).unwrap();
}
