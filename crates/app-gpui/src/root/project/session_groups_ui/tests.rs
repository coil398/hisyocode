use super::*;
use gpui::{Bounds, Modifiers, MouseButton, Pixels, Point, VisualTestContext, point, px, size};
use hisyocode_core::{
    agent::{ProviderId, SessionStatus, ThreadId, ThreadInfo, location::Location},
    agent_projects::{self, ProjectFolder},
    project::workspaces::Workspace,
    session::TurnStatus,
    text::links::Remote,
    threads::ThreadSidebarState,
};

use crate::root::{ListMode, projects};

fn draw(cx: &mut VisualTestContext) {
    cx.update(crate::ui_diagnostics::draw_for_bounds);
}

fn bounds_of(cx: &mut VisualTestContext, id: impl AsRef<str>) -> Option<Bounds<Pixels>> {
    cx.debug_bounds(Box::leak(id.as_ref().to_owned().into_boxed_str()))
}

fn click(cx: &mut VisualTestContext, id: impl AsRef<str>) {
    draw(cx);
    let label = id.as_ref().to_owned();
    let bounds = bounds_of(cx, &label).unwrap_or_else(|| panic!("missing {label}"));
    cx.simulate_mouse_move(bounds.center(), None, Modifiers::default());
    cx.simulate_click(bounds.center(), Modifiers::default());
}

fn start_drag(cx: &mut VisualTestContext, start: Point<Pixels>, end: Point<Pixels>) {
    let modifiers = Modifiers::default();
    cx.simulate_mouse_move(start, None, modifiers);
    cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
    cx.simulate_mouse_move(point(start.x + px(8.), start.y), MouseButton::Left, modifiers);
    draw(cx);
    cx.simulate_mouse_move(end, MouseButton::Left, modifiers);
    draw(cx);
}

fn release(cx: &mut VisualTestContext, end: Point<Pixels>) {
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    draw(cx);
}

fn remote_panel(id: &str, name: &str, thread_id: &str, title: &str, pin: Option<u32>) -> crate::remote::RemotePanel {
    let mut panel = crate::remote::RemotePanel::new(Remote {
        id: id.into(),
        name: name.into(),
        origin: format!("http://127.0.0.1:0/{id}"),
        token: "tok".into(),
        routes: Vec::new(),
    });
    panel.state = crate::remote::RemoteState::Connected;
    let tid = ThreadId(thread_id.into());
    panel.panel.threads.push(ThreadInfo {
        thread_id: tid.clone(),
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
        prompt_title: Some(title.into()),
        available_commands: None,
        sidebar: pin.map(|pin| ThreadSidebarState {
            key: ThreadKey(format!("@{id}:{thread_id}")),
            pin: Some(pin),
            updated_at: 0,
            unread: false,
            read: Default::default(),
        }),
        last_outcome: None,
    });
    let mut session = crate::root::test_session(thread_id, title, TurnStatus::Completed);
    session.cwd = Some("/remote/work".into());
    panel.insert_test_session(tid, session);
    panel
}

