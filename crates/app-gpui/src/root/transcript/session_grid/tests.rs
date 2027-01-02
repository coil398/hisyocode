use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    Bounds, Modifiers, MouseButton, Pixels, Point, TestAppContext, VisualTestContext, point, px,
    size,
};
use hisyocode_core::{
    agent::{
        ApprovalKind, ApprovalRequest, FakeRule, FakeScript, ProviderId, SessionStatus, ThreadId,
        ThreadInfo, location::Location,
    },
    agent_projects::{self, ProjectFolder},
    project::session_groups::{
        DEFAULT_SPLIT_RATIO, DropEdge, GridInputMode, GridLayoutMode, SessionGroups,
    },
    session::{TurnItem, TurnStatus},
    threads::ThreadKey,
    ui_prefs::UiLanguage,
};

use super::*;
use crate::root::{DeepLink, LivePanel, PendingConfirm, tests::session};

fn draw(cx: &mut VisualTestContext) {
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
}

fn bounds_of(cx: &mut VisualTestContext, selector: impl AsRef<str>) -> Option<Bounds<Pixels>> {
    cx.debug_bounds(Box::leak(selector.as_ref().to_owned().into_boxed_str()))
}

fn click(cx: &mut VisualTestContext, selector: impl AsRef<str>) {
    let label = selector.as_ref().to_owned();
    let bounds = bounds_of(cx, &label).unwrap_or_else(|| panic!("missing {label}"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    draw(cx);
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

fn watch_notifies(
    entity: &gpui::Entity<RootView>,
    cx: &mut VisualTestContext,
) -> Rc<Cell<usize>> {
    let count = Rc::new(Cell::new(0));
    let counter = count.clone();
    cx.update(|_, cx| {
        cx.observe(entity, move |_, _| counter.set(counter.get() + 1))
            .detach();
    });
    count
}

fn thread_info(id: &str, status: SessionStatus, pending: usize) -> ThreadInfo {
    ThreadInfo {
        thread_id: ThreadId(id.to_owned()),
        parent: None,
        delegated: false,
        provider: ProviderId("codex".into()),
        account_profile: None,
        native_session_id: None,
        status,
        pending_approvals_count: pending,
        started_at_ms: 0,
        location: Location::Native,
        supports_images: false,
        prompt_title: Some(id.to_owned()),
        available_commands: None,
        sidebar: None,
        last_outcome: None,
    }
}

#[gpui::test]
fn grid_redraw_isolation_notifies_only_changed_tile(cx: &mut TestAppContext) {
    let s_a = session("a", "Alpha", TurnStatus::Completed);
    let s_b = session("b", "Beta", TurnStatus::Completed);
    let s_c = session("c", "Gamma", TurnStatus::Completed);
    let [k_a, k_b, k_c] = [&s_a, &s_b, &s_c].map(ThreadKey::of);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![s_a.clone(), s_b.clone(), s_c.clone()]);
        root.list.select(2);
        root.refresh.revision = 1;
        root.create_session_group_with_threads("Team".into(), vec![k_a.clone(), k_b.clone(), k_c.clone()])
            .unwrap();
        root
    });
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);

    let gid = view.read_with(cx, |root, _| root.session_groups.groups[0].id.clone());
    view.update(cx, |root, cx| {
        root.init_window_regions(cx);
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid.clone(),
            focus_key: Some(k_a.clone()),
        });
        cx.notify();
    });
    draw(cx);

    let (tile_a, tile_b, tile_c) = view.read_with(cx, |root, _| {
        assert!(root.session_grid_shown());
        assert_eq!(root.session_grid.threads.len(), 3);
        let measured = root.session_grid.measured.get();
        assert!(
            f32::from(measured.width) > 100. && f32::from(measured.height) > 100.,
            "grid canvas must record measured viewport size: {measured:?}"
        );
        (
            root.session_grid.tiles[&k_a].clone(),
            root.session_grid.tiles[&k_b].clone(),
            root.session_grid.tiles[&k_c].clone(),
        )
    });

    // Clear initial open notifies/counts before observing thread A update.
    view.update(cx, |root, _| {
        root.session_grid.sync_count.clear();
    });
    let root_notifies = watch_notifies(&view, cx);
    let notifies_a = watch_notifies(&tile_a, cx);
    let notifies_b = watch_notifies(&tile_b, cx);
    let notifies_c = watch_notifies(&tile_c, cx);

    // Update only thread A's history while leaving sidebar summary identical.
    let mut updated_a = s_a.clone();
    updated_a.turns[0].items.push(TurnItem::AssistantMessage {
        text: "streamed reply in A".into(),
    });
    view.update(cx, |root, cx| {
        root.apply_owned_list(
            crate::session_list::SessionList::new(vec![updated_a.clone(), s_b.clone(), s_c.clone()]),
            BTreeSet::from([k_a.clone()]),
            cx,
        );
    });
    cx.run_until_parked();

    assert_eq!(root_notifies.get(), 0, "sidebar-only update must not notify root");
    assert!(notifies_a.get() >= 1, "tile A must be notified");
    assert_eq!(notifies_b.get(), 0, "tile B must receive 0 notifies");
    assert_eq!(notifies_c.get(), 0, "tile C must receive 0 notifies");
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_grid.sync_count.get(&k_a).copied().unwrap_or(0), 1);
        assert_eq!(root.session_grid.sync_count.get(&k_b).copied().unwrap_or(0), 0);
        assert_eq!(root.session_grid.sync_count.get(&k_c).copied().unwrap_or(0), 0);
    });
    tile_a.read_with(cx, |pane, _| {
        assert_eq!(pane.transcript_session(), Some(&updated_a));
    });

    // Global refresh.revision bump without per_thread_revision bump for B/C must not sync B/C.
    view.update(cx, |root, cx| {
        root.refresh.revision += 100;
        root.sync_grid_tiles(cx);
    });
    cx.run_until_parked();
    assert_eq!(notifies_b.get(), 0);
    assert_eq!(notifies_c.get(), 0);

    // User rename on B updates only tile B.
    view.update(cx, |root, cx| {
        root.sidebar
            .store
            .threads
            .entry(k_b.clone())
            .or_default()
            .title = Some("Beta Renamed".into());
        root.sync_grid_tiles(cx);
    });
    cx.run_until_parked();
    assert!(notifies_b.get() >= 1);
    assert_eq!(notifies_c.get(), 0);
}

