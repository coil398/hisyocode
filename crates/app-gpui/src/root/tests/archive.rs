use super::*;

#[test]
fn settle_range_and_toast_and_drop() {
    let mut root = RootView::with_sessions(vec![
        session("a", "one", TurnStatus::Completed),
        session("b", "two", TurnStatus::Completed),
    ]);
    root.sidebar.now_ms = 1_000;
    root.list.select(0);
    root.handle_key("shift-down").unwrap();
    assert_eq!(root.marked.len(), 2);
    root.dispatch("thread.settleRange").unwrap();
    assert_eq!(root.sidebar.sections(&root.list.sessions).settled.len(), 2);
    let toast = root.sidebar.visible_toast().expect("toast");
    assert!(toast.message.contains("完了"));
    root.sidebar.now_ms = 1_000 + crate::sidebar::TOAST_MS;
    assert!(root.sidebar.visible_toast().is_none());
    root.dispatch("thread.undo").unwrap();
    assert!(root.sidebar.sections(&root.list.sessions).settled.is_empty());
    let key = ThreadKey::of(&root.list.sessions[0]);
    root.sidebar.drop_keys(&root.list.sessions, &[key.clone()], crate::sidebar::DropTarget::Section("pinned".into())).unwrap();
    assert_eq!(root.sidebar.sections(&root.list.sessions).pinned, vec![key]);
}

pub(in crate::root) fn worktree_archive_repo(home: &std::path::Path) -> std::path::PathBuf {
    let repo = home.join("repo");
    std::fs::create_dir(&repo).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "core.autocrlf", "false"][..],
        &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "init"],
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    ] {
        let result = hisyocode_core::sys::cmd("git").args(args).current_dir(&repo).output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    }
    repo
}

