use super::*;

#[gpui::test]
fn sidebar_header_stays_on_one_line_at_every_width(cx: &mut gpui::TestAppContext) {
    for width in [140_u32, 180, 220, 260, 320] {
        // 幅ごとに描き直す。前の幅の位置を読まないよう、ウィンドウを作り直す。
        let (_view, cx) = cx.add_window_view(move |_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.fill.sidebar.width = width.into();
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        let control_height = cx.update(|window, cx| {
            window.draw(cx).clear();
            crate::theme::CONTROL_H.to_pixels(window.rem_size())
        });
        let search = cx.debug_bounds("sidebar-search").unwrap();
        assert!(search.size.height <= control_height + px(1.), "width {width}: {search:?}");
        // 文字を出すときは 1 行で欄の中に収める（「検/索」と縦に折り返さない）。
        if let Some(label) = cx.debug_bounds("sidebar-search-label") {
            assert!(label.size.height < px(22.), "width {width}: {label:?}");
            assert!(label.right() <= search.right(), "width {width}: {label:?} {search:?}");
        }
    }
}

#[gpui::test]
fn sidebar_drag_clamps_persists_and_resets_on_double_click(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::settings::sidebar_layout::{load, DEFAULT_WIDTH, MAX_WIDTH, MIN_WIDTH};
    let home = temp_home("sidebar-resize");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.fill.sidebar.width = DEFAULT_WIDTH;
        root.term_base = Some(home.clone());
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_resize(size(px(1200.), px(720.)));
    draw(cx);
    for (x, expected) in [(px(850.), MAX_WIDTH), (px(50.), MIN_WIDTH)] {
        let start = cx.debug_bounds("sidebar-resize").unwrap().center();
        let end = gpui::point(x, start.y);
        cx.simulate_event(gpui::MouseDownEvent { position: start, click_count: 1, ..Default::default() });
        cx.simulate_event(gpui::MouseMoveEvent {
            position: end, pressed_button: Some(gpui::MouseButton::Left), ..Default::default()
        });
        cx.simulate_event(gpui::MouseUpEvent { position: end, click_count: 1, ..Default::default() });
        draw(cx);
        assert_eq!(load(&home).width, expected);
        assert_eq!(view.read_with(cx, |root, _| root.fill.sidebar.width), expected);
    }
    let edge = cx.debug_bounds("sidebar-resize").unwrap().center();
    cx.simulate_event(gpui::MouseDownEvent { position: edge, click_count: 2, ..Default::default() });
    assert_eq!(load(&home).width, DEFAULT_WIDTH);
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn collapse_all_restores_each_workspace_and_leaves_outside_threads_visible(cx: &mut gpui::TestAppContext) {
    let home = temp_home("workspace-collapse");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions([("main", "/projects/main"), ("docs", "/projects/docs"), ("outside", "/other")]
            .into_iter().map(|(id, cwd)| {
                let mut row = session(id, id, TurnStatus::Completed);
                row.cwd = Some(cwd.into());
                row
            }).collect());
        root.term_base = Some(home.clone());
        for (name, folder) in [("Main", "/projects/main"), ("Docs", "/projects/docs")] {
            root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
                name: name.into(), folder: folder.into(), ..Default::default()
            });
        }
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_resize(size(px(960.), px(720.)));
    draw(cx);
    let docs = cx.debug_bounds("section-workspace:2").unwrap();
    let point = gpui::point(docs.left() + px(12.), docs.center().y);
    cx.simulate_event(gpui::MouseMoveEvent { position: point, ..Default::default() });
    cx.simulate_click(point, gpui::Modifiers::default());
    draw(cx);
    let visible = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        root.visible_sidebar_keys().into_iter().map(|key| key.0.rsplit('/').next().unwrap().to_owned()).collect::<Vec<_>>()
    });
    assert_eq!(visible(cx), ["main", "outside"]);

    for all_collapsed in [true, false] {
        let toggle = cx.debug_bounds("workspace-collapse-all").unwrap().center();
        cx.simulate_event(gpui::MouseMoveEvent { position: toggle, ..Default::default() });
        cx.simulate_click(toggle, gpui::Modifiers::default());
        draw(cx);
        let expected: &[&str] = if all_collapsed { &["outside"] } else { &["main", "outside"] };
        assert_eq!(visible(cx), expected);
        let saved = hisyocode_core::project::workspaces::Workspaces::load(&home).unwrap();
        assert_eq!(saved.collapsed, BTreeSet::from([2]));
        assert_eq!(saved.all_collapsed, all_collapsed);
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn sidebar_status_headers_toggle_rows_and_show_pending_attention(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut waiting = session("waiting", "Waiting", TurnStatus::WaitingApproval);
        waiting.cwd = Some("/projects/main".into());
        let mut running = session("running", "Running", TurnStatus::Running);
        running.cwd = waiting.cwd.clone();
        let outside = session("outside", "Outside", TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![waiting, running, outside]);
        root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
            name: "Main".into(),
            folder: "/projects/main".into(),
            ..Default::default()
        });
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let point = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_mouse_move(point, None, gpui::Modifiers::default());
        cx.simulate_click(point, gpui::Modifiers::default());
        draw(cx);
    };
    let visible = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        root.visible_sidebar_keys().into_iter()
            .map(|key| key.0).collect::<Vec<_>>()
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    draw(cx);
    assert_eq!(visible(cx), ["codex/running", "codex/waiting", "codex/outside"]);

    click(cx, "section-workspace:1/active");
    assert_eq!(visible(cx), ["codex/running", "codex/outside"]);
    assert!(cx.debug_bounds("section-attention-workspace:1/active").is_some());
    cx.simulate_keystrokes("shift-tab space");
    draw(cx);
    assert_eq!(visible(cx), ["codex/outside"]);
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert_eq!(visible(cx), ["codex/running", "codex/outside"]);

    click(cx, "section-workspace:1");
    assert!(cx.debug_bounds("section-attention-workspace:1").is_some());
    assert_eq!(visible(cx), ["codex/outside"]);
    click(cx, "workspace-heading");
    assert!(cx.debug_bounds("section-attention-workspaces").is_some());
    assert_eq!(visible(cx), ["codex/outside"]);

    click(cx, "section-folder:local:native:/settled");
    assert!(visible(cx).is_empty());
    click(cx, "section-folder:local:native:/settled");
    assert_eq!(visible(cx), ["codex/outside"]);
}