#[test]
fn grouped_members_deduplicate_across_running_settled_pinned_remote_and_archive() {
    let home = tempfile::tempdir().unwrap();
    let project = agent_projects::create(
        home.path(),
        "Proj".into(),
        String::new(),
        String::new(),
        vec![ProjectFolder {
            location: Location::Native,
            remote: None,
            path: "/work/proj".into(),
        }],
    )
    .unwrap();

    let session = |id, status| {
        let mut row = crate::root::test_session(id, id, status);
        row.cwd = Some("/work/proj".into());
        row
    };
    let running = session("running", TurnStatus::Running);
    let settled = session("settled", TurnStatus::Completed);
    let pinned = session("pinned", TurnStatus::Completed);
    let archived = session("archived", TurnStatus::Completed);
    let free = session("free", TurnStatus::Completed);

    let running_key = ThreadKey::of(&running);
    let settled_key = ThreadKey::of(&settled);
    let pinned_key = ThreadKey::of(&pinned);
    let archived_key = ThreadKey::of(&archived);
    let free_key = ThreadKey::of(&free);
    let remote_pinned_key = ThreadKey("@pc1:rp".into());
    let remote_unpinned_key = ThreadKey("@pc1:ru".into());

    agent_projects::set_projects(
        home.path(),
        &[running_key.clone(), settled_key.clone(), pinned_key.clone()],
        Some(project.id.clone()),
    )
    .unwrap();

    let mut panel = remote_panel("pc1", "PC 1", "rp", "Remote Pinned", Some(1));
    let tid2 = ThreadId("ru".into());
    panel.panel.threads.push(ThreadInfo {
        thread_id: tid2.clone(),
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
        prompt_title: Some("Remote Unpinned".into()),
        available_commands: None,
        sidebar: None,
        last_outcome: None,
    });
    panel.insert_test_session(
        tid2,
        crate::root::test_session("ru", "Remote Unpinned", TurnStatus::Completed),
    );

    let mut root = RootView::with_sessions(vec![running, settled, pinned, archived, free]);
    root.refresh.home = Some(home.path().to_owned());
    root.reload_agent_projects();
    root.workspaces.put(Workspace {
        name: "WS".into(),
        folder: "/work/proj".into(),
        ..Default::default()
    });
    root.remotes = vec![panel];
    root.sidebar.store.settle(settled_key.clone(), 10);
    root.sidebar.store.set_pins(&[pinned_key.clone()], 11);
    root.sidebar.store.archive(archived_key.clone(), 12);

    let gid = root
        .create_session_group("Custom".into(), Some(running_key.clone()))
        .unwrap();
    for key in [
        &settled_key,
        &pinned_key,
        &archived_key,
        &remote_pinned_key,
        &remote_unpinned_key,
    ] {
        root.add_thread_to_session_group(&gid, key).unwrap();
    }

    let members_section = format!("{SESSION_GROUP_PREFIX}{gid}/members");
    let group_header = group_section(&gid);
    assert!(!root.sidebar_section_heading(&members_section, true));
    assert!(!root.sidebar_section_heading(&members_section, false));

    for mode in [ListMode::Status, ListMode::Project] {
        root.list_mode = mode;
        let sections = root.sidebar_sections();
        // Custom group appears above agent-project and workspace/folder.
        let group_idx = sections.iter().position(|(id, _, _)| id == &group_header).unwrap();
        let proj_idx = sections
            .iter()
            .position(|(id, _, _)| id == &projects::Projects::group(&project).0)
            .unwrap();
        assert!(group_idx < proj_idx, "mode={mode:?}: group should precede project");

        for key in [
            &running_key,
            &settled_key,
            &pinned_key,
            &remote_pinned_key,
            &remote_unpinned_key,
        ] {
            let appearances: Vec<_> = sections
                .iter()
                .filter(|(_, _, keys)| keys.contains(key))
                .map(|(id, _, _)| id.as_str())
                .collect();
            assert_eq!(appearances, [members_section.as_str()], "mode={mode:?}, key={}", key.0);
        }

        // Archived thread stays in ARCHIVE_SECTION and is not shown in the group.
        let archived_appearances: Vec<_> = sections
            .iter()
            .filter(|(_, _, keys)| keys.contains(&archived_key))
            .map(|(id, _, _)| id.as_str())
            .collect();
        assert_eq!(archived_appearances, [crate::sidebar::ARCHIVE_SECTION]);

        // Free thread is NOT in the custom group.
        assert!(
            sections
                .iter()
                .find(|(id, _, _)| id == &members_section)
                .is_some_and(|(_, _, keys)| !keys.contains(&free_key))
        );
    }

    // Explicit delete removes the thread from session_groups.
    root.delete_keys(std::slice::from_ref(&running_key)).unwrap();
    assert!(!root.session_groups.get(&gid).unwrap().threads.contains(&running_key));
    // Unhydrated remote key stays untouched until explicitly removed.
    let ghost = ThreadKey("@offline:ghost".into());
    root.add_thread_to_session_group(&gid, &ghost).unwrap();
    assert!(root.session_groups.get(&gid).unwrap().threads.contains(&ghost));
}

