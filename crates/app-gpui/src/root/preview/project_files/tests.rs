use super::*;

#[gpui::test]
fn right_panel_preferences_survive_thread_switch_and_restart(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::{session::TurnStatus, threads::ThreadKey, ui_prefs};
    use super::super::tests::session;

    let home = super::super::tests::temp_home("right-panel-prefs");
    let (view, cx) = cx.add_window_view(|_, _| {
        let sessions = ["one", "two"].map(|id| {
            let mut row = session(id, id, TurnStatus::Completed);
            row.cwd = Some(home.join(id));
            row
        });
        let mut root = RootView::with_sessions(sessions.into());
        root.fill.prefs = ui_prefs::load(&home);
        root.start_state_writer(home.clone());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Subagents);
        root
    });
    cx.simulate_resize(gpui::size(px(1400.), px(800.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let start = cx.debug_bounds("right-panel-resize").unwrap().center();
    let end = gpui::point(start.x - px(80.), start.y);
    cx.simulate_event(gpui::MouseDownEvent { position: start, click_count: 1, ..Default::default() });
    cx.simulate_event(gpui::MouseMoveEvent {
        position: end, pressed_button: Some(MouseButton::Left), ..Default::default()
    });
    cx.simulate_event(gpui::MouseUpEvent { position: end, click_count: 1, ..Default::default() });
    view.update(cx, |root, _| {
        root.select_key(&ThreadKey::of(&root.list.sessions[1]));
        assert_eq!(root.panel_tab(), Some(PanelTab::Subagents));
        assert_eq!(root.right_panel_width(1000.), 440.);
        assert_eq!(root.right_panel_width(450.), MIN_WIDTH);
        drop(root.state_writer.take());
    });

    let mut restored = RootView::with_sessions(Vec::new());
    restored.fill.prefs = ui_prefs::load(&home);
    assert_eq!(restored.panel_tab(), Some(PanelTab::Subagents));
    assert_eq!(restored.right_panel_width(1000.), 440.);
    restored.start_state_writer(home.clone());
    restored.toggle_right_panel();
    drop(restored.state_writer.take());
    restored.fill.prefs = ui_prefs::load(&home);
    assert_eq!(restored.panel_tab(), None);
    restored.toggle_right_panel();
    assert_eq!(restored.panel_tab(), Some(PanelTab::Subagents));
    assert_eq!(restored.right_panel_width(1000.), 440.);
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn project_git_repos_config_switches_file_tree_and_ignores_excluded_paths(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::project::project_repos::{self, ProjectRepos};
    let dirs = tempfile::tempdir().unwrap();
    let main = dirs.path().join("main");
    let extra = dirs.path().join("extra");
    std::fs::create_dir(&main).unwrap();
    std::fs::create_dir(&extra).unwrap();
    std::fs::write(main.join("main.txt"), "main").unwrap();
    std::fs::write(extra.join("extra.txt"), "extra").unwrap();
    project_repos::save(&main, &ProjectRepos {
        roots: vec![main.display().to_string(), extra.display().to_string(), "excluded".into()],
        exclude: vec!["excluded".into()],
    }).unwrap();
    let mut session = super::super::tests::session("configured-repos", "ファイル", hisyocode_core::session::TurnStatus::Completed);
    session.cwd = Some(main.clone());
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session]);
        root.term_base = Some(dirs.path().to_owned());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    view.update(cx, |root, cx| {
        assert!(root.refresh.frame.repo_roots.is_none());
        root.refresh_frame(cx);
    });
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let check = |root: &RootView, cwd: &Path, file: &str| {
        let tree = root.project_files.active.as_ref().unwrap();
        assert_eq!(tree.root.as_ref().unwrap().as_deref(), Some(cwd));
        assert!(tree.rows.iter().any(|row| row.path == Path::new(file)));
    };
    view.read_with(cx, |root, _| check(root, &main, "main.txt"));
    let switch = cx.debug_bounds("files-repo-switch").unwrap().center();
    cx.simulate_click(switch, gpui::Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |root, _| check(root, &extra, "extra.txt"));
    cx.simulate_click(switch, gpui::Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |root, _| check(root, &main, "main.txt"));
}

#[cfg(unix)]
#[gpui::test]
fn a_failed_read_keeps_the_rows_and_only_changes_redraw_the_panel(cx: &mut gpui::TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join("src");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("one.rs"), "").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session = super::super::tests::session("rows", "ファイル", hisyocode_core::session::TurnStatus::Completed);
        session.cwd = Some(home.path().to_path_buf());
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    view.update(cx, |root, _| root.project_files.active.as_mut().unwrap().expand("src".into()));
    let read = |cx: &mut gpui::VisualTestContext| {
        view.update(cx, |root, cx| {
            root.project_files.active.as_mut().unwrap().refresh = true;
            root.sync_project_files(cx);
        });
        cx.run_until_parked();
    };
    let paths = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        root.project_files.active.as_ref().unwrap().rows.iter()
            .map(|row| project_files::relative_label(&row.path)).collect::<Vec<_>>()
    });
    read(cx);
    assert_eq!(paths(cx), ["src", "src/one.rs"]);
    let count = super::super::root_regions::NotifyCount::watch(&view, cx);
    read(cx);
    assert_eq!(count.take(), (0, 0));
    std::fs::write(folder.join("two.rs"), "").unwrap();
    read(cx);
    assert_eq!(count.take(), (0, 1));
    assert_eq!(paths(cx), ["src", "src/one.rs", "src/two.rs"]);

    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
    read(cx);
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(paths(cx), ["src", "src/one.rs", "src/two.rs"]);
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("project-files-error").is_some());
    read(cx);
    view.read_with(cx, |root, _| {
        assert!(root.project_files.active.as_ref().unwrap().listings.values().all(|listing| listing.error.is_none()));
    });
    std::fs::remove_dir_all(&folder).unwrap();
    read(cx);
    assert!(paths(cx).is_empty());
}