#[gpui::test]
fn archive_running_or_waiting_confirms_and_normal_thread_archives_immediately(cx: &mut gpui::TestAppContext) {
    let running = session("archive-running", "処理中の会話", TurnStatus::Running);
    let waiting = session("archive-waiting", "確認中の会話", TurnStatus::WaitingApproval);
    let mut question = session("archive-question", "質問のある会話", TurnStatus::WaitingApproval);
    question.pending_approvals.push(hisyocode_core::session::ApprovalRequest {
        kind: hisyocode_core::session::ApprovalKind::UserInput, detail: "どちらにしますか？".into(),
        requested_at: None, call_id: "question".into(),
    });
    let done = session("archive-normal", "別の会話", TurnStatus::Completed);
    let keys: Vec<_> = [&running, &waiting, &question, &done].into_iter().map(ThreadKey::of).collect();
    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(vec![running, waiting, question, done]));
    view.update(cx, |root, _| root.archive_keys(&keys[..3]).unwrap());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let confirm = cx.debug_bounds("confirm-yes").unwrap().center();
    view.update(cx, |root, _| {
        let detail = &root.pending_confirm.as_ref().unwrap().detail;
        assert!(detail.contains("処理中の会話（作業中）"), "{detail}");
        assert!(detail.contains("確認中の会話（承認を待っています）"), "{detail}");
        assert!(detail.contains("質問のある会話（回答を待っています）"), "{detail}");
    });
    cx.simulate_keystrokes("escape");
    view.update(cx, |root, _| {
        assert!(root.pending_confirm.is_none());
        assert!(keys.iter().all(|key| !root.is_archived_thread(key)));
        root.archive_keys(&keys[..3]).unwrap();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_click(confirm, gpui::Modifiers::default());
    view.update(cx, |root, _| {
        assert!(keys[..3].iter().all(|key| root.is_archived_thread(key)));
        root.archive_keys(&keys[3..]).unwrap();
        assert!(root.pending_confirm.is_none());
        assert!(root.is_archived_thread(&keys[3]));
    });
}

#[test]
fn archive_and_pin_actions_preserve_host_pin_changes_on_palette_drop() {
    let home = tempfile::tempdir().unwrap();
    let rows: Vec<_> = ["p1", "p2", "p3"].into_iter().map(|id| session(id, id, TurnStatus::Completed)).collect();
    let keys: Vec<_> = rows.iter().map(ThreadKey::of).collect();
    let mut root = RootView::with_sessions(rows);
    root.sidebar = Sidebar::load_from(home.path().to_owned());
    for key in &keys {
        root.sidebar.pin(&root.list.sessions, key).unwrap();
    }
    root.select_key(&keys[2]);
    root.dispatch("thread.pinDrag").unwrap();
    root.select_key(&keys[0]);
    threads::MetaStore::update_pin(home.path(), keys[0].clone(), threads::ThreadPin::Unpin, root.sidebar.now_ms).unwrap();
    root.dispatch("thread.pinDrop").unwrap();
    let saved = threads::MetaStore::load(home.path()).unwrap();
    assert!(saved.threads.get(&keys[0]).is_none_or(|meta| meta.pin.is_none()));
    assert_eq!(saved.threads[&keys[1]].pin, Some(1));
    assert_eq!(saved.threads[&keys[2]].pin, Some(2));
}

#[test]
fn archive_closed_pr_keeps_processed_conversation_when_setting_changes() {
    use hisyocode_core::git::prlink::{LinkKind, PrLink, PrState};
    use hisyocode_core::ui_prefs::ClosedPrAction;
    let home = tempfile::tempdir().unwrap();
    let row = session("closed-pr", "会話", TurnStatus::Completed);
    let key = ThreadKey::of(&row);
    let mut root = RootView::with_sessions(vec![row]);
    root.set_worktree_test_home(home.path());
    root.sidebar.store.link(key.clone(), PrLink {
        kind: LinkKind::Pr, state: PrState::Closed, number: 1, url: "https://example.org/pull/1".into(), title: None,
    }, root.sidebar.now_ms);
    root.set_closed_pr_action(ClosedPrAction::Keep).unwrap();
    assert_eq!(root.sidebar.store.threads[&key].placement, threads::Placement::Active);
    root.set_closed_pr_action(ClosedPrAction::Settle).unwrap();
    assert!(matches!(root.sidebar.store.threads[&key].placement, threads::Placement::Settled { .. }));
    root.set_closed_pr_action(ClosedPrAction::Archive).unwrap();
    assert!(!root.is_archived_thread(&key));
}

#[test]
fn archive_closed_pr_waits_for_running_approval_and_child_and_preserves_undo() {
    use hisyocode_core::git::prlink::{LinkKind, PrLink, PrState};
    use hisyocode_core::ui_prefs::ClosedPrAction;

    let running = session("pr-running", "作業中", TurnStatus::Running);
    let waiting = session("pr-waiting", "確認待ち", TurnStatus::WaitingApproval);
    let mut pending = session("pr-pending", "承認要求あり", TurnStatus::Completed);
    pending.pending_approvals.push(hisyocode_core::session::ApprovalRequest {
        kind: hisyocode_core::session::ApprovalKind::UserInput, detail: "確認".into(),
        requested_at: None, call_id: "approval".into(),
    });
    let pinned = session("pr-pinned", "ピン", TurnStatus::Completed);
    let parent = session("pr-parent", "親", TurnStatus::Completed);
    let mut child = session("pr-child", "子", TurnStatus::Running);
    child.parent = Some(parent.id.clone());
    let other = session("pr-other", "ユーザー操作", TurnStatus::Completed);
    let keys: Vec<_> = [&running, &waiting, &pending, &pinned, &parent].into_iter().map(ThreadKey::of).collect();
    let other_key = ThreadKey::of(&other);
    let mut root = RootView::with_sessions(vec![running, waiting, pending, pinned, parent, child, other]);
    root.fill.prefs.closed_pr_action = ClosedPrAction::Archive;
    for key in &keys {
        root.sidebar.store.link(key.clone(), PrLink {
            kind: LinkKind::Pr, state: PrState::Closed, number: 1,
            url: "https://example.org/pull/1".into(), title: None,
        }, root.sidebar.now_ms);
    }
    root.sidebar.store.pin(keys[3].clone(), root.sidebar.now_ms);
    root.sidebar.pin(&root.list.sessions, &other_key).unwrap();
    root.apply_closed_pr_action();
    assert!(keys.iter().all(|key| !root.is_archived_thread(key)));

    for row in &mut root.list.sessions {
        row.turns.last_mut().unwrap().status = TurnStatus::Completed;
        row.pending_approvals.clear();
    }
    root.apply_closed_pr_action();
    assert!(keys.iter().enumerate().all(|(index, key)| root.is_archived_thread(key) == (index != 3)));
    root.sidebar.undo().unwrap();
    assert!(root.sidebar.store.threads.get(&other_key).is_none_or(|meta| meta.pin.is_none()));
    assert!(root.is_archived_thread(&keys[0]));
    root.sidebar.store.unpin(keys[3].clone(), root.sidebar.now_ms);
    root.apply_closed_pr_action();
    assert!(root.is_archived_thread(&keys[3]));
}

#[test]
fn archive_closed_pr_checks_active_provider_and_children_but_updates_the_anchor() {
    use hisyocode_core::git::prlink::{LinkKind, PrLink, PrState};
    use hisyocode_core::providers::provider_switch::{SwitchChain, SwitchSegment};
    let anchor = session("pr-anchor", "元の会話", TurnStatus::Completed);
    let mut active = session("pr-active", "切り替え先", TurnStatus::Running);
    active.agent = AgentKind::Codex;
    let mut child = session("pr-active-child", "子の会話", TurnStatus::Running);
    child.parent = Some(active.id.clone());
    let key = ThreadKey::of(&anchor);
    let active_key = ThreadKey::of(&active);
    let child_key = ThreadKey::of(&child);
    let segments = [&anchor, &active].into_iter().map(|row| SwitchSegment {
        key: ThreadKey::of(row), provider: row.agent.runtime_name().into(), model: None, started_at: None,
    }).collect();
    let mut root = RootView::with_sessions(vec![anchor, active, child]);
    root.provider_switch.store.chains.insert(key.clone(), SwitchChain { anchor: key.clone(), segments, pending: None });
    root.fill.prefs.closed_pr_action = hisyocode_core::ui_prefs::ClosedPrAction::Archive;
    root.sidebar.store.link(key.clone(), PrLink {
        kind: LinkKind::Pr, state: PrState::Closed, number: 1,
        url: "https://example.org/pull/1".into(), title: None,
    }, root.sidebar.now_ms);
    root.apply_closed_pr_action();
    assert!(!root.is_archived_thread(&key));

    let active_index = root.list.index_of(&active_key).unwrap();
    root.list.sessions[active_index].turns[0].status = TurnStatus::WaitingApproval;
    root.apply_closed_pr_action();
    assert!(!root.is_archived_thread(&key));

    root.list.sessions[active_index].turns[0].status = TurnStatus::Completed;
    root.apply_closed_pr_action();
    assert!(!root.is_archived_thread(&key));
    let child_index = root.list.index_of(&child_key).unwrap();
    root.list.sessions[child_index].turns[0].status = TurnStatus::Completed;
    root.apply_closed_pr_action();
    assert!(root.is_archived_thread(&key));
    assert!(!root.is_archived_thread(&active_key));
    root.sidebar.unarchive(&root.list.sessions, &key).unwrap();
    // Re-evaluating persisted metadata also leaves the restored conversation active.
    root.apply_closed_pr_action();
    assert!(!root.is_archived_thread(&key));
}

#[gpui::test]
fn archive_failed_git_check_confirms_after_background_job(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let repo = worktree_archive_repo(home.path());
    let path = worktrees::create_worktree(&repo, "broken", &home.path().join(".hisyocode")).unwrap();
    std::fs::remove_file(path.join(".git")).unwrap();
    let mut row = session("archive-broken", "変更", TurnStatus::Completed);
    row.cwd = Some(path);
    let key = ThreadKey::of(&row);
    let other = session("archive-other", "別の会話", TurnStatus::Running);
    let other_key = ThreadKey::of(&other);
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![row, other]);
        root.term_base = Some(home.path().into());
        root.desktop_services = true;
        root
    });
    view.update(cx, |root, cx| {
        root.archive_keys(std::slice::from_ref(&key)).unwrap();
        assert!(root.pending_confirm.is_none());
        assert!(!root.is_archived_thread(&key));
        root.select_key(&other_key);
        root.archive_keys(std::slice::from_ref(&other_key)).unwrap();
        root.drive_local_jobs(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, _| {
        assert_eq!(root.pending_confirm.as_ref().unwrap().thread_keys, [other_key.clone()]);
        root.dispatch("palette.close").unwrap();
        let pending = root.pending_confirm.as_ref().unwrap();
        assert_eq!(pending.thread_keys, [key.clone()]);
        assert!(pending.detail.contains("変更の有無を確認できませんでした"));
        assert!(!root.is_archived_thread(&key));
        root.dispatch("palette.close").unwrap();
        assert!(!root.is_archived_thread(&key));
    });
}

#[gpui::test]
fn thread_actions_archive_shared_worktree_is_visible_only_to_recorded_threads(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let repo = worktree_archive_repo(home.path());
    let path = worktrees::create_worktree(&repo, "topic", &home.path().join(".hisyocode")).unwrap();
    let commit = hisyocode_core::sys::cmd("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "local"])
        .current_dir(&path).output().unwrap();
    assert!(commit.status.success(), "{}", String::from_utf8_lossy(&commit.stderr));
    std::fs::write(path.join("work.txt"), "unfinished change\n").unwrap();
    let mut archived = session("archive-worktree", "作業", TurnStatus::Completed);
    archived.cwd = Some(path.clone());
    let key = ThreadKey::of(&archived);
    let mut shared = session("shared-archive-worktree", "同じ worktree の会話", TurnStatus::Completed);
    shared.cwd = Some(path.join("subfolder"));
    let shared_key = ThreadKey::of(&shared);
    let other = session("another-worktree-thread", "別の会話", TurnStatus::Completed);
    let other_key = ThreadKey::of(&other);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![archived, shared, other]);
        root.term_base = Some(home.path().into());
        root.sidebar = Sidebar::load_from(home.path().into());
        root.fill.prefs.worktree_cleanup = Default::default();
        root
    });
    view.update(cx, |root, cx| {
        root.sidebar.store.archive(shared_key.clone(), 0);
        root.select_key(&key);
        root.archive_keys(std::slice::from_ref(&key)).unwrap();
        let (_, inspect) = root.local_jobs.pop().unwrap();
        inspect().unwrap()(root).unwrap();
        let warning = &root.pending_confirm.as_ref().unwrap().detail;
        assert!(warning.contains("未コミットの変更 1 件"));
        assert!(warning.contains("未プッシュのコミット 1 件"));
        root.dispatch("palette.close").unwrap();
        assert!(!root.is_archived_thread(&key));
        root.archive_keys(std::slice::from_ref(&key)).unwrap();
        let (_, inspect) = root.local_jobs.pop().unwrap();
        inspect().unwrap()(root).unwrap();
        root.confirm_pending().unwrap();
        assert!(path.exists());
        root.select_key(&other_key);
        root.drive_worktree_checks();
        assert!(!path.exists());
        let record = &root.archived_worktrees[&key.0];
        assert!(record.had_changes);
        assert_eq!(record.shared_thread_ids, [shared_key.0.clone()]);
        let recreated = worktrees::create_worktree(&repo, "topic", &home.path().join(".hisyocode")).unwrap();
        let mut newcomer = session("reused-path", "新しい会話", TurnStatus::Completed);
        newcomer.cwd = Some(recreated.clone());
        let newcomer_key = ThreadKey::of(&newcomer);
        root.list.sessions.push(newcomer);
        root.select_key(&newcomer_key);
        assert_eq!(root.displayed_key(), Some(newcomer_key));
        assert!(root.render_archived_worktree_banner(cx).is_none());
        root.select_key(&shared_key);
        assert_eq!(root.dispatch("worktree.restore").unwrap_err(), "worktree を使用中の会話があります");
        assert!(!recreated.join("work.txt").exists());
        worktrees::remove_managed(&home.path().join(".hisyocode"), &recreated).unwrap();
        root.list.sessions.pop();
        root.select_key(&shared_key);
        assert_eq!(root.displayed_key(), Some(shared_key.clone()));
        assert!(root.render_archived_worktree_banner(cx).is_some());
        root.dispatch("worktree.showArchivedDiff").unwrap();
        root.sync_file_preview(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert_eq!(root.panel_tab(), Some(right_panel::PanelTab::Diff));
        assert!(root.archived_worktree_in_panel());
        assert!(root.file_view().unwrap().text.contains("+unfinished change"));
        let diff = root.file_view().unwrap().path.clone();
        assert!(diff.exists());
        root.dispatch("worktree.restore").unwrap();
        assert!(root.archived_worktrees.is_empty());
        assert!(root.archived_worktree_previews.is_empty());
        assert!(!root.archived_worktree_in_panel());
        assert!(root.file_view().is_none());
        assert!(!diff.exists());
        assert!(root.render_archived_worktree_banner(cx).is_none());
        assert_eq!(root.fill.status.as_deref(), Some("worktree を復元しました"));
    });
    assert_eq!(std::fs::read_to_string(path.join("work.txt")).unwrap(), "unfinished change\n");
}