#[gpui::test]
fn per_tile_focus_is_retained_across_background_root_notifies(cx: &mut TestAppContext) {
    let rows = ["a", "b", "c"].map(|id| session(id, id, TurnStatus::Completed));
    let [k_a, k_b, k_c] = rows.each_ref().map(ThreadKey::of);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(rows.to_vec());
        root.create_session_group_with_threads("FocusGroup".into(), vec![k_a.clone(), k_b.clone(), k_c.clone()])
            .unwrap();
        root
    });
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);
    let gid = view.read_with(cx, |root, _| root.session_groups.groups[0].id.clone());
    view.update(cx, |root, cx| {
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid,
            focus_key: Some(k_a.clone()),
        });
        cx.notify();
    });
    draw(cx);

    click(cx, format!("grid-tile-{}", k_b.0));
    let tile_b_focus = view.read_with(cx, |root, cx| {
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_b));
        assert!(root.tile_owns_focus());
        root.session_grid.tiles[&k_b].read(cx).focus_handle.clone().unwrap()
    });
    cx.update(|window, cx| {
        assert!(tile_b_focus.is_focused(window));
        let _ = cx;
    });

    // Background root notify must not steal focus away from tile B.
    view.update(cx, |root, cx| {
        root.fill.note("background update");
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.tile_owns_focus());
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_b));
    });
    cx.update(|window, _| {
        assert!(tile_b_focus.is_focused(window));
    });

    // F6 cycles active tile to C.
    cx.simulate_keystrokes("f6");
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_c));
    });
}