#[gpui::test]
fn collapsed_group_summary_shows_count_running_attention_and_unread(cx: &mut gpui::TestAppContext) {
    let mut s_run = crate::root::test_session("g-run", "Running", TurnStatus::Running);
    s_run.cwd = Some("/work/g".into());
    let mut s_wait = crate::root::test_session("g-wait", "Waiting", TurnStatus::WaitingApproval);
    s_wait.cwd = Some("/work/g".into());
    let mut s_done = crate::root::test_session("g-done", "Done", TurnStatus::Completed);
    s_done.cwd = Some("/work/g".into());

    let k_run = ThreadKey::of(&s_run);
    let k_wait = ThreadKey::of(&s_wait);
    let k_done = ThreadKey::of(&s_done);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![s_run, s_wait, s_done]);
        let gid = root.create_session_group("Alpha".into(), Some(k_run.clone())).unwrap();
        root.add_thread_to_session_group(&gid, &k_wait).unwrap();
        root.add_thread_to_session_group(&gid, &k_done).unwrap();
        root.mark_thread_unread(&k_done, true);
        root.toggle_session_group(&gid).unwrap();
        root
    });

    cx.simulate_resize(size(px(1200.), px(800.)));
    draw(cx);

    let gid = view.read_with(cx, |root, _| root.session_groups.groups[0].id.clone());
    let section = group_section(&gid);
    assert!(bounds_of(cx, format!("section-{section}")).is_some());
    // Child rows hidden while collapsed.
    assert!(bounds_of(cx, format!("thread-{}", k_run.0)).is_none());
    // Collapsed rollup badges present: running dot, attention dot, unread badge.
    assert!(bounds_of(cx, format!("session-group-running-{gid}")).is_some());
    assert!(bounds_of(cx, format!("section-attention-{section}")).is_some());
    assert!(cx.debug_bounds("unread-count-1").is_some());

    // Group mute mutes member threads and unread keys include group members.
    view.update(cx, |root, cx| {
        assert_eq!(root.section_read_keys(Some(&section)).len(), 3);
        assert_eq!(root.section_read_keys(Some(SESSION_GROUPS_SECTION)).len(), 3);
        root.toggle_session_group_muted(&gid).unwrap();
        assert!(root.thread_muted(&k_done));
        root.toggle_session_group_muted(&gid).unwrap();
        assert!(!root.thread_muted(&k_done));
        // Collapsing all groups rolls summary up to the heading.
        root.toggle_all_session_groups().unwrap();
        cx.notify();
    });
    draw(cx);
    assert!(bounds_of(cx, format!("session-group-running-{SESSION_GROUPS_SECTION}")).is_some());
    assert!(bounds_of(cx, format!("section-attention-{SESSION_GROUPS_SECTION}")).is_some());
    assert!(bounds_of(cx, format!("section-{section}")).is_none());

    // Clicking groups heading expands again; clicking group chevron toggles open.
    click(cx, "groups-heading");
    draw(cx);
    click(cx, format!("session-group-toggle-{gid}"));
    draw(cx);
    assert!(bounds_of(cx, format!("thread-{}", k_run.0)).is_some());
}