#[test]
fn thread_actions_archive_restore_refuses_worktree_in_use_by_snoozed_thread() {
    let home = tempfile::tempdir().unwrap();
    let repo = worktree_archive_repo(home.path());
    let base = home.path().join(".hisyocode");
    let path = worktrees::create_worktree(&repo, "topic", &base).unwrap();
    std::fs::write(path.join("work.txt"), "archived change").unwrap();
    let mut archived = session("archive-worktree", "作業", TurnStatus::Completed);
    archived.cwd = Some(path.clone());
    let key = ThreadKey::of(&archived);
    let record = worktrees::archive_worktree(home.path(), &key.0, &path, &Location::Native, 0).unwrap().unwrap();
    let path = worktrees::create_worktree(&repo, "topic", &base).unwrap();
    let mut other = session("active-thread", "使用中", TurnStatus::Completed);
    other.cwd = Some(path.join("subfolder"));
    let other_key = ThreadKey::of(&other);
    let mut root = RootView::with_sessions(vec![archived, other]);
    root.term_base = Some(home.path().into());
    root.sidebar = Sidebar::load_from(home.path().into());
    root.sidebar.store.snooze(other_key, root.sidebar.now_ms + 60_000, root.sidebar.now_ms);
    root.sidebar.store.archive(key.clone(), 0);
    root.reload_archived_worktrees(vec![record.clone()]);
    root.select_key(&key);
    assert_eq!(root.dispatch("worktree.restore").unwrap_err(), "worktree を使用中の会話があります");
    assert!(!path.join("work.txt").exists());
    assert_eq!(worktrees::load_archived_worktree(home.path(), &key.0), Some(record));
}