#[gpui::test]
fn dual_input_modes_preserve_drafts_and_keep_approval_dock_on_inactive_tiles(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let rows = ["a", "b", "c"].map(|id| session(id, id, TurnStatus::Completed));
    let [k_a, k_b, k_c] = rows.each_ref().map(ThreadKey::of);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(rows.to_vec());
        root.term_base = Some(home.path().to_owned());
        root.start_draft_store(home.path());
        root.create_session_group_with_threads("Drafts".into(), vec![k_a.clone(), k_b.clone(), k_c.clone()])
            .unwrap();
        root
    });
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);
    let gid = view.read_with(cx, |root, _| root.session_groups.groups[0].id.clone());
    view.update(cx, |root, cx| {
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid,
            focus_key: Some(k_a.clone()),
        });
        cx.notify();
    });
    draw(cx);

    // Type drafts in all 3 tiles in PerTile mode.
    for (key, text) in [(&k_a, "draft-a"), (&k_b, "draft-b"), (&k_c, "draft-c")] {
        let tile = view.read_with(cx, |root, _| root.session_grid.tiles[key].clone());
        tile.update(cx, |pane, cx| {
            pane.composer.set_draft(text);
            cx.notify();
        });
    }
    draw(cx);

    // Toggle to SharedComposer mode.
    click(cx, "grid-input-SharedComposer");
    assert!(bounds_of(cx, "grid-shared-composer").is_some());
    assert!(bounds_of(cx, "grid-shared-target").is_some());
    view.read_with(cx, |root, cx| {
        assert_eq!(root.session_grid.input_mode, GridInputMode::SharedComposer);
        assert_eq!(root.composer.draft, "draft-a");
        for tile in root.session_grid.tiles.values() {
            assert!(!tile.read(cx).companion.as_ref().unwrap().show_composer);
        }
    });

    // Inject an approval request on inactive tile C and confirm its dock still renders in SharedComposer.
    view.update(cx, |root, cx| {
        root.live.threads.push(thread_info("c", SessionStatus::WaitingApproval, 1));
        root.live.pending.push((
            ThreadId("c".into()),
            ApprovalRequest {
                id: "approval-c".into(),
                turn_id: "t1".into(),
                item_id: None,
                kind: ApprovalKind::Other {
                    summary: "Approve tile C".into(),
                },
                detail: None,
                reason: None,
                diff: None,
            },
        ));
        root.sync_grid_tiles(cx);
        cx.notify();
    });
    draw(cx);
    let tile_c_bounds = bounds_of(cx, format!("grid-tile-{}", k_c.0)).unwrap();
    let dock_bounds = bounds_of(cx, "approval-dock").expect("approval dock must stay visible on inactive tile");
    assert!(
        dock_bounds.center().y >= tile_c_bounds.top()
            && dock_bounds.center().y <= tile_c_bounds.bottom()
            && dock_bounds.center().x >= tile_c_bounds.left()
            && dock_bounds.center().x <= tile_c_bounds.right(),
        "approval dock {dock_bounds:?} should be inside tile C {tile_c_bounds:?}"
    );

    // Click tile B in SharedComposer, edit shared draft, then toggle back to PerTile.
    click(cx, format!("grid-tile-{}", k_b.0));
    view.update(cx, |root, cx| {
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_b));
        assert_eq!(root.composer.draft, "draft-b");
        root.composer.set_draft("draft-b-edited");
        cx.notify();
    });
    draw(cx);

    click(cx, "grid-input-PerTile");
    assert!(bounds_of(cx, "grid-shared-composer").is_none());
    view.read_with(cx, |root, cx| {
        assert_eq!(root.session_grid.input_mode, GridInputMode::PerTile);
        assert_eq!(root.session_grid.tiles[&k_a].read(cx).composer.draft, "draft-a");
        assert_eq!(root.session_grid.tiles[&k_b].read(cx).composer.draft, "draft-b-edited");
        assert_eq!(root.session_grid.tiles[&k_c].read(cx).composer.draft, "draft-c");
    });

    // Quit flush preserves all 3 drafts.
    let flush = view.update(cx, |root, cx| root.flush_conversation_drafts(cx));
    drop(flush);
    let mut restored = RootView::with_sessions(Vec::new());
    restored.start_draft_store(home.path());
    assert_eq!(restored.conversation_draft(&k_a).draft, "draft-a");
    assert_eq!(restored.conversation_draft(&k_b).draft, "draft-b-edited");
    assert_eq!(restored.conversation_draft(&k_c).draft, "draft-c");
}