#[gpui::test]
fn project_file_filter_orders_ready_rows_and_blocks_stale_activation(cx: &mut gpui::TestAppContext) {
    use super::super::tests::session;
    use hisyocode_core::session::TurnStatus;

    let home = tempfile::tempdir().unwrap();
    let clock = cx.executor();
    let view = cx.new(|_| {
        let mut session = session("filter", "検索", TurnStatus::Completed);
        session.cwd = Some(home.path().to_path_buf());
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root.focus_file_filter();
        let mut tree = Tree::new(root.file_project().unwrap(), 1);
        tree.index.data = Some(Arc::new(SearchIndex {
            files: vec!["a-first.rs".into(), "src/second.rs".into(), "second.rs".into(), "a-second.rs".into()],
            ..Default::default()
        }));
        root.project_files.active = Some(tree);
        root
    });
    view.update(cx, |root, cx| {
        root.set_project_file_query("first".into());
        root.sync_project_file_rank(cx);
    });
    cx.run_until_parked();
    clock.advance_clock(Duration::from_millis(40));
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        let tree = root.project_files.active.as_ref().unwrap();
        let (id, generation) = (tree.id, tree.rank_generation);
        assert_eq!(tree.rows[0].path, Path::new("a-first.rs"));
        root.set_project_file_query("second.rs".into());
        root.sync_project_file_rank(cx);
        assert!(!root.current_project_file_rows(id, generation));
        assert!(root.project_files_key("enter").unwrap().is_ok());
        assert!(!root.file_preview_visible());
    });
    cx.run_until_parked();
    clock.advance_clock(Duration::from_millis(40));
    cx.run_until_parked();
    view.update(cx, |root, _| {
        let tree = root.project_files.active.as_ref().unwrap();
        let ordered: Vec<_> = tree.rows.iter().map(|entry| entry.path.as_path()).collect();
        assert_eq!(ordered, [Path::new("second.rs"), Path::new("src/second.rs"), Path::new("a-second.rs")]);
    });
}

#[gpui::test]
fn project_file_content_search_opens_line_and_inserts_reference(cx: &mut gpui::TestAppContext) {
    use super::super::tests::session;
    use hisyocode_core::session::TurnStatus;

    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("notes.txt"), "first line\nDistinctive needle here\nlast line\n").unwrap();
    std::fs::write(home.path().join("other.txt"), "needle second\n").unwrap();
    let (view, cx) = cx.add_window_view(|_, cx| {
        let mut row = session("content-search", "本文検索", TurnStatus::Completed);
        row.cwd = Some(home.path().to_path_buf());
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root.focus_file_filter();
        root.sync_project_files(cx);
        root
    });
    cx.simulate_resize(gpui::size(px(1400.), px(900.)));
    view.update(cx, |root, cx| {
        root.set_project_file_search_mode(FileSearchMode::Content, cx);
        root.set_project_file_query("needle".into());
        root.sync_project_file_rank(cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(80));
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("project-file-hit-0").is_some());
    let first = cx.debug_bounds("project-file-hit-0").unwrap();
    let second = cx.debug_bounds("project-file-hit-1").unwrap();
    assert!(first.size.height >= px(46.));
    assert!(second.origin.y >= first.bottom());

    view.update(cx, |root, cx| {
        let tree = root.project_files.active.as_mut().unwrap();
        assert_eq!(tree.content_hits.len(), 2);
        tree.selected_hit = Some(1);
        tree.refresh_search();
        assert_eq!(tree.content_hits.len(), 2);
        assert_eq!(tree.selected_hit, Some(1));
        root.sync_project_file_rank(cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(80));
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let tree = root.project_files.active.as_ref().unwrap();
        assert_eq!(tree.selected_hit, Some(1));
        assert_eq!(tree.content_hits[1].path, Path::new("other.txt"));
    });

    let hit = cx.debug_bounds("project-file-hit-0").unwrap().center();
    cx.simulate_click(hit, gpui::Modifiers::default());
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }
    assert!(cx.debug_bounds("file-preview-target").is_some());
    view.read_with(cx, |root, _| {
        assert_eq!(root.file_view().unwrap().path, home.path().join("notes.txt"));
        assert!(root.file_view().unwrap().text.contains("Distinctive needle here"));
    });

    let insert = cx.debug_bounds("project-file-hit-insert-0").unwrap().center();
    cx.simulate_click(insert, gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        assert!(root.composer.draft.contains("notes.txt:2"));
    });
}

#[test]
fn inserts_relative_file_path_into_existing_composer_draft() {
    let mut root = RootView::with_sessions(Vec::new());
    root.composer.set_draft("確認して");
    root.focus = Focus::Files;
    root.insert_project_file(&PathBuf::from("src").join("space name.rs"));
    assert_eq!(root.composer.draft, "確認して src/space name.rs");
    assert_eq!(root.focus, Focus::Composer);
}