#[test]
fn thread_actions_worktree_cleanup_keeps_settled_thread_with_new_activity() {
    let home = tempfile::tempdir().unwrap();
    let repo = worktree_archive_repo(home.path());
    let path = worktrees::create_worktree(&repo, "topic", &home.path().join(".hisyocode")).unwrap();
    let mut resumed = session("resumed", "作業", TurnStatus::Completed);
    resumed.cwd = Some(path.clone());
    resumed.updated_at = Some(21);
    let key = ThreadKey::of(&resumed);
    let mut root = RootView::with_sessions(vec![resumed]);
    root.term_base = Some(home.path().into());
    root.sidebar = Sidebar::load_from(home.path().into());
    root.sidebar.now_ms = 10 * 86_400_000;
    root.sidebar.store.settle(key.clone(), 20);
    assert!(root.sidebar.sections(&root.list.sessions).active.contains(&key));
    root.dispatch("worktree.cleanup").unwrap();
    assert!(path.is_dir());
    assert!(worktrees::list_archived_worktrees(home.path()).is_empty());
}

#[test]
fn thread_actions_worktree_cleanup_protects_idle_threads_additional_folder() {
    use hisyocode_core::agent::{FakeScript, StartParams};

    let home = tempfile::tempdir().unwrap();
    let repo = worktree_archive_repo(home.path());
    let base = home.path().join(".hisyocode");
    let shared = worktrees::create_worktree(&repo, "shared", &base).unwrap();
    let saved = worktrees::create_worktree(&repo, "saved", &base).unwrap();
    let unused = worktrees::create_worktree(&repo, "unused", &base).unwrap();
    let mut root = RootView::new();
    root.live = LivePanel::fake(FakeScript::new("shared-folder"));
    let supervisor = root.live.supervisor_handle().unwrap();
    let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
        project: None,
        cwd: repo.clone(), additional_folders: vec![shared.to_str().unwrap().into()],
        side_session: false, account_profile: None, model: None, effort: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
        service_tier: None, location: Location::Native,
    }).unwrap();
    assert!(!queue_thread_busy(supervisor.status(&thread).unwrap()));
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        folder: repo.to_str().unwrap().into(), additional_folders: vec![saved.to_str().unwrap().into()],
        ..Default::default()
    });
    let sessions: Vec<_> = [
        ("shared", shared.clone()), ("saved", saved.clone()), ("unused", unused.clone()),
        (&thread.0, repo.clone()), ("saved-workspace-thread", repo),
    ].into_iter().map(|(id, path)| {
            let mut thread = session(id, id, TurnStatus::Completed);
            thread.cwd = Some(path);
            thread
        }).collect();
    let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
    root.list = SessionList::new(sessions);
    root.term_base = Some(home.path().into());
    root.sidebar = Sidebar::load_from(home.path().into());
    root.sidebar.now_ms = 10 * 86_400_000;
    for key in &keys[..3] {
        root.sidebar.store.archive(key.clone(), 20);
    }
    root.sidebar.store.pin(keys[3].clone(), 20);
    root.workspaces.threads.insert(keys[4].clone(), 1);
    root.dispatch("worktree.cleanup").unwrap();
    assert!(shared.is_dir() && saved.is_dir());
    assert!(!unused.exists());
    assert!(worktrees::load_archived_worktree(home.path(), &keys[0].0).is_none());
}

