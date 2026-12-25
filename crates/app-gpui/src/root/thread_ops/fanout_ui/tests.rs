use super::*;
use hisyocode_core::agent::{AgentEvent, FakeAdapter, FakeRule, FakeScript, ItemKind, ItemPhase, ThreadEvent};
use hisyocode_core::event_replay::{self, ThreadMeta};

fn fake(provider: &str) -> Arc<dyn AgentClient> {
    let mut script = FakeScript::new(format!("fake-{provider}"));
    script.provider_id = Some(provider.into());
    Arc::new(crate::live::LocalAgent::new(vec![Arc::new(FakeAdapter::new(script))]))
}

#[test]
fn remote_fanout_records_launch_computer_and_route_and_keeps_successes() {
    let folder = tempfile::tempdir().unwrap();
    let local = fake("claude");
    let remote = fake("opencode");
    let route = hisyocode_core::text::links::Route::direct("http://100.64.0.1:17475".into());
    let targets = [
        multimodel::parse_targets("claude:opus", "claude", &Location::Native, None),
        multimodel::parse_targets("codex", "claude", &Location::Native, Some("missing")),
        multimodel::parse_targets("opencode:model", "claude", &Location::Native, Some("lab")),
    ]
    .concat();
    let group = send_targets(FanoutSend {
        project_source: None,
        project: None,
        id: "mixed".into(),
        prompt: "README を直す".into(),
        images: Vec::new(),
        cwd: folder.path().into(),
        source_location: Location::Native,
        home: folder.path().into(),
        targets,
        use_worktree: false,
        permission: PermissionMode::Auto,
        account: None,
        account_source: None,
        local: local.clone(),
        remotes: BTreeMap::from([("lab".into(), (remote.clone(), "Lab".into(), route.clone()))]),
    });
    assert_eq!(group.entries.len(), 3);
    let local_thread = ThreadId(local_thread_id(group.entries[0].key.as_ref().unwrap()).to_owned());
    assert!(group.entries[0].error.is_none());
    assert!(group.entries[1].error.is_some() && group.entries[1].key.is_none());
    let (_, thread) = remote_key(group.entries[2].key.as_ref().unwrap()).unwrap();
    let remote_thread = ThreadId(thread.into());
    assert!(group.entries[2].error.is_none());
    assert_eq!(group.entries[2].launch_computer.as_deref(), Some("Lab"));
    assert_eq!(group.entries[2].launch_route.as_ref(), Some(&route));

    let key = group.entries[2].key.as_ref().unwrap();
    let path = folder.path().join("fanout.json");
    let mut store = FanoutStore::default();
    store.insert(group.clone());
    store.save_atomic(&path).unwrap();
    let mut root = RootView::with_sessions(Vec::new());
    root.fanout_ui.store = FanoutStore::load(&path).unwrap();
    assert_eq!(root.remote_launch_route(key), Some(&route));

    for (client, thread, provider, model, mode) in [
        (local, local_thread, "claude", "opus", PermissionMode::Auto),
        (remote, remote_thread, "opencode", "model", PermissionMode::Supervised),
    ] {
        let supervisor = client.supervisor_handle().unwrap();
        let (id, params, _) = supervisor.start_meta(&thread).unwrap();
        assert_eq!(id.as_str(), provider);
        assert_eq!(params.model.as_deref(), Some(model));
        assert_eq!(params.location, Location::Native);
        assert_eq!(params.cwd, folder.path());
        assert_eq!(params.permission_mode, mode);
        let info = client.list().unwrap().into_iter().find(|info| info.thread_id == thread).unwrap();
        assert_eq!(info.prompt_title.as_deref(), Some(group.prompt.as_str()));
    }
    assert!(failure_notice(&group).unwrap().contains("1 件に送信できませんでした"));
}

fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
}