#[gpui::test]
fn archive_is_last_collapsed_and_uses_thread_rows(cx: &mut gpui::TestAppContext) {
    let home = temp_home("archive-sidebar");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut active = session("active", "Active", TurnStatus::Running);
        active.cwd = Some("/projects/main".into());
        let outside = session("outside", "Outside", TurnStatus::Completed);
        let mut old = session("old", "Old archive", TurnStatus::Completed);
        old.cwd = active.cwd.clone();
        old.parent = Some(active.id.clone());
        let new = session("new", "New archive", TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![active, outside, old, new]);
        root.term_base = Some(home.clone());
        root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
            name: "Main".into(),
            folder: "/projects/main".into(),
            ..Default::default()
        });
        let old = ThreadKey("codex/old".into());
        root.sidebar.store.pin(old.clone(), 1);
        root.sidebar.store.archive(old, 2);
        root.sidebar.store.archive(ThreadKey("codex/new".into()), 3);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let point = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_mouse_move(point, None, gpui::Modifiers::default());
        draw(cx);
        cx.simulate_click(point, gpui::Modifiers::default());
        draw(cx);
    };
    let archive_rows = [ThreadKey("codex/new".into()), ThreadKey("codex/old".into())];
    view.update(cx, |root, _| {
        for mode in [ListMode::Project, root.list_mode] {
            root.list_mode = mode;
            let sections = root.sidebar_sections();
            let ((name, _, keys), before_archive) = sections.split_last().unwrap();
            assert_eq!(name, ARCHIVE_SECTION);
            assert_eq!(keys, &archive_rows);
            assert_eq!(before_archive.last().unwrap().0, DONE_SECTION);
            assert!(before_archive.iter().flat_map(|(_, _, keys)| keys).all(|key| !archive_rows.contains(key)));
        }
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    draw(cx);
    let header = cx.debug_bounds("section-archive").unwrap();
    let viewport = view.read_with(cx, |root, _| root.sidebar_scroll.bounds());
    assert!(header.top() > cx.debug_bounds("thread-codex/outside").unwrap().bottom());
    assert_eq!(viewport.bottom() - header.bottom(), crate::theme::SP_3);
    assert!(cx.debug_bounds("section-count-archive-2").is_some());
    assert!(cx.debug_bounds("thread-codex/old").is_none());
    assert!(cx.debug_bounds("thread-codex/new").is_none());

    click(cx, "section-archive");
    let new = cx.debug_bounds("thread-codex/new").unwrap();
    let old = cx.debug_bounds("thread-codex/old").unwrap();
    assert!(new.top() < old.top());
    assert!(cx.debug_bounds("thread-provider-logo-codex/new").is_some());
    assert!(cx.debug_bounds("thread-title-codex/new").is_some());
    click(cx, "section-folder:local:native:/settled");
    cx.simulate_keystrokes("tab");
    draw(cx);
    cx.simulate_keystrokes("space");
    draw(cx);
    assert!(view.read_with(cx, |root, _| !root.section_open(ARCHIVE_SECTION)
        && !root.visible_sidebar_keys().contains(&archive_rows[0])));
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.section_open(ARCHIVE_SECTION)));
    click(cx, "thread-codex/new");
    assert_eq!(view.read_with(cx, |root, _| root.selected_key()), Some(archive_rows[0].clone()));

    let old = cx.debug_bounds("thread-codex/old").unwrap().center();
    cx.simulate_mouse_move(old, None, gpui::Modifiers::default());
    draw(cx);
    click(cx, "thread.unarchive-codex/old");
    view.read_with(cx, |root, _| {
        assert_eq!(root.selected_key(), Some(archive_rows[0].clone()));
        let sections = root.sidebar_sections();
        assert!(sections.iter().any(|(name, _, keys)| name.starts_with("workspace:1/")
            && keys.contains(&archive_rows[1])));
        assert_eq!(sections.last().unwrap().2, archive_rows[..1]);
    });
    assert!(cx.debug_bounds("section-count-archive-1").is_some());
    let new = cx.debug_bounds("thread-codex/new").unwrap().center();
    cx.simulate_mouse_move(new, None, gpui::Modifiers::default());
    draw(cx);
    click(cx, "thread.delete-codex/new");
    assert!(cx.debug_bounds("section-count-archive-0").is_none());
    assert!(view.read_with(cx, |root, _| !root.visible_sidebar_keys().contains(&archive_rows[0])));

    let mut restarted = RootView::with_sessions(Vec::new());
    restarted.term_base = Some(home.clone());
    restarted.load_workspaces(&home);
    assert!(restarted.section_open(ARCHIVE_SECTION));
    restarted.toggle_sidebar_section(ARCHIVE_SECTION).unwrap();
    restarted.load_workspaces(&home);
    assert!(!restarted.section_open(ARCHIVE_SECTION));
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn archive_palette_command_scrolls_and_search_reveals_the_selected_thread(cx: &mut gpui::TestAppContext) {
    let clock = cx.executor();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut sessions: Vec<_> = (0..40).map(|index| {
            session(&format!("row-{index:02}"), &format!("Row {index}"), TurnStatus::Completed)
        }).collect();
        sessions.push(session("archived", "Archived target", TurnStatus::Completed));
        let mut root = RootView::with_sessions(sessions);
        root.sidebar.store.archive(ThreadKey("codex/archived".into()), 1);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let inside_sidebar = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let item = cx.debug_bounds(selector).unwrap();
        let viewport = view.read_with(cx, |root, _| root.sidebar_scroll.bounds());
        item.top() >= viewport.top() && item.bottom() <= viewport.bottom()
    };
    draw(cx);
    assert!(!inside_sidebar(cx, "section-archive"));

    view.update(cx, |root, cx| {
        root.dispatch("palette.open").unwrap();
        root.type_text("アーカイブを開く");
        cx.notify();
    });
    draw(cx);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(40));
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        root.handle_key("enter").unwrap();
        cx.notify();
    });
    draw(cx);
    assert!(inside_sidebar(cx, "section-archive"));
    assert!(inside_sidebar(cx, "thread-codex/archived"));

    view.update(cx, |root, cx| {
        assert!(root.section_open(ARCHIVE_SECTION));
        root.toggle_sidebar_section(ARCHIVE_SECTION).unwrap();
        root.sidebar_scroll.set_offset(gpui::point(px(0.), px(0.)));
        root.dispatch("palette.searchThreads").unwrap();
        root.type_text("Archived target");
        cx.notify();
    });
    draw(cx);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(40));
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        root.handle_key("enter").unwrap();
        assert_eq!(root.selected_key(), Some(ThreadKey("codex/archived".into())));
        cx.notify();
    });
    draw(cx);
    assert!(inside_sidebar(cx, "thread-codex/archived"));
}