#[gpui::test]
fn thread_context_menu_with_five_submenus_and_project_grid_do_not_panic(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q"]);

    let project = agent_projects::create(
        home.path(),
        "Release".into(),
        String::new(),
        String::new(),
        vec![ProjectFolder {
            location: Location::Native,
            remote: None,
            path: repo.path().to_string_lossy().into_owned(),
        }],
    )
    .unwrap();
    let mut thread = crate::root::test_session("ctx-thread", "Context", TurnStatus::Completed);
    thread.cwd = Some(repo.path().to_path_buf());
    let key = ThreadKey::of(&thread);
    agent_projects::set_project(home.path(), &key, Some(project.id.clone())).unwrap();

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![thread]);
        root.refresh.home = Some(home.path().to_owned());
        root.reload_agent_projects();
        root.create_session_group("Focus".into(), None).unwrap();
        root
    });

    cx.simulate_resize(size(px(1200.), px(800.)));
    draw(cx);

    // Open thread right-click menu when Copy, Pr, Other, Project, and Group are all visible.
    let row = bounds_of(cx, format!("thread-{}", key.0)).unwrap().center();
    cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("thread-menu-copy").is_some());
    assert!(cx.debug_bounds("thread-menu-pr").is_some());
    assert!(cx.debug_bounds("thread-menu-other").is_some());
    assert!(cx.debug_bounds("thread-menu-project").is_some());
    assert!(cx.debug_bounds("thread-menu-group").is_some());

    // Open Group submenu and verify create / none / existing group rows.
    click(cx, "thread-menu-group");
    draw(cx);
    assert!(cx.debug_bounds("thread-group-create").is_some());
    assert!(cx.debug_bounds("thread-group-option-0").is_some());
    assert!(cx.debug_bounds("thread-group-option-1").is_some());
    click(cx, "thread-group-option-1");
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_groups.groups[0].threads, vec![key.clone()]);
    });

    // Open project right-click menu and trigger まとめて表示.
    let proj_header = bounds_of(cx, format!("section-{}", projects::Projects::group(&project).0))
        .unwrap()
        .center();
    cx.simulate_mouse_down(proj_header, MouseButton::Right, Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("project-grid-menu").is_some());
    click(cx, "project-grid-menu");
    draw(cx);
}