#[gpui::test]
fn fanout_send_inherits_account_and_opens_local_comparison(cx: &mut gpui::TestAppContext) {
    const PROMPT: &str = "README を直す";
    let folder = tempfile::tempdir().unwrap();
    let cwd = folder.path().to_path_buf();
    let origin = ThreadId("h-fanout-source".into());
    event_replay::persist(&cwd, &ThreadEvent {
        thread_id: origin.clone(),
        seq: 1,
        at_ms: 1,
        event: AgentEvent::Started { native_session_id: "existing-claude".into(), model: "opus".into() },
    }, None).unwrap();
    event_replay::save_meta(&cwd, &ThreadMeta {
        side_session: false,
        account_profile: Some("work".into()),
        thread_id: origin.0.clone(),
        agent: "claude".into(),
        cwd: Some(cwd.to_string_lossy().into_owned()),
        location: Some(Location::Native),
        title: None,
        native_session_id: Some("existing-claude".into()),
        model: Some("opus".into()),
        parent: None,
    }).unwrap();
    let adapters = ["claude", "codex"].into_iter().map(|provider| {
        let mut script = FakeScript::new(format!("fake-{provider}"));
        script.provider_id = Some(provider.into());
        script.rules.push(FakeRule {
            text: PROMPT.into(),
            events: vec![AgentEvent::Item {
                turn_id: "send".into(),
                item_id: "reply".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage,
                text: format!("{provider} の返答"),
                exit_code: None,
                outcome: None,
            }],
        });
        Arc::new(FakeAdapter::new(script)) as Arc<dyn hisyocode_core::agent::Adapter>
    }).collect();
    let local = crate::live::LocalAgent::new(adapters);
    let supervisor = local.supervisor_handle().unwrap();
    event_replay::persist_supervised(cwd.clone(), &supervisor);
    let (replied, replies) = std::sync::mpsc::channel();
    supervisor.subscribe(Arc::new(move |event| {
        if matches!(event.event, AgentEvent::Item { kind: ItemKind::AgentMessage, .. }) {
            let _ = replied.send(event.thread_id.clone());
        }
    }));
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.load_phone_test_home(cwd.clone());
        root.live = LivePanel::new(Box::new(local));
        root.select_key(&ThreadKey(format!("claude/{}", origin.0)));
        root.composer.draft = PROMPT.into();
        root
    });
    let [first_key, second_key] = view.update(cx, |root, cx| {
        root.desktop_services = true;
        let targets = root.parsed_fanout_targets("claude:opus, codex");
        root.submit_fanout(targets, false).unwrap();
        let (_, work) = root.manual_jobs.pop_front().unwrap();
        work().unwrap()(root).unwrap();
        assert!(root.fanout_ui.select.is_some());
        assert_eq!(root.displayed_key(), Some(ThreadKey(format!("claude/{}", origin.0))));

        let replied: BTreeSet<_> = (0..2)
            .map(|_| replies.recv_timeout(Duration::from_secs(5)).unwrap().0)
            .collect();
        let entries = &root.fanout_ui.store.groups[0].entries;
        let keys = std::array::from_fn(|index| {
            let entry = &entries[index];
            let key = entry.key.clone().unwrap();
            let id = local_thread_id(&key);
            assert!(replied.contains(id));
            let (_, params, _) = supervisor.start_meta(&ThreadId(id.to_owned())).unwrap();
            assert_eq!(params.account_profile.as_deref(), (index == 0).then_some("work"));
            let session = session_list::load_thread(&cwd, id, Some(&supervisor)).unwrap();
            assert_eq!(ThreadKey::of(&session), key);
            assert!(latest_reply(&session).is_some());
            root.list.push(session);
            key
        });
        root.drive_fanout(cx);
        assert_eq!(root.displayed_key().as_ref(), Some(&keys[0]));
        assert!(root.fanout_ui.select.is_none());
        assert_eq!(root.fanout_ui.store.group_for_key(&keys[0]).unwrap().prompt, PROMPT);
        root.desktop_services = false;
        cx.notify();
        keys
    });
    cx.simulate_resize(gpui::size(px(1500.), px(960.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("fanout-compare-bar").is_some());
    click(cx, "fanout-chip-1");
    view.update(cx, |root, _| assert_eq!(root.displayed_key(), Some(second_key.clone())));
    click(cx, "fanout-open-comparison");
    assert!(cx.debug_bounds("fanout-compare-modal").is_some());
    let left = cx.debug_bounds("fanout-column-0").unwrap();
    let right = cx.debug_bounds("fanout-column-1").unwrap();
    assert!(left.origin.x < right.origin.x);
    view.update(cx, |root, cx| {
        let second = root.list.index_of(&second_key).unwrap();
        root.list.sessions[second].turns.clear();
        root.fanout_ui.diff = None;
        root.drive_fanout_comparison(cx);
        let cache = root.fanout_ui.diff.as_mut().unwrap();
        let rows = cache.job.take().unwrap().0.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert!(rows[0].reply.is_none());
        assert_eq!(rows[1].reply.as_deref(), Some("codex の返答"));
        cache.rows = rows;
    });
    click(cx, "fanout-diff-0");
    view.update(cx, |root, _| {
        assert!(!root.fanout_modal_open());
        assert_eq!(root.displayed_key(), Some(first_key));
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
    });
}

#[test]
fn fanout_pending_selection_yields_to_user_navigation() {
    let source = super::super::test_session("source", "元の会話", TurnStatus::Completed);
    let other = super::super::test_session("other", "別の会話", TurnStatus::Completed);
    let sent = super::super::test_session("sent", "送り先", TurnStatus::Completed);
    let source_key = ThreadKey::of(&source);
    let other_key = ThreadKey::of(&other);
    let sent_key = ThreadKey::of(&sent);
    let mut root = RootView::with_sessions(vec![source, other]);
    root.select_key(&source_key);
    root.fanout_ui.select = Some((root.selection_revision, sent_key, None));
    assert!(!root.finish_fanout_selection());
    root.select_key(&other_key);
    root.list.push(sent);
    assert!(root.finish_fanout_selection());
    assert!(root.fanout_ui.select.is_none());
    assert_eq!(root.displayed_key(), Some(other_key));
}

#[test]
fn fanout_worktree_defaults_to_git_folders_including_subdirectories() {
    let folder = tempfile::tempdir().unwrap();
    let nested = folder.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let mut root = RootView::new();
    root.new_thread.open = true;
    root.new_thread.cwd = nested.to_string_lossy().into_owned();
    root.open_fanout_dialog();
    assert!(!root.fanout_ui.dialog.as_ref().unwrap().use_worktree);

    let status = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(folder.path())
        .status().unwrap();
    assert!(status.success());
    root.open_fanout_dialog();
    assert!(root.fanout_ui.dialog.as_ref().unwrap().use_worktree);
}

#[gpui::test]
fn fanout_comparison_columns_scroll_sideways_with_a_bar(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.fanout_ui.store.groups.push(FanoutGroup {
            id: "wide".into(), prompt: "直す".into(), created_at: 1, base_rev: None, source_cwd: "/work".into(),
            entries: (0..6).map(|index| FanoutEntry {
                launch_computer: None, launch_route: None, key: None, provider: "claude".into(), model: None,
                location: Location::Native, remote: None, cwd: "/work".into(), branch: None,
                error: Some(format!("起動できませんでした {index}")),
            }).collect(),
        });
        root.fanout_ui.compare = Some("wide".into());
        root
    });
    cx.simulate_resize(gpui::size(px(1000.), px(700.)));
    crate::ui::scroll_tests::draw(cx);
    let columns = view.read_with(cx, |root, _| root.fanout_ui.columns_scroll.clone());
    let first = cx.debug_bounds("fanout-column-0").unwrap();
    crate::ui::scroll_tests::wheel(cx, first.center(), 0., -50.);
    assert_eq!(columns.offset().x, px(0.), "a vertical wheel does not move the columns");
    crate::ui::scroll_tests::wheel(cx, first.center(), -50., 0.);
    assert_eq!(cx.debug_bounds("fanout-column-0").unwrap().left(), first.left() - px(50.));
    crate::ui::scroll_tests::assert_bar_row_drags(cx, "fanout-columns-bar", "fanout-column-0", "fanout-column-5");
}

#[gpui::test]
fn fanout_empty_draft_dialog_can_close_with_escape(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.live = LivePanel::fake(FakeScript::new("empty"));
        root
    });
    view.update(cx, |root, cx| {
        root.dispatch("thread.fanoutDialog").unwrap();
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("fanout-dialog").is_some());
    click(cx, "fanout-submit");
    assert!(cx.debug_bounds("fanout-dialog").is_some());
    cx.simulate_keystrokes("escape");
    view.update(cx, |root, _| assert!(!root.fanout_modal_open()));
}