#[test]
fn saved_sidebar_folds_reopen_only_the_selected_threads_path() {
    let home = temp_home("sidebar-folds");
    let mut parent = session("parent", "Parent", TurnStatus::Running);
    parent.cwd = Some("/projects/main".into());
    let mut child = session("child", "Find this child", TurnStatus::Completed);
    child.cwd = parent.cwd.clone();
    child.parent = Some(parent.id.clone());
    let mut outside = session("outside", "Find this outside", TurnStatus::Completed);
    outside.cwd = Some("/tmp/hs-flow".into());
    let parent_key = ThreadKey::of(&parent);
    let child_key = ThreadKey::of(&child);
    let outside_key = ThreadKey::of(&outside);
    let sessions = vec![parent, child, outside];
    let mut root = RootView::with_sessions(sessions.clone());
    root.term_base = Some(home.clone());
    root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
        name: "Main".into(),
        folder: "/projects/main".into(),
        ..Default::default()
    });
    root.workspaces.all_collapsed = true;
    root.workspaces.collapsed.insert(1);
    let folder = sidebar_folder_group(&root, "hs-flow");
    let done = format!("{folder}/settled");
    for section in ["workspace:1/working", "workspace:1/settled", &folder, &done] {
        root.toggle_sidebar_section(section).unwrap();
    }

    let mut restarted = RootView::with_sessions(sessions);
    restarted.term_base = Some(home.clone());
    restarted.load_workspaces(&home);
    assert_eq!(restarted.workspaces, root.workspaces);
    assert!(restarted.visible_sidebar_keys().is_empty());
    restarted.dispatch("palette.searchThreads").unwrap();
    restarted.type_text("Find this child");
    complete_palette_fixture(&mut restarted);
    restarted.handle_key("enter").unwrap();
    assert_eq!(restarted.selected_key(), Some(child_key.clone()));
    assert_eq!(restarted.visible_sidebar_keys(), [parent_key, child_key]);
    assert!(!restarted.section_open("workspace:1/settled"));
    assert!(!restarted.section_open(&folder));
    assert!(!restarted.section_open(&done));

    restarted.select_key(&outside_key);
    assert!(restarted.visible_sidebar_keys().contains(&outside_key));
    assert_eq!(
        hisyocode_core::project::workspaces::Workspaces::load(&home).unwrap(),
        restarted.workspaces,
    );
    assert_eq!(restarted.workspaces.collapsed_sections, BTreeSet::from(["workspace:1/settled".into()]));
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn subagent_tab_selects_child_threads_and_expands_provider_reports(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::subagents::{Report, Status};
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut parent = session("parent", "Parent", TurnStatus::Completed);
        let mut child = session("child", "Child", TurnStatus::Running);
        child.parent = Some(parent.id.clone());
        parent.turns[0].items.push(TurnItem::ProviderSubagent(Report {
            id: "provider-id".into(), title: Some("Provider task".into()),
            status: Status::Completed, summary: "Review done".into(),
            started_at: Some(1000), updated_at: 5000,
        }));
        let mut root = RootView::with_sessions(vec![parent, child]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Subagents);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(1200.), px(720.)));
    draw(cx);
    assert!(cx.debug_bounds("provider-child-summary-0").is_none());
    let report = cx.debug_bounds("provider-child-0").unwrap().center();
    cx.simulate_click(report, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("provider-child-summary-0").is_some());
    let child = cx.debug_bounds("child-thread-0").unwrap().center();
    cx.simulate_click(child, gpui::Modifiers::default());
    assert_eq!(view.read_with(cx, |root, _| root.list.selected_session().unwrap().id.0.clone()), "child");
}

fn sidebar_folder_group(root: &RootView, label: &str) -> String {
    root.sidebar_sections().into_iter().find(|(id, name, _)| {
        id.starts_with("folder:") && !id.contains('/') && name == label
    }).unwrap().0
}

#[test]
fn sidebar_nests_statuses_in_workspaces_and_folders() {
    use hisyocode_core::project::workspaces::Workspace;
    let input = [
        ("running", "/projects/main", TurnStatus::Running),
        ("waiting", "/projects/main/sub", TurnStatus::WaitingApproval),
        ("done", "/projects/docs", TurnStatus::Completed),
        ("other", "/tmp/hs-flow", TurnStatus::Completed),
        ("other-running", "/tmp/hs-flow", TurnStatus::Running),
        ("outside-prefix", "/projects/mainland", TurnStatus::Completed),
        ("same-name", "/work/hs-flow", TurnStatus::Completed),
    ];
    let mut root = RootView::with_sessions(input.into_iter().map(|(id, cwd, status)| {
        let mut row = session(id, id, status);
        row.cwd = Some(cwd.into());
        row
    }).collect());
    root.workspaces.put(Workspace { name: "Main".into(), folder: "/projects/main".into(), ..Default::default() });
    root.workspaces.put(Workspace { name: "Docs".into(), folder: "/projects/docs".into(), ..Default::default() });
    let check = |root: &RootView, bucket: &str, ids: &[&str]| {
        let sections = root.sidebar_sections();
        let (_, _, keys) = sections.iter().find(|(id, _, _)| id == bucket).unwrap();
        assert_eq!(keys.iter().map(|key| key.0.rsplit('/').next().unwrap()).collect::<Vec<_>>(), ids);
    };
    check(&root, "workspace:1/working", &["running"]);
    check(&root, "workspace:1/active", &["waiting"]);
    check(&root, "workspace:2/settled", &["done"]);
    let sections = root.sidebar_sections();
    assert_eq!(sections.iter().find(|(id, _, _)| id == "workspace:2/settled").unwrap().1, "返答あり");
    let folders: Vec<_> = sections.iter().filter(|(id, name, keys)| {
        workspaces::sidebar_group(id) == Some(id.as_str()) && name == "hs-flow" && keys.is_empty()
    }).collect();
    assert_eq!(folders.len(), 2);
    check(&root, &format!("{}/working", folders[0].0), &["other-running"]);
    check(&root, &format!("{}/settled", folders[0].0), &["other"]);
    check(&root, &format!("{}/settled", folders[1].0), &["same-name"]);
    check(&root, &format!("{}/settled", sidebar_folder_group(&root, "mainland")), &["outside-prefix"]);
    let (archive, before_archive) = sections.split_last().unwrap();
    assert_eq!(archive.0, ARCHIVE_SECTION);
    assert_eq!(before_archive.last().unwrap().0, DONE_SECTION);
    assert!(before_archive[..before_archive.len() - 1].iter().all(|(id, _, _)| workspaces::sidebar_group(id).is_some()));
    root.workspaces.collapsed.insert(1);
    assert_eq!(root.visible_sidebar_keys().len(), 5);
    root.workspaces.grouped = Some(false);
    check(&root, &format!("{}/working", sidebar_folder_group(&root, "main")), &["running"]);
    check(&root, &format!("{}/active", sidebar_folder_group(&root, "sub")), &["waiting"]);
    assert_eq!(root.visible_sidebar_keys().len(), 7);
}