#[gpui::test]
fn unlimited_splitting_dnd_swap_splitter_project_grid_and_promotion(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let project = agent_projects::create(
        home.path(),
        "GridProj".into(),
        String::new(),
        String::new(),
        vec![ProjectFolder {
            location: Location::Native,
            remote: None,
            path: repo.path().to_string_lossy().into_owned(),
        }],
    )
    .unwrap();

    let mut rows = ["a", "b", "c", "d", "e"].map(|id| {
        let mut s = session(id, id, TurnStatus::Completed);
        s.cwd = Some(repo.path().to_path_buf());
        s
    });
    rows[0].title = Some("Thread A".into());
    let [k_a, k_b, k_c, k_d, k_e] = rows.each_ref().map(ThreadKey::of);
    agent_projects::set_projects(
        home.path(),
        &[k_a.clone(), k_b.clone()],
        Some(project.id.clone()),
    )
    .unwrap();

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(rows.to_vec());
        root.term_base = Some(home.path().to_owned());
        root.refresh.home = Some(home.path().to_owned());
        root.reload_agent_projects();
        root.select_key(&k_a);
        root
    });
    cx.simulate_resize(size(px(1440.), px(900.)));
    draw(cx);

    // 1. Single -> edge-drop promotion to AdHoc FreeSplit grid.
    let start_b = bounds_of(cx, format!("thread-{}", k_b.0)).unwrap().center();
    let right_edge = point(px(1428.), px(450.));
    start_drag(cx, start_b, right_edge);
    assert!(cx.update(|_, app| app.has_active_drag()));
    assert!(bounds_of(cx, "promote-drop-single-Right").is_some());
    release(cx, right_edge);
    view.read_with(cx, |root, _| {
        assert!(root.session_grid_shown());
        assert_eq!(root.session_grid.source, Some(GridSource::AdHoc));
        assert_eq!(root.session_grid.layout_mode, GridLayoutMode::FreeSplit);
        assert_eq!(root.session_grid.threads, vec![k_a.clone(), k_b.clone()]);
    });

    // 2. Split via edge-drop from sidebar to 4 tiles and verify definite non-zero bounds.
    view.update(cx, |root, cx| {
        root.apply_grid_split(&k_b, k_c.clone(), DropEdge::Bottom, cx);
        root.apply_grid_split(&k_a, k_d.clone(), DropEdge::Bottom, cx);
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_grid.threads.len(), 4);
        assert_eq!(root.session_grid.split_tree.as_ref().unwrap().leaves().len(), 4);
    });
    for key in [&k_a, &k_b, &k_c, &k_d] {
        let tile_bounds = bounds_of(cx, format!("grid-tile-{}", key.0)).unwrap();
        assert!(f32::from(tile_bounds.size.width) >= MIN_TILE_W - 1.);
        assert!(f32::from(tile_bounds.size.height) >= MIN_TILE_H_PER_TILE - 1.);
    }

    // 3. Swap two tiles via center drop.
    view.update(cx, |root, cx| {
        root.apply_grid_swap_or_add(&k_b, k_a.clone(), cx);
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_grid.threads[0], k_b);
        assert_eq!(root.session_grid.threads[1], k_a);
        assert_eq!(root.session_grid.split_tree.as_ref().unwrap().leaves()[0], k_b);
    });

    // 4. Splitter drag adjusts ratio and double-click resets to 0.5.
    let splitter_bounds = bounds_of(cx, "grid-splitter-1").unwrap();
    let drag_start = splitter_bounds.center();
    let drag_end = point(drag_start.x + px(80.), drag_start.y);
    cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(drag_end, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::default());
    draw(cx);
    let moved_ratio = view.read_with(cx, |root, _| match root.session_grid.split_tree.as_ref().unwrap() {
        hisyocode_core::project::session_groups::SplitNode::Split { ratio, .. } => *ratio,
        _ => panic!("expected root split"),
    });
    assert!(moved_ratio > DEFAULT_SPLIT_RATIO + 0.04, "moved_ratio={moved_ratio}");

    view.update(cx, |root, cx| root.reset_grid_splitter(1, cx));
    draw(cx);
    let reset_ratio = view.read_with(cx, |root, _| match root.session_grid.split_tree.as_ref().unwrap() {
        hisyocode_core::project::session_groups::SplitNode::Split { ratio, .. } => *ratio,
        _ => panic!("expected root split"),
    });
    assert!((reset_ratio - DEFAULT_SPLIT_RATIO).abs() < 0.001);

    // 5. Save AdHoc grid as a persistent custom group.
    click(cx, "grid-save-as-group");
    click(cx, "session-group-name");
    cx.simulate_input("SavedGrid");
    click(cx, "session-group-editor-save");
    cx.run_until_parked();
    draw(cx);
    let saved_group_id = view.read_with(cx, |root, _| {
        let Some(GridSource::Group(id)) = root.session_grid.source.clone() else {
            panic!("expected GridSource::Group after saving");
        };
        assert_eq!(root.session_groups.get(&id).unwrap().threads.len(), 4);
        id
    });

    // 6. Clicking an ungrouped thread closes grid and opens Single view.
    view.update(cx, |root, _| {
        root.select_sidebar_conversation(&k_e);
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.session_grid_shown());
        assert_eq!(root.displayed_key().as_ref(), Some(&k_e));
    });

    // 7. Clicking a grouped child opens that group's SessionGrid focused on that tile.
    view.update(cx, |root, _| {
        root.select_sidebar_conversation(&k_c);
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.session_grid_shown());
        assert_eq!(root.session_grid.source, Some(GridSource::Group(saved_group_id)));
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_c));
    });

    // 8. Project まとめて表示 opens project grid and persists project_layouts.
    view.update(cx, |root, cx| {
        root.close_session_grid(cx);
        // Remove a and b from the custom group so they appear under the project again.
        let gid = root.session_groups.groups[0].id.clone();
        root.set_session_group_threads(&gid, vec![k_c.clone(), k_d.clone()]).unwrap();
    });
    let proj_id = project.id.to_string();
    cx.update(|window, cx| {
        view.update(cx, |root, cx| {
            root.open_project_grid(&proj_id, window, cx);
        });
    });
    draw(cx);
    click(cx, "grid-mode-Horizontal");
    click(cx, "grid-input-SharedComposer");
    cx.run_until_parked();
    let loaded = SessionGroups::load(home.path()).unwrap();
    let prefs = loaded.project_layouts.get(&proj_id).expect("project layout saved");
    assert_eq!(prefs.layout_mode, GridLayoutMode::Horizontal);
    assert_eq!(prefs.input_mode, GridInputMode::SharedComposer);

    // 9. PairSplit -> edge-drop promotion to 3-tile FreeSplit grid preserving left/right.
    view.update(cx, |root, cx| {
        root.close_session_grid(cx);
        root.select_key(&k_a);
        root.change_conversation("conversation.split", Some(k_b.clone()), cx)
            .unwrap();
    });
    draw(cx);
    cx.update(|window, cx| {
        view.update(cx, |root, cx| {
            root.promote_pair_to_grid(k_b.clone(), k_e.clone(), DropEdge::Bottom, window, cx);
        });
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.session_grid_shown());
        assert_eq!(root.session_grid.source, Some(GridSource::AdHoc));
        assert_eq!(root.session_grid.threads, vec![k_a, k_b, k_e]);
    });
}