#[test]
fn thread_actions_worktree_cleanup_keeps_pinned_and_shared_active_worktrees() {
    let home = tempfile::tempdir().unwrap();
    let repo = worktree_archive_repo(home.path());
    let base = home.path().join(".hisyocode");
    let pinned = worktrees::create_worktree(&repo, "pin", &base).unwrap();
    let old = worktrees::create_worktree(&repo, "old", &base).unwrap();
    let shared = worktrees::create_worktree(&repo, "shared", &base).unwrap();
    std::fs::create_dir(shared.join("subfolder")).unwrap();
    let sessions: Vec<_> = [
        ("pinned", pinned.clone()), ("archived", old.clone()),
        ("active", shared.join("subfolder")), ("archived-shared", shared.clone()),
    ].into_iter().map(|(id, path)| {
        let mut thread = session(id, id, TurnStatus::Completed);
        thread.cwd = Some(path);
        thread
    }).collect();
    let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
    let mut root = RootView::with_sessions(sessions);
    root.term_base = Some(home.path().into());
    root.sidebar = Sidebar::load_from(home.path().into());
    root.fill.prefs.worktree_cleanup = Default::default();
    root.sidebar.now_ms = 10 * 86_400_000;
    for index in [0, 1, 3] {
        root.sidebar.store.archive(keys[index].clone(), 20);
    }
    root.sidebar.store.pin(keys[0].clone(), 20);
    root.dispatch("worktree.cleanup").unwrap();
    assert!(pinned.is_dir() && shared.is_dir());
    assert!(!old.exists());
    assert_eq!(root.archived_worktrees.keys().collect::<Vec<_>>(), [&keys[1].0]);
    assert_eq!(root.fill.status.as_deref(), Some("worktree を 1 件保管して片づけました"));
}