#[gpui::test]
fn sidebar_child_uses_the_thread_row_at_one_more_indent(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut parent = session("parent", "Parent", TurnStatus::Completed);
        parent.cwd = Some("/tmp/hs-flow".into());
        let mut child = session("child", "Child", TurnStatus::WaitingApproval);
        child.cwd = parent.cwd.clone();
        child.parent = Some(parent.id.clone());
        let mut root = RootView::with_sessions(vec![parent, child]);
        root.focus = Focus::List;
        root.select_key(&ThreadKey("codex/parent".into()));
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    draw(cx);
    let group = cx.debug_bounds("section-folder:local:native:%2Ftmp%2Fhs-flow").unwrap();
    let status = "section-folder:local:native:%2Ftmp%2Fhs-flow/active";
    let subheading = cx.debug_bounds(status).unwrap();
    let parent = cx.debug_bounds("thread-codex/parent").unwrap();
    let child = cx.debug_bounds("thread-codex/child").unwrap();
    let guide = cx.debug_bounds("thread-guide-codex/child").unwrap();
    assert!(group.left() < subheading.left());
    assert_eq!(subheading.left(), parent.left());
    assert_eq!(child.left() - parent.left(), crate::theme::SP_3);
    assert_eq!(child.right(), parent.right());
    assert_eq!(child.size.height, parent.size.height);
    assert!(parent.left() < guide.left() && guide.right() < child.left());
    assert!(cx.debug_bounds("thread-guide-codex/parent").is_none());
    cx.simulate_keystrokes("down");
    draw(cx);
    assert_eq!(view.read_with(cx, |root, _| root.selected_key()), Some(ThreadKey("codex/child".into())));
    assert_eq!(cx.debug_bounds("thread-codex/child"), Some(child));
    assert_eq!(cx.debug_bounds("thread-codex/parent"), Some(parent));

    let group = cx.debug_bounds("section-folder:local:native:%2Ftmp%2Fhs-flow").unwrap();
    cx.simulate_mouse_move(group.center(), None, gpui::Modifiers::default());
    cx.simulate_click(group.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.visible_sidebar_keys().is_empty()));
    assert!(cx.debug_bounds("section-attention-folder:local:native:%2Ftmp%2Fhs-flow").is_some());
}