#[test]
fn grid_palette_commands_have_ascii_english_labels() {
    let required = [
        "group.create",
        "grid.close",
        "grid.layout.auto",
        "grid.layout.horizontal",
        "grid.layout.vertical",
        "grid.layout.free",
        "grid.input.toggle",
    ];
    for id in required {
        let (_, label) = crate::palette::commands()
            .iter()
            .find(|(cmd, _)| *cmd == id)
            .unwrap_or_else(|| panic!("missing palette command {id}"));
        let en = hisyocode_core::i18n::ui_label(UiLanguage::En, label);
        assert!(en.is_ascii() && en != *label, "{id}: {en:?}");
    }
}

#[gpui::test]
fn shared_composer_stays_aligned_when_active_removed_and_navigated(cx: &mut TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let rows = ["a", "b", "c"].map(|id| session(id, id, TurnStatus::Completed));
    let [k_a, k_b, k_c] = rows.each_ref().map(ThreadKey::of);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(rows.to_vec());
        root.term_base = Some(home.path().to_owned());
        root.start_draft_store(home.path());
        root.create_session_group_with_threads("SyncGroup".into(), vec![k_a.clone(), k_b.clone()])
            .unwrap();
        root
    });
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);
    let gid = view.read_with(cx, |root, _| root.session_groups.groups[0].id.clone());
    view.update(cx, |root, cx| {
        root.save_conversation_draft(
            &k_a,
            crate::composer::PromptStash {
                draft: "draft-a".into(),
                attachments: Vec::new(),
            },
        );
        root.save_conversation_draft(
            &k_b,
            crate::composer::PromptStash {
                draft: "draft-b".into(),
                attachments: Vec::new(),
            },
        );
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid.clone(),
            focus_key: Some(k_a.clone()),
        });
        cx.notify();
    });
    draw(cx);
    click(cx, "grid-input-SharedComposer");
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_a));
        assert_eq!(root.displayed_key().as_ref(), Some(&k_a));
        assert_eq!(root.composer.draft, "draft-a");
    });

    // Removing the active member from the open group must advance both active_key and displayed_key().
    view.update(cx, |root, cx| {
        root.set_session_group_threads(&gid, vec![k_b.clone()]).unwrap();
        root.sync_session_grid_source(cx);
    });
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_b));
        assert_eq!(root.displayed_key().as_ref(), Some(&k_b));
        assert_eq!(root.composer.draft, "draft-b");
    });

    // Re-add A and verify render-time reconciliation if displayed_key() ever drifts.
    view.update(cx, |root, cx| {
        root.set_session_group_threads(&gid, vec![k_a.clone(), k_b.clone()])
            .unwrap();
        root.sync_session_grid_source(cx);
        root.list.select(2); // force stale RootView selection on C
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_b));
        assert_eq!(root.displayed_key().as_ref(), Some(&k_b));
        assert_eq!(root.composer.draft, "draft-b");
    });

    // step_thread / goto_thread / apply_deep_link keep SharedComposer aligned.
    view.update(cx, |root, _| {
        let keys = root.visible_sidebar_keys();
        let idx_a = keys.iter().position(|k| k == &k_a).unwrap();
        root.goto_thread(idx_a);
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_a));
        assert_eq!(root.displayed_key().as_ref(), Some(&k_a));
        assert_eq!(root.composer.draft, "draft-a");

        root.step_thread(1);
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_b));
        assert_eq!(root.displayed_key().as_ref(), Some(&k_b));
    });
    draw(cx);

    view.update(cx, |root, cx| {
        assert!(root.apply_deep_link(&DeepLink::Thread(k_c.clone())).unwrap());
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.session_grid_shown());
        assert_eq!(root.displayed_key().as_ref(), Some(&k_c));
    });

    // Stepping back out of an open grid preserves forward thread_history.
    view.update(cx, |root, cx| {
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid,
            focus_key: Some(k_a.clone()),
        });
        cx.notify();
    });
    draw(cx);
    view.update(cx, |root, cx| {
        root.thread_history = vec![k_c.clone(), k_b.clone()];
        root.history_pos = 1;
        root.step_thread_history(-1);
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.session_grid_shown());
        assert_eq!(root.displayed_key().as_ref(), Some(&k_c));
        assert_eq!(root.thread_history, vec![k_c.clone(), k_b.clone()]);
        assert_eq!(root.history_pos, 0);
    });
}

