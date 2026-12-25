use super::*;

#[gpui::test]
fn newer_sidebar_snapshot_keeps_new_threads(cx: &mut gpui::TestAppContext) {
    let view = cx.new(|_| {
        let mut root = RootView::new();
        root.desktop_services = true;
        root
    });
    view.update(cx, |root, cx| {
        root.request_sidebar_index(cx);
        root.list.push(crate::root::test_session(
            "new-thread",
            "New thread",
            TurnStatus::Running,
        ));
        root.request_sidebar_index(cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let index = root.sidebar_layout_cache.as_ref().unwrap();
        assert_eq!(index.owned_revision.1, root.list.sidebar_revision);
        assert_eq!(
            index.statuses.get(&ThreadKey::of(&root.list.sessions[0])),
            RowStatus::Running
        );
    });
}

#[test]
fn launched_threads_nest_across_folders_and_roll_up_their_status() {
    let key = |id: &str| ThreadKey(format!("codex/{id}"));
    let sessions = [
        ("main", "/work/app", TurnStatus::Completed),
        ("child", "/work/worktree", TurnStatus::Running),
        ("grandchild", "/work/docs", TurnStatus::WaitingApproval),
        ("neighbor", "/work/worktree", TurnStatus::Completed),
    ].map(|(id, cwd, status)| {
        let mut session = crate::root::test_session(id, id, status);
        session.cwd = Some(cwd.into());
        session
    });
    let mut root = RootView::with_sessions(sessions.to_vec());
    for (child, parent) in [("child", "main"), ("grandchild", "child")] {
        root.sidebar.store.set_launched_by(key(child), Some(key(parent)), 1);
    }
    let index = root.compute_sidebar_index();
    let (sections, parents, children) = &index.layout;
    assert_eq!(parents, &BTreeMap::from([(key("child"), key("main")), (key("grandchild"), key("child"))]));
    assert_eq!(index.membership[&key("grandchild")], index.membership[&key("main")]);
    assert_ne!(index.membership[&key("neighbor")], index.membership[&key("main")]);
    assert!(index.statuses.pending(&key("main")));
    assert!(root.children_open(&key("main"), &children[&key("main")], &index.statuses));
    let folder = index.membership[&key("main")].0.clone();
    assert!(sections.iter().filter(|(id, _, keys)| workspaces::sidebar_group(id) == Some(folder.as_str()) && !keys.is_empty())
        .all(|(id, _, _)| id.ends_with("/active")), "{sections:?}");
    let worktree = index.membership[&key("neighbor")].0.clone();
    root.request_folder_removal(Some(&folder)).unwrap();
    assert_eq!(root.pending_confirm.take().unwrap().thread_keys, [key("main")]);
    root.request_folder_removal(Some(&worktree)).unwrap();
    assert_eq!(root.pending_confirm.take().unwrap().thread_keys, [key("neighbor")]);

    root.sidebar.store.set_pins(&[key("child")], 2);
    let index = root.compute_sidebar_index();
    assert_eq!(index.layout.1, BTreeMap::from([(key("grandchild"), key("child"))]));
    root.sidebar.store.set_pins(&[], 3);
    root.sidebar.store.archive(key("main"), 4);
    let index = root.compute_sidebar_index();
    assert!(!index.layout.1.contains_key(&key("child")));
    assert!(index.layout.0.iter().any(|(id, _, keys)| id != ARCHIVE_SECTION && keys.contains(&key("child"))));
}

#[test]
fn launched_threads_follow_a_switched_parent() {
    use hisyocode_core::providers::provider_switch::{SwitchChain, SwitchSegment};
    let session = |id: &str, agent| {
        let mut session = crate::root::test_session(id, id, TurnStatus::Completed);
        session.agent = agent;
        session
    };
    let anchor = session("anchor", AgentKind::Codex);
    let tail = session("tail", AgentKind::Claude);
    let child = session("child", AgentKind::Codex);
    let [anchor_key, tail_key, child_key] = [&anchor, &tail, &child].map(ThreadKey::of);
    let mut root = RootView::with_sessions(vec![anchor, tail, child]);
    root.provider_switch.store.chains.insert(anchor_key.clone(), SwitchChain {
        anchor: anchor_key.clone(),
        segments: [(&anchor_key, "codex"), (&tail_key, "claude")].into_iter().map(|(key, provider)| SwitchSegment {
            key: key.clone(), provider: provider.into(), model: None, started_at: None,
        }).collect(),
        pending: None,
    });
    root.sidebar.store.set_launched_by(child_key.clone(), Some(tail_key), 1);
    assert_eq!(root.compute_sidebar_index().layout.1.get(&child_key), Some(&anchor_key));
}

#[test]
fn settled_threads_are_only_in_the_done_section_before_archive() {
    let mut root = RootView::with_sessions(vec![crate::root::tests::session(
        "completed",
        "Completed",
        TurnStatus::Completed,
    )]);
    let key = ThreadKey::of(&root.list.sessions[0]);
    root.sidebar.store.settle(key.clone(), 11);

    for mode in [ListMode::Status, ListMode::Project] {
        root.list_mode = mode;
        let sections = root.sidebar_sections();
        let done_index = sections.iter().position(|(id, _, _)| id == DONE_SECTION).unwrap();
        let archive_index = sections.iter().position(|(id, _, _)| id == ARCHIVE_SECTION).unwrap();
        assert_eq!(archive_index, done_index + 1);
        assert_eq!(sections[done_index].1, "完了");
        assert_eq!(sections[done_index].2, [key.clone()]);
        assert!(sections.iter().enumerate().all(|(index, (_, _, keys))| {
            index == done_index || !keys.contains(&key)
        }));
    }
}

#[test]
fn folder_headings_keep_their_order_when_threads_start_and_finish() {
    let row = |id: &str, folder: &str, status| {
        let mut session = crate::root::tests::session(id, id, status);
        session.cwd = Some(format!("/w/{folder}").into());
        session
    };
    for mode in [ListMode::Status, ListMode::Project] {
        let mut previous: Option<Vec<String>> = None;
        for (alpha, beta) in [
            (TurnStatus::Running, TurnStatus::Completed),
            (TurnStatus::Completed, TurnStatus::Running),
            (TurnStatus::Running, TurnStatus::Running),
        ] {
            let mut root = RootView::with_sessions(vec![row("b", "beta", beta), row("a", "alpha", alpha)]);
            root.list_mode = mode;
            root.workspaces.grouped = Some(true);
            let folders: Vec<_> = root.sidebar_sections().into_iter().map(|(id, _, _)| id)
                .filter(|id| workspaces::sidebar_group(id) == Some(id.as_str())).collect();
            assert_eq!(folders.len(), 2, "{folders:?}");
            assert_eq!(*previous.get_or_insert_with(|| folders.clone()), folders);
        }
    }
}

#[test]
fn mcp_archive_uses_desktop_sidebar_and_persists_placement() {
    let home = tempfile::tempdir().unwrap();
    let session = crate::root::tests::session("mcp-archive", "MCP archive", TurnStatus::Completed);
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.sidebar = crate::sidebar::Sidebar::load_from(home.path().to_owned());
    root.sidebar.start_background_saves();
    root.settings.phone_sidebar = hisyocode_server::phone::phone_sidebar::PhoneSidebar::default();
    let sidebar = root.settings.phone_sidebar.clone();
    let request_key = key.clone();
    let request = std::thread::spawn(move || sidebar.edit_mcp_archive(request_key, false));
    while !request.is_finished() {
        root.apply_phone_sidebar_edits();
        std::thread::park_timeout(std::time::Duration::from_millis(1));
    }
    request.join().unwrap().unwrap();
    assert!(root.is_archived_thread(&key));
    let saved = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
    assert!(matches!(saved.threads[&key].placement,
        hisyocode_core::threads::Placement::Archived { .. }));
}

#[test]
fn mcp_archive_returns_running_warning_without_archiving() {
    let home = tempfile::tempdir().unwrap();
    let session = crate::root::tests::session("mcp-running", "作業中", TurnStatus::Running);
    let key = ThreadKey::of(&session);
    let mut root = RootView::with_sessions(vec![session]);
    root.sidebar = crate::sidebar::Sidebar::load_from(home.path().to_owned());
    root.sidebar.start_background_saves();
    root.settings.phone_sidebar = hisyocode_server::phone::phone_sidebar::PhoneSidebar::default();
    let sidebar = root.settings.phone_sidebar.clone();
    let request_key = key.clone();
    let request = std::thread::spawn(move || sidebar.edit_mcp_archive(request_key, false));
    while !request.is_finished() {
        root.apply_phone_sidebar_edits();
        std::thread::park_timeout(std::time::Duration::from_millis(1));
    }
    let error = request.join().unwrap().unwrap_err();
    assert!(error.contains("作業中"), "{error}");
    assert!(!root.is_archived_thread(&key));
    assert!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads.get(&key)
        .is_none_or(|meta| !matches!(meta.placement, hisyocode_core::threads::Placement::Archived { .. })));
}