#[gpui::test]
fn sidebar_folder_remove_confirms_cancels_persists_and_undoes(cx: &mut gpui::TestAppContext) {
    let home = temp_home("sidebar-folder-remove");
    let group = "folder:local:native:%2Ftmp%2Fhs-flow";
    let heading = "section-folder:local:native:%2Ftmp%2Fhs-flow";
    let parent_key = ThreadKey("codex/parent".into());
    let child_key = ThreadKey("codex/child".into());
    let other_key = ThreadKey("codex/other".into());
    let mut parent = session("parent", "Parent", TurnStatus::Completed);
    parent.cwd = Some("/tmp/hs-flow".into());
    let mut child = session("child", "Child", TurnStatus::WaitingApproval);
    child.cwd = parent.cwd.clone();
    child.parent = Some(parent.id.clone());
    let mut other = session("other", "Other", TurnStatus::Completed);
    other.cwd = Some("/work/hs-flow".into());
    let sessions = vec![parent, child, other];
    let load = || {
        let mut root = RootView::with_sessions(sessions.clone());
        root.sidebar = Sidebar::load_from(home.clone());
        root
    };
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = load();
        root.workspaces.collapsed_sections.insert(group.into());
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let position = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}")).center();
        cx.simulate_mouse_move(position, None, gpui::Modifiers::default());
        cx.simulate_click(position, gpui::Modifiers::default());
        draw(cx);
    };
    let open_confirm = |cx: &mut gpui::VisualTestContext| {
        let header = cx.debug_bounds(heading).unwrap().center();
        cx.simulate_mouse_move(header, None, gpui::Modifiers::default());
        draw(cx);
        click(cx, "folder-actions-folder:local:native:%2Ftmp%2Fhs-flow");
        click(cx, "folder-remove");
        view.read_with(cx, |root, _| {
            let pending = root.pending_confirm.as_ref().unwrap();
            assert!(pending.detail.contains("「hs-flow」のスレッド 2 件"));
        });
    };
    let has_group = |root: &RootView| root.sidebar_sections().iter().any(|(id, _, _)| id == group);
    let deleted = |root: &RootView, key: &ThreadKey| threads::is_deleted(root.sidebar.store.threads.get(key));

    draw(cx);
    open_confirm(cx);
    click(cx, "confirm-no");
    view.read_with(cx, |root, _| {
        assert!(root.pending_confirm.is_none());
        assert!(has_group(root));
        assert!(!deleted(root, &parent_key) && !deleted(root, &child_key));
    });

    open_confirm(cx);
    click(cx, "confirm-yes");
    view.read_with(cx, |root, _| {
        assert!(root.pending_confirm.is_none());
        assert!(!has_group(root));
        assert!(deleted(root, &parent_key) && deleted(root, &child_key));
        assert_eq!(root.visible_sidebar_keys().as_slice(), std::slice::from_ref(&other_key));
    });
    let reloaded = load();
    assert!(!has_group(&reloaded));
    assert!(deleted(&reloaded, &parent_key) && deleted(&reloaded, &child_key));
    assert_eq!(reloaded.visible_sidebar_keys(), [other_key]);

    view.update(cx, |root, cx| {
        root.dispatch("thread.undo").unwrap();
        assert!(has_group(root));
        assert!(!deleted(root, &parent_key) && !deleted(root, &child_key));
        root.select_key(&parent_key);
        root.dispatch("palette.open").unwrap();
        root.type_text("フォルダを一覧から消す");
        complete_palette_fixture(root);
        assert_eq!(root.palette.selected_item().unwrap().id, "folder.remove");
        root.handle_key("enter").unwrap();
        assert_eq!(root.pending_confirm.as_ref().unwrap().command, "folder.remove");
        root.handle_key("escape").unwrap();
        cx.notify();
    });
    assert!(has_group(&load()));
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn workspace_sidebar_keeps_empty_workspaces_until_removed(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut running = session("running", "Running", TurnStatus::Running);
        running.cwd = Some("/projects/main".into());
        let mut child = session("child", "Child", TurnStatus::Completed);
        child.cwd = running.cwd.clone();
        child.parent = Some(running.id.clone());
        let mut waiting = session("waiting", "Waiting", TurnStatus::WaitingApproval);
        waiting.cwd = running.cwd.clone();
        let mut root = RootView::with_sessions(vec![running, child, waiting]);
        for (name, folder) in [("Main", "/projects/main"), ("Empty", "/projects/empty")] {
            root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
                name: name.into(), folder: folder.into(), ..Default::default()
            });
        }
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    for section in [
        "section-workspace:1", "section-workspace:1/working", "section-workspace:1/active",
        "section-workspace:2",
    ] {
        assert!(cx.debug_bounds(section).is_some(), "{section}");
    }
    // 空のワークスペースは見出しと件数 0 だけ出し、「スレッドなし」は置かない。
    for section in [
        "section-workspace:2/empty",
        "section-workspace:1/settled", "section-workspace:1/empty", "section-workspace:2/working",
        "section-workspace:2/active", "section-workspace:2/settled",
    ] {
        assert!(cx.debug_bounds(section).is_none(), "{section}");
    }
    view.read_with(cx, |root, _| {
        let sections = root.sidebar_sections();
        let (archive, before_archive) = sections.split_last().unwrap();
        assert_eq!(archive.0, ARCHIVE_SECTION);
        assert_eq!(before_archive.last().unwrap().0, DONE_SECTION);
        assert!(before_archive[..before_archive.len() - 1].iter().all(|(id, _, _)| id.starts_with("workspace:")));
    });

    let heading = cx.debug_bounds("section-workspace:2").unwrap().center();
    cx.simulate_mouse_move(heading, None, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let menu = cx.debug_bounds("workspace-edit-2").unwrap().center();
    cx.simulate_mouse_move(menu, None, gpui::Modifiers::default());
    cx.simulate_click(menu, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let remove = cx.debug_bounds("workspace-remove").unwrap().center();
    cx.simulate_click(remove, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| {
        assert!(root.workspaces.get(2).is_none());
        assert!(root.workspaces.get(1).is_some());
        assert!(root.sidebar_sections().iter().all(|(id, _, _)| id != "workspace:2"));
    });
}

#[gpui::test]
fn workspace_grouping_toggle_in_general_and_palette_updates_sidebar(cx: &mut gpui::TestAppContext) {
    let clock = cx.executor();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
            name: "Main".into(), folder: "/projects/main".into(), ..Default::default()
        });
        root.settings.open = true;
        root
    });
    cx.simulate_resize(size(px(960.), px(1200.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    draw(cx);
    let toggle = cx.debug_bounds("workspace.toggleGrouping").unwrap();
    assert!(cx.debug_bounds("settings-row-workspace.toggleGrouping").is_some());
    let has_group = |root: &RootView| root.sidebar_sections().iter().any(|(id, _, _)| id == "workspace:1");
    assert!(view.read_with(cx, |root, _| has_group(root)));
    cx.simulate_click(toggle.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(!view.read_with(cx, |root, _| root.workspace_grouped()));
    assert!(!view.read_with(cx, |root, _| has_group(root)));

    view.update(cx, |root, cx| {
        root.dispatch("palette.open").unwrap();
        root.type_text("ワークスペースでまとめる");
        cx.notify();
    });
    draw(cx);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(40));
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert_eq!(root.palette.selected_item().unwrap().id, "workspace.toggleGrouping");
        root.handle_key("enter").unwrap();
        cx.notify();
    });
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.workspace_grouped()));
    assert!(cx.debug_bounds("section-workspace:1").is_some());
}

#[test]
fn sidebar_children_collapse_per_parent_and_open_for_attention() {
    let parent = session("parent", "親", TurnStatus::Completed);
    let other = session("other", "別の親", TurnStatus::Running);
    let mut first = session("agent-one", "自分の名前", TurnStatus::Completed);
    first.agent = AgentKind::Claude;
    first.parent = Some(parent.id.clone());
    let mut second = session("agent-two", "調査", TurnStatus::Running);
    second.agent = AgentKind::Claude;
    second.parent = Some(parent.id.clone());
    let mut approval = session("approval", "承認", TurnStatus::WaitingApproval);
    approval.parent = Some(other.id.clone());
    let parent_key = ThreadKey::of(&parent);
    let other_key = ThreadKey::of(&other);
    let mut root = RootView::with_sessions(vec![parent, other, first, second, approval]);
    for mode in [ListMode::Status, ListMode::Project] {
        root.list_mode = mode;
        let index = root.compute_sidebar_index();
        let (sections, parents, children) = index.layout;
        let statuses = index.statuses;
        assert_eq!(parents.len(), 3);
        let top: Vec<_> = sections.iter().flat_map(|(_, _, keys)| keys)
            .filter(|key| !parents.contains_key(*key)).collect();
        assert_eq!(top, vec![&other_key, &parent_key]);
        assert_eq!(root.tree_row_status(&other_key, &children).text(), "要対応 · 承認 1");
        if mode == ListMode::Status {
            let attention = &sections.iter().find(|(_, label, _)| label == "要対応").unwrap().2;
            assert_eq!(attention.iter().filter(|key| !parents.contains_key(*key)).collect::<Vec<_>>(), vec![&other_key]);
            assert!(sections.iter().find(|(_, label, _)| label == "実行中").unwrap().2.contains(&parent_key));
        }
        let mut rows = Vec::new();
        root.sidebar_rows(parent_key.clone(), 0, 0, &children, &statuses, &mut rows);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].3, 2);
        assert_eq!(root.tree_row_status(&parent_key, &children), RowStatus::Running);
        root.sidebar_rows(other_key.clone(), 0, 0, &children, &statuses, &mut rows);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].2, 1);

        rows.clear();
        root.open_children.insert(parent_key.clone(), true);
        root.open_children.insert(other_key.clone(), false);
        root.sidebar_rows(parent_key.clone(), 0, 0, &children, &statuses, &mut rows);
        root.sidebar_rows(other_key.clone(), 0, 0, &children, &statuses, &mut rows);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].2, 1);
        assert_eq!(session_list::display_title(root.sidebar_session(&rows[2].1).unwrap()), "自分の名前");
        assert!(!rows[3].4);
        root.open_children.clear();
    }
}