#[gpui::test]
fn tile_owns_focus_yields_to_root_modals(cx: &mut TestAppContext) {
    let rows = ["a", "b"].map(|id| session(id, id, TurnStatus::Completed));
    let [k_a, k_b] = rows.each_ref().map(ThreadKey::of);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(rows.to_vec());
        root.create_session_group_with_threads("ModalFocus".into(), vec![k_a.clone(), k_b.clone()])
            .unwrap();
        root
    });
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);
    let gid = view.read_with(cx, |root, _| root.session_groups.groups[0].id.clone());
    view.update(cx, |root, cx| {
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid,
            focus_key: Some(k_a.clone()),
        });
        cx.notify();
    });
    draw(cx);
    click(cx, format!("grid-tile-{}", k_b.0));

    let root_focus = view.read_with(cx, |root, _| {
        assert!(root.tile_owns_focus());
        root.focus_handle.clone().unwrap()
    });

    // workspace_editor must take focus from tiles.
    view.update(cx, |root, cx| {
        root.edit_workspace(None);
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.tile_owns_focus());
    });
    cx.update(|window, _| {
        assert!(root_focus.is_focused(window));
    });

    // project_editor must also take focus from tiles.
    view.update(cx, |root, cx| {
        root.edit_agent_project(None);
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.tile_owns_focus());
    });
    cx.update(|window, _| {
        assert!(root_focus.is_focused(window));
    });

    // Non-text modal (pending_confirm) must also disable tile_owns_focus().
    view.update(cx, |root, cx| {
        root.close_overlays();
        root.focus = Focus::Composer;
        assert!(root.tile_owns_focus());
        root.pending_confirm = Some(PendingConfirm {
            command: "thread.delete".into(),
            title: "Confirm".into(),
            detail: String::new(),
            thread_keys: Vec::new(),
        });
        assert!(!root.tile_owns_focus());
        cx.notify();
    });
}

#[gpui::test]
fn selecting_hermes_or_web_plugin_hides_and_closes_grid(cx: &mut TestAppContext) {
    let rows = ["a", "b"].map(|id| session(id, id, TurnStatus::Completed));
    let [k_a, k_b] = rows.each_ref().map(ThreadKey::of);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(rows.to_vec());
        root.create_session_group_with_threads("SwitchAway".into(), vec![k_a.clone(), k_b.clone()])
            .unwrap();
        root
    });
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);
    let gid = view.read_with(cx, |root, _| root.session_groups.groups[0].id.clone());

    // Web Plugin hides grid immediately and closes it on next frame.
    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggle:muse").unwrap();
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid.clone(),
            focus_key: Some(k_a.clone()),
        });
        cx.notify();
    });
    draw(cx);
    view.update(cx, |root, cx| {
        assert!(root.session_grid_shown());
        root.select_plugin_with_url("muse", Some("https://muse.ai"))
            .unwrap();
        assert!(!root.session_grid_shown());
        assert!(root.displaying_web_plugin());
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.session_grid.open);
        assert!(root.displaying_web_plugin());
    });

    // Hermes conversation hides grid immediately and closes it on next frame.
    view.update(cx, |root, cx| {
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid,
            focus_key: Some(k_a.clone()),
        });
        cx.notify();
    });
    draw(cx);
    view.update(cx, |root, cx| {
        assert!(root.session_grid_shown());
        root.select_hermes("hermes-1".into(), Some(1)).unwrap();
        assert!(!root.session_grid_shown());
        assert!(root.displaying_hermes());
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.session_grid.open);
        assert!(root.displaying_hermes());
    });
}

#[gpui::test]
fn unrelated_sidebar_group_creation_does_not_hijack_open_adhoc_grid(cx: &mut TestAppContext) {
    let rows = ["a", "b", "c"].map(|id| session(id, id, TurnStatus::Completed));
    let [k_a, k_b, _k_c] = rows.each_ref().map(ThreadKey::of);

    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(rows.to_vec()));
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);
    cx.update(|window, cx| {
        view.update(cx, |root, cx| {
            root.open_adhoc_grid(
                vec![k_a.clone(), k_b.clone()],
                GridLayoutMode::AutoGrid,
                None,
                Some(k_a.clone()),
                Some(window),
                cx,
            );
        });
    });
    draw(cx);

    // Sidebar "+" creates an unrelated group without hijacking the open AdHoc grid.
    click(cx, "group-create");
    click(cx, "session-group-name");
    cx.simulate_input("OtherGroup");
    click(cx, "session-group-editor-save");
    cx.run_until_parked();
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.session_grid.source, Some(GridSource::AdHoc));
        assert_eq!(root.session_grid.threads, vec![k_a.clone(), k_b.clone()]);
        let other = root
            .session_groups
            .groups
            .iter()
            .find(|g| g.name == "OtherGroup")
            .expect("OtherGroup created");
        assert!(other.threads.is_empty());
    });

    // "グループとして保存" still adopts the open AdHoc grid into the new group.
    click(cx, "grid-save-as-group");
    click(cx, "session-group-name");
    cx.simulate_input("AdoptedGrid");
    click(cx, "session-group-editor-save");
    cx.run_until_parked();
    draw(cx);
    view.read_with(cx, |root, _| {
        let Some(GridSource::Group(id)) = root.session_grid.source.clone() else {
            panic!("expected GridSource::Group after grid-save-as-group");
        };
        let saved = root.session_groups.get(&id).unwrap();
        assert_eq!(saved.name, "AdoptedGrid");
        assert_eq!(saved.threads, vec![k_a.clone(), k_b.clone()]);
    });

    // Running palette "group.create" while viewing a saved GridSource::Group must NOT steal members.
    view.update(cx, |root, cx| {
        root.dispatch("group.create").unwrap();
        cx.notify();
    });
    draw(cx);
    click(cx, "session-group-name");
    cx.simulate_input("FreshEmptyGroup");
    click(cx, "session-group-editor-save");
    cx.run_until_parked();
    draw(cx);
    view.read_with(cx, |root, _| {
        let Some(GridSource::Group(id)) = root.session_grid.source.clone() else {
            panic!("expected GridSource::Group to remain open");
        };
        let saved = root.session_groups.get(&id).unwrap();
        assert_eq!(saved.name, "AdoptedGrid");
        assert_eq!(saved.threads, vec![k_a.clone(), k_b.clone()]);
        assert_eq!(root.session_grid.threads, vec![k_a, k_b]);
        let fresh = root
            .session_groups
            .groups
            .iter()
            .find(|g| g.name == "FreshEmptyGroup")
            .expect("FreshEmptyGroup created");
        assert!(fresh.threads.is_empty());
    });
}