#[test]
fn archive_toast_disappears_when_switching_threads() {
    let mut root = RootView::with_sessions(vec![
        session("a", "one", TurnStatus::Completed),
        session("b", "two", TurnStatus::Completed),
    ]);
    root.sidebar.now_ms = 1_000;
    root.list.select(0);
    root.dispatch("thread.archive").unwrap();
    assert!(root.sidebar.visible_toast().is_some());
    let other = ThreadKey::of(&root.list.sessions[1]);
    root.select_key(&other);
    assert!(root.sidebar.visible_toast().is_none());
}

#[test]
fn delete_hides_and_undo_restores() {
    let mut root = RootView::with_sessions(vec![session("s", "keep-title", TurnStatus::Completed)]);
    root.list.select(0);
    let key = ThreadKey::of(&root.list.sessions[0]);
    root.dispatch("thread.delete").unwrap();
    let sections = root.sidebar.sections(&root.list.sessions);
    assert!(sections.active.is_empty());
    assert!(sections.pinned.is_empty());
    assert!(sections.working.is_empty());
    root.composer.draft = "hello".into();
    assert_eq!(root.dispatch("composer.send"), Err("このスレッドは削除されています".into()));
    root.dispatch("thread.undo").unwrap();
    assert_eq!(root.sidebar.sections(&root.list.sessions).active, vec![key]);
}