#[gpui::test]
fn sidebar_status_fits_its_slot_at_minimum_width(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut row = session("narrow", "長いタイトル".repeat(80).as_str(), TurnStatus::WaitingApproval);
        row.cwd = Some("/work/long-project-name-for-the-sidebar".into());
        row.pending_approvals = (0..120).map(|index| hisyocode_core::session::ApprovalRequest {
            kind: hisyocode_core::session::ApprovalKind::Command,
            detail: "長い承認の理由".repeat(40),
            requested_at: None,
            call_id: index.to_string(),
        }).collect();
        let key = ThreadKey::of(&row);
        let mut finished = session("finished", "ファイルと差分を確認", TurnStatus::Completed);
        finished.cwd = row.cwd.clone();
        finished.model.model = Some("default-model".into());
        let mut root = RootView::with_sessions(vec![row, finished]);
        root.refresh.frame.defaults.providers.insert("codex".into(), hisyocode_core::providers::defaults::ProviderDefaults {
            model: Some("default-model".into()), ..Default::default()
        });
        root.mark_thread_unread(&ThreadKey("codex/finished".into()), true);
        root.sidebar.store.pin(key, 1);
        root.fill.sidebar.width = 180;
        root
    });
    cx.simulate_resize(size(px(720.), px(480.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let row = cx.debug_bounds("thread-codex/narrow").unwrap();
    let slot = cx.debug_bounds("status-badge").unwrap();
    let label = cx.debug_bounds("status-label").unwrap();
    let title = cx.debug_bounds("thread-title-codex/narrow").unwrap();
    let logo = cx.debug_bounds("thread-provider-logo-codex/narrow").unwrap();
    let subtitle = cx.debug_bounds("thread-subtitle-codex/narrow").unwrap();
    let finished = cx.debug_bounds("thread-codex/finished").unwrap();
    let finished_title = cx.debug_bounds("thread-title-codex/finished").unwrap();
    let finished_logo = cx.debug_bounds("thread-provider-logo-codex/finished").unwrap();
    assert!(slot.right() < row.right());
    assert!(label.right() <= slot.right() && label.left() >= slot.left());
    assert!(title.right() <= slot.left());
    assert_eq!(logo.center().y, title.center().y);
    assert_eq!(logo.left(), finished_logo.left());
    assert_eq!(title.left(), finished_title.left());
    assert_eq!(subtitle.left(), title.left());
    assert!(subtitle.top() >= title.bottom());
    assert!(row.size.height > finished.size.height);
    assert!(cx.debug_bounds("thread-completed-codex/finished").is_some());
    assert!(cx.debug_bounds("thread-unread-codex/finished").is_some());
    assert!(cx.debug_bounds("thread-subtitle-codex/finished").is_none());
}

#[gpui::test]
fn sidebar_child_toggle_sits_on_left_and_aligns_subtitle_for_read_and_unread_parents(
    cx: &mut gpui::TestAppContext,
) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut read_parent = session("read-parent", "既読の親", TurnStatus::Completed);
        read_parent.cwd = Some("/tmp/hs-flow".into());
        let mut read_child = session("read-child", "既読の子", TurnStatus::Completed);
        read_child.cwd = read_parent.cwd.clone();
        read_child.parent = Some(read_parent.id.clone());

        let mut unread_parent = session("unread-parent", "未読の親", TurnStatus::Completed);
        unread_parent.cwd = read_parent.cwd.clone();
        let mut unread_child = session("unread-child", "未読の子", TurnStatus::Completed);
        unread_child.cwd = read_parent.cwd.clone();
        unread_child.parent = Some(unread_parent.id.clone());

        let mut root = RootView::with_sessions(vec![read_parent, read_child, unread_parent, unread_child]);
        for key in [ThreadKey("codex/read-parent".into()), ThreadKey("codex/unread-parent".into())] {
            root.sidebar.store.threads.entry(key).or_default().labels.push("ops".into());
        }
        root.mark_thread_unread(&ThreadKey("codex/unread-parent".into()), true);
        root.mark_thread_unread(&ThreadKey("codex/unread-child".into()), true);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    draw(cx);

    for (id, row_sel, toggle_sel, logo_sel, title_sel, subtitle_sel, count_sel) in [
        (
            "codex/read-parent",
            "thread-codex/read-parent",
            "children-codex/read-parent",
            "thread-provider-logo-codex/read-parent",
            "thread-title-codex/read-parent",
            "thread-subtitle-codex/read-parent",
            "children-count-codex/read-parent",
        ),
        (
            "codex/unread-parent",
            "thread-codex/unread-parent",
            "children-codex/unread-parent",
            "thread-provider-logo-codex/unread-parent",
            "thread-title-codex/unread-parent",
            "thread-subtitle-codex/unread-parent",
            "children-count-codex/unread-parent",
        ),
    ] {
        let row = cx.debug_bounds(row_sel).unwrap();
        let toggle = cx.debug_bounds(toggle_sel).unwrap();
        let logo = cx.debug_bounds(logo_sel).unwrap();
        let title = cx.debug_bounds(title_sel).unwrap();
        let subtitle = cx.debug_bounds(subtitle_sel).unwrap();
        let count = cx.debug_bounds(count_sel).unwrap();
        assert!(toggle.left() >= row.left(), "{id}: {toggle:?} {row:?}");
        assert!(toggle.right() <= logo.left(), "{id}: {toggle:?} {logo:?}");
        assert_eq!(toggle.center().y, logo.center().y, "{id}: {toggle:?} {logo:?}");
        assert_eq!(subtitle.left(), title.left(), "{id}: {subtitle:?} {title:?}");
        assert!(count.left() >= title.right(), "{id}: {count:?} {title:?}");
    }

    assert!(cx.debug_bounds("thread-unread-codex/read-parent").is_none());
    assert!(cx.debug_bounds("thread-unread-codex/unread-parent").is_some());
    assert!(cx.debug_bounds("thread-codex/read-child").is_none());

    let before_selected = view.read_with(cx, |root, _| root.selected_key());
    let toggle = cx.debug_bounds("children-codex/read-parent").unwrap().center();
    cx.simulate_mouse_move(toggle, None, gpui::Modifiers::default());
    cx.simulate_click(toggle, gpui::Modifiers::default());
    draw(cx);
    assert_eq!(view.read_with(cx, |root, _| root.selected_key()), before_selected);
    assert!(cx.debug_bounds("thread-codex/read-child").is_some());
    assert!(view.read_with(cx, |root, _| {
        root.visible_sidebar_keys().contains(&ThreadKey("codex/read-child".into()))
    }));

    let toggle = cx.debug_bounds("children-codex/read-parent").unwrap().center();
    cx.simulate_mouse_move(toggle, None, gpui::Modifiers::default());
    cx.simulate_click(toggle, gpui::Modifiers::default());
    draw(cx);
    assert_eq!(view.read_with(cx, |root, _| root.selected_key()), before_selected);
    assert!(cx.debug_bounds("thread-codex/read-child").is_none());
    assert!(view.read_with(cx, |root, _| {
        !root.visible_sidebar_keys().contains(&ThreadKey("codex/read-child".into()))
    }));
}

#[test]
fn owned_delegated_children_keep_their_app_parent_after_reload() {
    use hisyocode_core::agent::{AgentEvent, ThreadEvent};
    use hisyocode_core::event_replay::{self, ThreadMeta};

    let home = temp_home("owned-children");
    for (id, parent, native) in [
        ("h-parent", None, "parent-native"),
        ("h-child", Some("h-parent"), "child-native"),
    ] {
        event_replay::persist(&home, &ThreadEvent {
            thread_id: ThreadId(id.into()),
            seq: 1,
            at_ms: 1,
            event: AgentEvent::Started { native_session_id: native.into(), model: "demo".into() },
        }, None).unwrap();
        event_replay::save_meta(&home, &ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: id.into(), parent: parent.map(str::to_owned), agent: "codex".into(),
            native_session_id: Some(native.into()), cwd: None, location: None, title: None, model: None,
        }).unwrap();
    }
    let mut root = RootView::with_sessions(session_list::load_owned(&home, None).sessions);
    let parent = ThreadKey("codex/h-parent".into());
    let child = ThreadKey("codex/h-child".into());
    let (_, parents, children) = root.sidebar_layout();
    assert_eq!(parents[&child], parent);
    assert_eq!(children[&parent], [child.clone()]);
    assert_eq!(root.visible_sidebar_keys(), [parent.clone()]);
    root.select_key(&child);
    assert_eq!(root.visible_sidebar_keys(), [parent, child]);
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn child_worktree_header_shows_missing_path_without_delete(cx: &mut gpui::TestAppContext) {
    let unique = temp_home("child-worktree");
    let path = hisyocode_core::sys::home_dir().join(".hisyocode").join("worktrees")
        .join(unique.file_name().unwrap()).join("child");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut child = session("h-child", "子の作業", TurnStatus::Completed);
        child.parent = Some(hisyocode_core::session::SessionId("h-parent".into()));
        child.cwd = Some(path.clone());
        let mut inherited = child.clone();
        inherited.id.0 = "h-inherited".into();
        inherited.parent = Some(child.id.clone());
        let mut root = RootView::with_sessions(vec![child, inherited]);
        root.live = LivePanel::fake(hisyocode_core::agent::FakeScript::new("child-worktree"));
        root.fill.prefs.thread_info.visible = false;
        root.list.select(0);
        root
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let button = cx.debug_bounds("child-worktree").unwrap().center();
    cx.simulate_click(button, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| {
        let pending = root.pending_confirm.as_ref().unwrap();
        assert_eq!(pending.detail, format!("{}\nフォルダが見つかりません", path.display()));
        assert!(root.pending_child_worktree.is_none());
    });
    assert!(cx.debug_bounds("confirm-yes").is_none());
    let close = cx.debug_bounds("confirm-no").unwrap().center();
    cx.simulate_click(close, gpui::Modifiers::default());
    view.update(cx, |root, _| {
        assert!(root.pending_confirm.is_none());
        root.select_key(&ThreadKey("codex/h-inherited".into()));
        let selected = root.transcript_session().unwrap();
        assert_eq!(selected.id.0, "h-inherited");
        assert!(root.child_worktree_project(selected).is_none());
    });
}

#[test]
fn palette_and_sidebar_and_keys() {
    let mut root = RootView::with_sessions(vec![
        session("s", "fix typo", TurnStatus::Completed),
        session("r", "running", TurnStatus::Running),
    ]);
    root.sidebar.now_ms = 1_000;
    root.handle_key("ctrl-k").unwrap();
    assert!(root.palette.open);
    root.type_text("ピン");
    complete_palette_fixture(&mut root);
    assert_eq!(root.palette.items[0].id, "thread.pin");
    // no selection yet
    assert_eq!(root.dispatch("confirm"), Err("未選択".into()));
    root.list.select(0);
    root.handle_key("ctrl-k").unwrap();
    root.type_text("ピン");
    complete_palette_fixture(&mut root);
    root.handle_key("enter").unwrap();
    let key = ThreadKey::of(&root.list.sessions[0]);
    assert_eq!(root.sidebar.sections(&root.list.sessions).pinned, vec![key.clone()]);
    assert!(!root.palette.open);

    root.handle_key("ctrl-shift-s").unwrap();
    assert_eq!(root.sidebar.sections(&root.list.sessions).settled, vec![key.clone()]);
    root.handle_key("ctrl-z").unwrap();
    assert_eq!(root.sidebar.sections(&root.list.sessions).pinned, vec![key.clone()]);

    root.handle_key("down").unwrap();
    assert_eq!(root.list.selected, Some(1));
    root.handle_key("tab").unwrap();
    assert_eq!(root.focus, Focus::Composer);
}

#[test]
fn sidebar_filter_hides_rows_and_inline_rename_commits() {
    let mut root = RootView::with_sessions(vec![
        session("a", "first", TurnStatus::Completed),
        session("b", "second", TurnStatus::Completed),
    ]);
    root.list.select(0);
    assert_eq!(root.visible_sidebar_keys().len(), 2);
    root.sidebar_filter.text = "second".into();
    let shown = root.visible_sidebar_keys();
    assert_eq!(shown.len(), 1);
    root.clear_sidebar_filter();
    assert_eq!(root.visible_sidebar_keys().len(), 2);
    let unread_key = ThreadKey::of(&root.list.sessions[1]);
    root.mark_thread_unread(&unread_key, true);
    root.sidebar_filter.unread_only = true;
    assert_eq!(root.visible_sidebar_keys(), [unread_key.clone()]);
    root.sidebar_filter.unread_only = false;
    root.begin_thread_rename().unwrap();
    assert_eq!(root.focus, Focus::ThreadRename);
    root.thread_rename.as_mut().unwrap().text = "renamed".into();
    root.commit_thread_rename().unwrap();
    assert_eq!(root.focus, Focus::List);
    let key = root.selected_key().unwrap();
    assert_eq!(root.sidebar.store.threads[&key].title.as_deref(), Some("renamed"));
}

#[test]
fn rename_focus_returns_to_list_when_another_thread_opens() {
    let mut root = RootView::with_sessions(vec![
        session("a", "first", TurnStatus::Completed),
        session("b", "second", TurnStatus::Completed),
    ]);
    root.list.select(0);
    root.begin_thread_rename().unwrap();
    assert_eq!(root.focus, Focus::ThreadRename);
    let other = root.visible_sidebar_keys().into_iter().find(|key| Some(key) != root.selected_key().as_ref()).unwrap();
    root.select_key(&other);
    assert!(root.thread_rename.is_none());
    assert_eq!(root.focus, Focus::List);
}

#[test]
fn dragging_a_thread_reorders_it_and_switches_to_manual() {
    let mut root = RootView::with_sessions(vec![
        session("a", "first", TurnStatus::Completed),
        session("b", "second", TurnStatus::Completed),
        session("c", "third", TurnStatus::Completed),
    ]);
    root.fill.sidebar.sort = hisyocode_core::settings::sidebar_layout::ThreadSort::Recent;
    root.sidebar.sort = hisyocode_core::settings::sidebar_layout::ThreadSort::Recent;
    let sessions = root.list.sessions.clone();
    let before = root.sidebar.sections(&sessions).active;
    assert_eq!(before.len(), 3);
    let home = tempfile::tempdir().unwrap();
    root.term_base = Some(home.path().into());
    root.reorder_threads(&before[2], &before[0], false).unwrap();
    assert_eq!(root.fill.sidebar.sort, hisyocode_core::settings::sidebar_layout::ThreadSort::Manual);
    let after = root.sidebar.sections(&sessions).active;
    assert_eq!(after, vec![before[2].clone(), before[0].clone(), before[1].clone()]);
}

#[test]
fn keyboard_follows_sorted_visible_rows_and_open_children() {
    let parent = session("parent", "親", TurnStatus::Running);
    let mut child = session("nested", "子", TurnStatus::Completed);
    child.parent = Some(parent.id.clone());
    let done = session("done", "完了", TurnStatus::Completed);
    let pending = session("pending", "承認", TurnStatus::WaitingApproval);
    let (parent_key, child_key, done_key, pending_key) = (
        ThreadKey::of(&parent), ThreadKey::of(&child), ThreadKey::of(&done), ThreadKey::of(&pending),
    );
    let mut root = RootView::with_sessions(vec![done, child, parent, pending]);
    root.select_key(&pending_key);
    root.handle_key("down").unwrap();
    assert_eq!(root.selected_key(), Some(parent_key.clone()));
    root.handle_key("down").unwrap();
    assert_eq!(root.selected_key(), Some(done_key));
    root.open_children.insert(parent_key.clone(), true);
    root.handle_key("up").unwrap();
    assert_eq!(root.selected_key(), Some(child_key));
    root.handle_key("up").unwrap();
    assert_eq!(root.selected_key(), Some(parent_key));
    assert!(root.reveal_sidebar_selection.get());
}

#[gpui::test]
fn arrow_navigation_scrolls_selected_sidebar_row_into_view(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let sessions = (0..40).map(|index| {
            session(&format!("row-{index:02}"), &format!("Row {index}"), TurnStatus::Completed)
        }).collect();
        RootView::with_sessions(sessions)
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.update(cx, |root, cx| {
        for _ in 0..30 {
            root.handle_key("down").unwrap();
        }
        assert_eq!(root.selected_key(), Some(ThreadKey("codex/row-29".into())));
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.update(cx, |root, _| assert!(root.sidebar_scroll.offset().y < px(0.)));
    let row = cx.debug_bounds("thread-codex/row-29").unwrap();
    let viewport = view.update(cx, |root, _| root.sidebar_scroll.bounds());
    assert!(row.top() >= viewport.top() && row.bottom() <= viewport.bottom());
}

#[test]
fn linked_pc_section_is_present_when_empty_and_has_its_own_location_labels() {
    use hisyocode_core::agent::location::Location;
    let mut root = RootView::with_sessions(vec![
        session("working", "作業中", TurnStatus::Running),
        session("done", "作業完了", TurnStatus::Completed),
    ]);
    root.set_remotes(vec![Remote {
        id: "demo".into(), name: "DESKTOP-DEMO".into(), origin: "http://127.0.0.1:1".into(),
        token: String::new(),
        routes: Vec::new(),
    }]);
    let sections = root.sidebar_sections();
    let index = sections.iter().position(|(name, _, _)| name == "@demo").unwrap();
    let folder = sidebar_folder_group(&root, "その他");
    assert_eq!(sections[index - 2].0, format!("{folder}/working"));
    assert_eq!(sections[index - 1].0, format!("{folder}/settled"));
    assert_eq!(sections[index].1, "DESKTOP-DEMO · 再接続中");
    assert!(sections[index].2.is_empty());
    assert!(root.section_open("@demo"));
    assert_eq!(root.remotes[0].location_label(&Location::Native), "DESKTOP-DEMO");
    assert_eq!(root.remotes[0].location_label(&Location::Wsl { distro: "Ubuntu".into() }), "DESKTOP-DEMO · WSL Ubuntu");
}