#[gpui::test]
fn palette_conversation_commands_route_to_grid_tile_in_per_tile_mode(cx: &mut TestAppContext) {
    let mut script = FakeScript::new("grid-palette");
    script.rules.push(FakeRule {
        text: "tile-a-draft".into(),
        events: vec![hisyocode_core::agent::AgentEvent::Approval {
            request: ApprovalRequest {
                id: "approval-tile-a".into(),
                turn_id: "t1".into(),
                item_id: None,
                kind: ApprovalKind::Other {
                    summary: "Tile A approval".into(),
                },
                detail: None,
                reason: None,
                diff: None,
            },
        }],
    });
    let mut live = LivePanel::fake(script);
    live.cwd = "/tmp/example".into();
    let tid_a = live.start().unwrap();
    let tid_b = live.start().unwrap();
    let mut rows = vec![
        session(&tid_a.0, "Alpha", TurnStatus::Completed),
        session(&tid_b.0, "Beta", TurnStatus::Completed),
    ];
    rows[0].turns[0].items.push(TurnItem::AssistantMessage {
        text: "needle first hit".into(),
    });
    rows[0].turns[0].items.push(TurnItem::AssistantMessage {
        text: "needle second hit".into(),
    });
    let k_a = ThreadKey::of(&rows[0]);
    let k_b = ThreadKey::of(&rows[1]);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(rows.clone());
        root.live = live;
        root.list.select(0); // hidden RootView also points at k_a!
        root.composer.set_draft("stale-root-draft");
        root.create_session_group_with_threads("PaletteGrid".into(), vec![k_a.clone(), k_b.clone()])
            .unwrap();
        root
    });
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);
    let gid = view.read_with(cx, |root, _| root.session_groups.groups[0].id.clone());
    view.update(cx, |root, cx| {
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid,
            focus_key: Some(k_a.clone()),
        });
        cx.notify();
    });
    draw(cx);

    let tile_a = view.read_with(cx, |root, _| root.session_grid.tiles[&k_a].clone());

    // 1. find.open targets tile A, runs sync_find, Enter advances hit without sending draft, Escape closes.
    tile_a.update(cx, |pane, cx| {
        pane.composer.set_draft("unsent-during-find");
        cx.notify();
    });
    view.update(cx, |root, cx| {
        root.dispatch_palette_conversation(Some(k_a.clone()), "find.open", None, None)
            .unwrap();
        assert!(root.palette_conversation_pending());
        cx.notify();
    });
    draw(cx);
    assert!(tile_a.read_with(cx, |pane, _| pane.find.open && pane.focus == Focus::Find));
    assert!(!view.read_with(cx, |root, _| root.find.open));
    cx.simulate_input("needle");
    draw(cx);
    cx.executor().advance_clock(Duration::from_millis(50));
    draw(cx);
    let (hits, initial_index) = tile_a.read_with(cx, |pane, _| (pane.find.hits.len(), pane.find.index));
    assert!(hits >= 2, "expected sync_find to populate hits, got {hits}");
    cx.simulate_keystrokes("enter");
    draw(cx);
    tile_a.read_with(cx, |pane, _| {
        assert_ne!(pane.find.index, initial_index, "Enter in find should advance hit");
        assert_eq!(pane.composer.draft, "unsent-during-find", "Enter in find must not send composer draft");
    });
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(tile_a.read_with(cx, |pane, _| pane.find.open && pane.find.query.is_empty()));
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(tile_a.read_with(cx, |pane, _| !pane.find.open && pane.focus == Focus::Composer));

    // 1b. In SharedComposer mode, dispatch("find.open") routes to active tile instead of unmounted RootView find.
    click(cx, "grid-input-SharedComposer");
    draw(cx);
    view.update(cx, |root, cx| {
        root.dispatch("find.open").unwrap();
        cx.notify();
    });
    draw(cx);
    assert!(!view.read_with(cx, |root, _| root.find.open));
    assert!(tile_a.read_with(cx, |pane, _| pane.find.open && pane.focus == Focus::Find));
    assert!(view.read_with(cx, |root, cx| root.tile_find_owns_focus(cx)));
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(tile_a.read_with(cx, |pane, _| !pane.find.open));
    assert!(!view.read_with(cx, |root, cx| root.tile_find_owns_focus(cx)));
    click(cx, "grid-input-PerTile");
    draw(cx);

    // 2. queue.edit targets tile A, not hidden RootView.
    let item_id = view.update(cx, |root, cx| {
        let item = root.queue.enqueue(k_a.clone(), "queued-for-a", 1).unwrap();
        let id = item.id.clone();
        root.sync_grid_tiles(cx);
        id
    });
    tile_a.update(cx, |pane, cx| {
        pane.queue_selected = Some(item_id.clone());
        cx.notify();
    });
    draw(cx);
    view.update(cx, |root, cx| {
        root.dispatch_palette_conversation(Some(k_a.clone()), "queue.edit", None, None)
            .unwrap();
        assert!(root.palette_conversation_pending());
        cx.notify();
    });
    draw(cx);
    assert!(tile_a.read_with(cx, |pane, _| pane.queue_editing.is_some()));
    assert!(view.read_with(cx, |root, _| root.queue_editing.is_none()));
    tile_a.update(cx, |pane, cx| {
        pane.cancel_queue_edit();
        pane.composer.set_draft("tile-a-draft");
        cx.notify();
    });
    draw(cx);

    // 3. composer.send sends tile A's draft, not hidden RootView's stale draft.
    view.update(cx, |root, cx| {
        root.dispatch_palette_conversation(Some(k_a.clone()), "composer.send", None, None)
            .unwrap();
        assert!(root.palette_conversation_pending());
        cx.notify();
    });
    draw(cx);
    let stop = Instant::now() + Duration::from_secs(3);
    loop {
        let got_approval = view.update(cx, |root, cx| {
            root.live.refresh();
            cx.notify();
            root.live
                .pending
                .iter()
                .any(|(owner, req)| *owner == tid_a && req.id == "approval-tile-a")
        });
        if got_approval {
            break;
        }
        assert!(Instant::now() < stop, "tile-a-draft was not sent to tid_a");
        cx.executor().run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(tile_a.read_with(cx, |pane, _| pane.composer.draft.is_empty()));
    assert!(view.read_with(cx, |root, _| root.composer.draft.is_empty()));
}