#[gpui::test]
fn group_crud_picker_and_sidebar_dnd(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let mut a = crate::root::test_session("a", "Alpha Thread", TurnStatus::Completed);
    a.cwd = Some("/work/alpha".into());
    let mut b = crate::root::test_session("b", "Beta Thread", TurnStatus::Completed);
    b.cwd = Some("/work/beta".into());
    let key_a = ThreadKey::of(&a);
    let key_b = ThreadKey::of(&b);
    let remote = remote_panel("pc1", "PC 1", "r1", "Remote One", None);
    let key_r = ThreadKey("@pc1:r1".into());
    let ghost = ThreadKey("@offline:pending".into());

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![a, b]);
        root.term_base = Some(home.path().to_owned());
        root.remotes = vec![remote];
        root
    });
    cx.simulate_resize(size(px(1200.), px(800.)));
    draw(cx);

    // Create group via modal.
    click(cx, "group-create");
    click(cx, "session-group-name");
    cx.simulate_input("First");
    click(cx, "session-group-editor-save");
    cx.run_until_parked();
    let g1 = view.read_with(cx, |root, _| {
        assert_eq!(root.session_groups.groups.len(), 1);
        assert_eq!(root.session_groups.groups[0].name, "First");
        root.session_groups.groups[0].id.clone()
    });

    // Rename group via context menu -> modal.
    let g1_header = bounds_of(cx, format!("section-{}", group_section(&g1))).unwrap().center();
    cx.simulate_mouse_down(g1_header, MouseButton::Right, Modifiers::default());
    click(cx, "session-group-rename");
    view.update(cx, |root, cx| {
        if let Some(editor) = &mut root.session_group_editor {
            editor.name = "Team".into();
        }
        cx.notify();
    });
    click(cx, "session-group-editor-save");
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_groups.get(&g1).unwrap().name, "Team");
    });

    // Seed an unhydrated remote key, then open picker modal and add local thread a.
    view.update(cx, |root, cx| {
        root.add_thread_to_session_group(&g1, &ghost).unwrap();
        root.open_session_group_picker(g1.clone());
        cx.notify();
    });
    draw(cx);
    assert!(bounds_of(cx, format!("session-group-picker-row-{}", key_a.0)).is_some());
    assert!(bounds_of(cx, format!("session-group-picker-row-{}", key_r.0)).is_some());
    click(cx, format!("session-group-picker-row-{}", key_a.0));
    click(cx, "session-group-picker-save");
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(
            root.session_groups.get(&g1).unwrap().threads,
            vec![ghost.clone(), key_a.clone()]
        );
    });

    // Create second group and test D&D: unpinned remote -> g1, move a -> g2, reorder within g1, drag out to folder header.
    let g2 = view.update(cx, |root, cx| {
        let g2 = root.create_session_group("Second".into(), None).unwrap();
        cx.notify();
        g2
    });
    draw(cx);

    // Drag unpinned remote thread r1 onto g1 header.
    let r_bounds = bounds_of(cx, format!("thread-{}", key_r.0)).unwrap();
    let g1_bounds = bounds_of(cx, format!("section-{}", group_section(&g1))).unwrap();
    start_drag(cx, r_bounds.center(), g1_bounds.center());
    release(cx, g1_bounds.center());
    view.read_with(cx, |root, _| {
        assert!(root.session_groups.get(&g1).unwrap().threads.contains(&key_r));
    });

    // Reorder remote thread before local thread a inside g1.
    let r_bounds = bounds_of(cx, format!("thread-{}", key_r.0)).unwrap();
    let a_bounds = bounds_of(cx, format!("thread-{}", key_a.0)).unwrap();
    let before_a = point(a_bounds.center().x, a_bounds.top() + px(3.));
    start_drag(cx, r_bounds.center(), before_a);
    release(cx, before_a);
    view.read_with(cx, |root, _| {
        assert_eq!(
            root.session_groups.get(&g1).unwrap().threads,
            vec![ghost.clone(), key_r.clone(), key_a.clone()]
        );
    });

    // Move thread a from g1 to g2 by dropping onto g2 header.
    let a_bounds = bounds_of(cx, format!("thread-{}", key_a.0)).unwrap();
    let g2_bounds = bounds_of(cx, format!("section-{}", group_section(&g2))).unwrap();
    start_drag(cx, a_bounds.center(), g2_bounds.center());
    release(cx, g2_bounds.center());
    view.read_with(cx, |root, _| {
        assert!(!root.session_groups.get(&g1).unwrap().threads.contains(&key_a));
        assert_eq!(root.session_groups.get(&g2).unwrap().threads, vec![key_a.clone()]);
    });

    // Reorder group g2 before g1.
    let g2_bounds = bounds_of(cx, format!("section-{}", group_section(&g2))).unwrap();
    let g1_bounds = bounds_of(cx, format!("section-{}", group_section(&g1))).unwrap();
    let before_g1 = point(g1_bounds.center().x, g1_bounds.top() + px(3.));
    start_drag(cx, g2_bounds.center(), before_g1);
    release(cx, before_g1);
    view.read_with(cx, |root, _| {
        let ids: Vec<&str> = root.session_groups.groups.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, vec![g2.as_str(), g1.as_str()]);
    });

    // Drag thread a from g2 out onto beta's folder header to ungroup it.
    let beta_group = view.read_with(cx, |root, _| {
        root.sidebar_sections()
            .into_iter()
            .find(|(id, _, _)| id.starts_with("folder:") && id.contains("beta") && !id.contains('/'))
            .map(|(id, _, _)| id)
            .unwrap()
    });
    let a_bounds = bounds_of(cx, format!("thread-{}", key_a.0)).unwrap();
    let beta_bounds = bounds_of(cx, format!("section-{beta_group}")).unwrap();
    start_drag(cx, a_bounds.center(), beta_bounds.center());
    release(cx, beta_bounds.center());
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_groups.group_id_of(&key_a), None);
    });
    let _ = key_b;
    // Persistence round-trip check.
    let loaded = hisyocode_core::project::session_groups::SessionGroups::load(home.path()).unwrap();
    assert_eq!(loaded.groups.len(), 2);
}