#[gpui::test]
fn archived_group_member_excluded_from_grid_and_opens_single_view(cx: &mut TestAppContext) {
    let rows = ["a", "b", "c"].map(|id| session(id, id, TurnStatus::Completed));
    let [k_a, k_b, k_c] = rows.each_ref().map(ThreadKey::of);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(rows.to_vec());
        root.create_session_group_with_threads(
            "ArchiveGroup".into(),
            vec![k_a.clone(), k_b.clone(), k_c.clone()],
        )
        .unwrap();
        let now = root.sidebar.now_ms;
        root.sidebar.store.archive(k_a.clone(), now);
        root
    });
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);
    let gid = view.read_with(cx, |root, _| root.session_groups.groups[0].id.clone());

    // Opening the group focusing archived A excludes A and activates B.
    view.update(cx, |root, cx| {
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid.clone(),
            focus_key: Some(k_a.clone()),
        });
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.session_grid_shown());
        assert_eq!(root.session_grid.threads, vec![k_b.clone(), k_c.clone()]);
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_b));
    });

    // Clicking archived group member A closes the grid and opens A in Single view.
    view.update(cx, |root, cx| {
        root.select_sidebar_conversation(&k_a);
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.session_grid_shown());
        assert_eq!(root.displayed_key().as_ref(), Some(&k_a));
    });

    // Archiving active member B while the group grid is open removes B and promotes C.
    view.update(cx, |root, cx| {
        root.session_grid.requests.push(GridRequest::OpenGroup {
            group_id: gid,
            focus_key: Some(k_b.clone()),
        });
        cx.notify();
    });
    draw(cx);
    view.update(cx, |root, cx| {
        root.archive_keys_now(std::slice::from_ref(&k_b)).unwrap();
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.session_grid_shown());
        assert_eq!(root.session_grid.threads, vec![k_c.clone()]);
        assert_eq!(root.session_grid.active_key.as_ref(), Some(&k_c));
    });
}
