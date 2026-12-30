use super::*;
use hisyocode_core::agent::FakeScript;

fn draw(cx: &mut gpui::VisualTestContext) {
    cx.update(crate::ui_diagnostics::draw_for_bounds);
}

fn click(cx: &mut gpui::VisualTestContext, id: &'static str) {
    draw(cx);
    let bounds = cx.debug_bounds(id).unwrap_or_else(|| panic!("missing {id}"));
    cx.simulate_mouse_move(bounds.center(), None, gpui::Modifiers::default());
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
}

#[gpui::test]
fn project_sidebar_and_editor_create_update_and_delete(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.refresh.home = Some(home.path().to_owned());
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));
    draw(cx);
    assert!(cx.debug_bounds("projects-heading").unwrap().bottom() <= cx.debug_bounds("workspace-heading").unwrap().top());
    click(cx, "project-create");
    click(cx, "project-save");
    view.read_with(cx, |root, _| {
        assert_eq!(root.project_editor.as_ref().unwrap().error.as_deref(), Some(root.label("名前を入力してください")));
    });
    click(cx, "project-name");
    cx.simulate_input("Release");
    click(cx, "project-goal");
    cx.simulate_input("Ship");
    click(cx, "project-instructions");
    cx.simulate_keystrokes("a enter b");
    click(cx, "project-save");
    let [created]: [AgentProject; 1] = agent_projects::list(home.path()).unwrap().try_into().unwrap();
    assert_eq!((&*created.name, &*created.goal, &*created.instructions), ("Release", "Ship", "a\nb"));
    assert!(created.folders.is_empty());
    view.read_with(cx, |root, _| {
        let (group, _) = Projects::group(&created);
        assert!(root.sidebar_sections().iter().any(|(id, name, keys)| id == &group && name == "Release" && keys.is_empty()));
    });
    view.update(cx, |root, cx| {
        root.edit_agent_project(Some(created.id.clone()));
        root.start_folder_picker(String::new());
        root.select_browser_folder(home.path().to_string_lossy().into_owned());
        cx.notify();
    });
    click(cx, "project-save");
    let saved = agent_projects::load(home.path(), &created.id).unwrap().unwrap();
    assert_eq!(saved.folders[0].path, home.path().to_string_lossy());
    view.update(cx, |root, cx| {
        root.edit_agent_project(Some(created.id.clone()));
        cx.notify();
    });
    click(cx, "project-remove");
    cx.simulate_keystrokes("enter");
    assert!(agent_projects::load(home.path(), &created.id).unwrap().is_some());
    click(cx, "confirm-yes");
    assert!(agent_projects::list(home.path()).unwrap().is_empty());
}

#[gpui::test]
fn project_thread_picker_orders_available_threads_and_adds_two(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let project = agent_projects::create(
        home.path(), "Release".into(), String::new(), String::new(),
        vec![ProjectFolder { location: Location::Native, remote: None, path: "/work/release".into() }],
    ).unwrap();
    let other = agent_projects::create(home.path(), "Other".into(), String::new(), String::new(), vec![]).unwrap();
    let (group, _) = Projects::group(&project);
    let session = |id, title, folder, at| {
        let mut session = super::super::tests::session(id, title, TurnStatus::Completed);
        session.cwd = Some(PathBuf::from(folder));
        session.updated_at = Some(at);
        session
    };
    let newer = session("newer", "Newer", "/work/release/src", 2000);
    let older = session("older", "Older", "/work/release", 1000);
    let outside = session("outside", "Outside", "/work/release-other", 3000);
    let assigned = session("assigned", "Assigned", "/work/release", 4000);
    let archived = session("archived", "Archived", "/work/release", 5000);
    let deleted = session("deleted", "Deleted", "/work/release", 6000);
    let mut child = session("child", "Child", "/work/release", 7000);
    child.parent = Some(newer.id.clone());
    let (newer_key, outside_key, assigned_key) = (ThreadKey::of(&newer), ThreadKey::of(&outside), ThreadKey::of(&assigned));
    agent_projects::set_project(home.path(), &assigned_key, Some(other.id.clone())).unwrap();
    hisyocode_core::event_replay::append(home.path(), &hisyocode_core::agent::ThreadEvent {
        thread_id: ThreadId("newer".into()),
        seq: 1,
        at_ms: 2000,
        event: hisyocode_core::agent::AgentEvent::Started {
            native_session_id: "native-newer".into(),
            model: "model".into(),
        },
    }).unwrap();
    let archived_key = ThreadKey::of(&archived);
    let deleted_key = ThreadKey::of(&deleted);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![outside, older, assigned, archived, deleted, child, newer]);
        root.refresh.home = Some(home.path().to_owned());
        root.sidebar.store.threads.entry(archived_key).or_default().placement = threads::Placement::Archived { at: 5000 };
        root.sidebar.store.threads.entry(deleted_key).or_default().placement = threads::Placement::Deleted { at: 6000 };
        root.reload_agent_projects();
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));
    draw(cx);
    let heading = cx.debug_bounds(format!("section-{group}").leak()).unwrap().center();
    cx.simulate_mouse_down(heading, gpui::MouseButton::Right, gpui::Modifiers::default());
    click(cx, "project-add-threads-menu");
    draw(cx);
    let row = |cx: &mut gpui::VisualTestContext, id| cx.debug_bounds(id).unwrap();
    assert!(row(cx, "project-thread-row-codex/newer").top() < row(cx, "project-thread-row-codex/older").top());
    let outside_top = row(cx, "project-thread-row-codex/outside").top();
    assert!(row(cx, "project-thread-row-codex/older").top() < outside_top);
    for id in ["assigned", "archived", "deleted", "child"] {
        assert!(cx.debug_bounds(format!("project-thread-row-codex/{id}").leak()).is_none());
    }
    click(cx, "project-thread-add");
    assert_eq!(agent_projects::project_of(home.path(), &newer_key).unwrap(), None);
    cx.simulate_keystrokes("enter tab space");
    click(cx, "project-thread-query");
    draw(cx);
    view.read_with(cx, |root, _| assert_eq!(root.input_target(), Some(InputField::ProjectThreadQuery)));
    cx.simulate_input("release-other");
    draw(cx);
    view.read_with(cx, |root, _| assert_eq!(root.project_thread_picker.as_ref().unwrap().query, "release-other"));
    assert!(row(cx, "project-thread-row-codex/outside").top() < outside_top);
    cx.simulate_keystrokes("down space tab tab enter");

    for key in [newer_key, outside_key, ThreadKey("codex/native-newer".into())] {
        assert_eq!(agent_projects::project_of(home.path(), &key).unwrap(), Some(project.id.clone()), "{key:?}");
    }
    assert_eq!(agent_projects::project_of(home.path(), &assigned_key).unwrap(), Some(other.id));
    view.read_with(cx, |root, _| {
        assert!(root.project_thread_picker.is_none());
        assert_eq!(
            root.sidebar.visible_toast().unwrap().message,
            i18n::project_threads_added(root.fill.prefs.language, 2),
        );
    });
}

#[gpui::test]
fn project_thread_menu_moves_the_switched_row_and_its_child(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::providers::provider_switch::{SwitchChain, SwitchSegment};
    let home = tempfile::tempdir().unwrap();
    let project = agent_projects::create(home.path(), "Release".into(), String::new(), String::new(), vec![]).unwrap();
    let (group, _) = Projects::group(&project);
    hisyocode_core::event_replay::append(home.path(), &hisyocode_core::agent::ThreadEvent {
        thread_id: ThreadId("segment".into()),
        seq: 1,
        at_ms: 1,
        event: hisyocode_core::agent::AgentEvent::Started {
            native_session_id: "native-segment".into(),
            model: "model".into(),
        },
    }).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut parent = super::super::tests::session("parent", "Parent", TurnStatus::Running);
        let mut child = super::super::tests::session("child", "Child", TurnStatus::Running);
        let mut segment = super::super::tests::session("segment", "Segment", TurnStatus::Running);
        segment.agent = AgentKind::Claude;
        parent.cwd = Some(home.path().to_owned());
        child.parent = Some(parent.id.clone());
        let anchor = ThreadKey::of(&parent);
        let active = ThreadKey::of(&segment);
        let mut root = RootView::with_sessions(vec![parent, child, segment]);
        root.refresh.home = Some(home.path().to_owned());
        root.term_base = Some(home.path().to_owned());
        root.live = LivePanel::fake(FakeScript::new("native"));
        root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
            name: "Workspace".into(), folder: home.path().to_string_lossy().into_owned(), ..Default::default()
        });
        root.provider_switch.store.chains.insert(anchor.clone(), SwitchChain {
            anchor: anchor.clone(),
            segments: vec![
                SwitchSegment { key: anchor.clone(), provider: "codex".into(), model: None, started_at: None },
                SwitchSegment { key: active.clone(), provider: "claude".into(), model: None, started_at: None },
            ],
            pending: None,
        });
        hisyocode_core::providers::provider_switch::save(home.path(), &root.provider_switch.store).unwrap();
        root.list.select(0);
        root.sync_provider_switch(None);
        root.reload_agent_projects();
        root
    });
    cx.simulate_resize(gpui::size(px(1280.), px(900.)));
    click(cx, "thread-actions");
    click(cx, "thread-menu-project");
    click(cx, "thread-project-option-1");
    view.read_with(cx, |root, _| {
        assert_eq!(root.displayed_key(), Some(ThreadKey("codex/parent".into())));
        assert!(root.last_error.is_none(), "{:?}", root.last_error);
        assert!(!root.thread_actions_open, "project choice should close the thread menu");
    });
    for key in ["codex/parent", "claude/segment", "claude/native-segment"] {
        assert_eq!(agent_projects::project_of(home.path(), &ThreadKey(key.into())).unwrap(), Some(project.id.clone()), "{key}");
    }
    view.update(cx, |root, cx| {
        let parent = ThreadKey("codex/parent".into());
        let child = ThreadKey("codex/child".into());
        let (sections, parents, _) = root.sidebar_layout();
        assert_eq!(parents.get(&child), Some(&parent));
        for key in [parent, child] {
            let ids: Vec<_> = sections.iter().filter(|(_, _, keys)| keys.contains(&key))
                .map(|(id, _, _)| id.as_str()).collect();
            assert_eq!(ids.len(), 1);
            assert!(ids[0].starts_with(&group));
        }
        root.workspaces.grouped = Some(false);
        assert!(root.sidebar_sections().iter().any(|(id, _, keys)| id.starts_with(&group) && !keys.is_empty()));
        cx.notify();
    });
    draw(cx);
    let row = cx.debug_bounds("thread-codex/parent").unwrap().center();
    cx.simulate_mouse_down(row, gpui::MouseButton::Right, gpui::Modifiers::default());
    click(cx, "thread-menu-project");
    click(cx, "thread-project-option-0");
    for key in ["codex/parent", "claude/segment", "claude/native-segment"] {
        assert_eq!(agent_projects::project_of(home.path(), &ThreadKey(key.into())).unwrap(), None);
    }
    assert!(!view.read_with(cx, |root, _| root.sidebar_sections().iter()
        .any(|(id, _, keys)| id.starts_with(&group) && !keys.is_empty())));
}

#[gpui::test]
fn project_plus_launches_in_first_folder_and_other_new_threads_stay_outside(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let first = home.path().join("first");
    std::fs::create_dir(&first).unwrap();
    let project = agent_projects::create(home.path(), "Release".into(), String::new(), String::new(), vec![
        ProjectFolder { path: first.to_string_lossy().into_owned(), location: Location::Native, remote: None },
        ProjectFolder { path: home.path().to_string_lossy().into_owned(), location: Location::Native, remote: None },
    ]).unwrap();
    let plus = format!("project-new-{}", project.id).leak();
    let group = format!("section-{}", Projects::group(&project).0).leak();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.refresh.home = Some(home.path().to_owned());
        root.term_base = Some(home.path().to_owned());
        let mut script = FakeScript::new("native-project");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::fake(script);
        hisyocode_core::event_replay::persist_supervised(home.path().to_owned(), &root.live.supervisor_handle().unwrap());
        root.reload_agent_projects();
        root
    });
    draw(cx);
    let header = cx.debug_bounds(group).unwrap().center();
    cx.simulate_mouse_move(header, None, gpui::Modifiers::default());
    click(cx, plus);
    view.update(cx, |root, _| {
        assert_eq!(root.new_thread.project.as_ref(), Some(&project.id));
        root.open_new_thread().unwrap();
        assert_eq!(root.new_thread.project, None);
        root.open_project_thread(project.id.clone()).unwrap();
        root.close_new_thread();
        root.open_new_thread().unwrap();
        assert_eq!(root.new_thread.project, None);
        root.open_project_thread(project.id.clone()).unwrap();
        root.type_text("Launch");
        root.dispatch("composer.send").unwrap();
        let threads = root.live.supervisor_handle().unwrap().list();
        assert_eq!(threads.len(), 1);
        assert_eq!(Path::new(&root.live.cwd), first);
        assert_eq!(agent_projects::project_of(home.path(), &ThreadKey::of_agent(&threads[0])).unwrap(), Some(project.id));
    });
}

#[gpui::test]
fn a_new_project_thread_shows_and_passes_every_project_folder(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let paths = ["skills", "prism"].map(|name| {
        let path = home.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path.to_string_lossy().into_owned()
    });
    let folder = |path: &str, location| ProjectFolder { path: path.into(), location, remote: None };
    let project = agent_projects::create(home, "Prism".into(), String::new(), String::new(), vec![
        folder(&paths[0], Location::Native), folder(&paths[1], Location::Native),
        folder("/elsewhere", Location::Wsl { distro: "Other".into() }),
    ]).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.refresh.home = Some(home.to_owned());
        root.term_base = Some(home.to_owned());
        let mut script = FakeScript::new("native-project-folders");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::fake(script);
        root.reload_agent_projects();
        root.open_project_thread(project.id.clone()).unwrap();
        root
    });
    let additional = |root: &RootView| {
        root.composer_additional_folders(&hisyocode_core::agent::ProviderId("codex".into()), &root.new_thread.cwd)
    };
    draw(cx);
    assert!(cx.debug_bounds("fresh-workspace-folder-1").is_some());
    view.read_with(cx, |root, _| {
        assert_eq!(root.new_thread.cwd, paths[0]);
        assert_eq!(additional(root), [paths[1].clone()]);
    });
    click(cx, "fresh-folder");
    draw(cx);
    click(cx, "workspace-folder-option-1");
    view.update(cx, |root, _| {
        assert_eq!(root.new_thread.cwd, paths[1]);
        assert_eq!(additional(root), [paths[0].clone()]);
        root.open_new_thread().unwrap();
        assert!(additional(root).is_empty());
    });
}

#[gpui::test]
fn a_project_without_a_coordinator_starts_with_one_and_later_threads_are_ordinary(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let project = agent_projects::create(home, "Release".into(), String::new(), String::new(), vec![
        ProjectFolder { path: home.to_string_lossy().into_owned(), location: Location::Native, remote: None },
    ]).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.refresh.home = Some(home.to_owned());
        root.term_base = Some(home.to_owned());
        let mut script = FakeScript::new("native-project");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::fake(script);
        hisyocode_core::event_replay::persist_supervised(home.to_owned(), &root.live.supervisor_handle().unwrap());
        root.reload_agent_projects();
        root.open_project_thread(project.id.clone()).unwrap();
        root
    });
    let plus = format!("project-new-{}", project.id).leak();
    let coordinator = |root: &RootView| root.fresh_project_launch().unwrap().coordinator;
    draw(cx);
    assert!(cx.debug_bounds(plus).is_some());
    let key = view.update(cx, |root, _| {
        assert!(coordinator(root));
        root.type_text("Coordinate");
        root.dispatch("composer.send").unwrap();
        root.displayed_key().unwrap()
    });
    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator.as_ref(), Some(&key));
    draw(cx);
    assert!(cx.debug_bounds(plus).is_none());
    view.update(cx, |root, _| {
        root.open_project_thread(project.id.clone()).unwrap();
        assert!(!coordinator(root));
        root.type_text("Ordinary");
        root.dispatch("composer.send").unwrap();
        let ordinary = root.displayed_key().unwrap();
        let members = agent_projects::members(home).unwrap();
        assert!(members[&key].coordinator && !members[&ordinary].coordinator);
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator.as_ref(), Some(&key));
        root.sidebar.store.archive(key.clone(), root.sidebar.now_ms);
        root.open_project_thread(project.id.clone()).unwrap();
        assert!(coordinator(root));
    });
    draw(cx);
    assert!(cx.debug_bounds(plus).is_some());
}

#[gpui::test]
fn thread_menu_replaces_the_coordinator_and_nests_its_past_launches(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent};
    use hisyocode_core::event_replay::{self, ThreadMeta};

    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let project = agent_projects::create(home, "Release".into(), String::new(), String::new(), vec![]).unwrap();
    let key = |id: &str| ThreadKey(format!("codex/{id}"));
    for id in ["h-previous", "h-main", "h-child", "h-elsewhere"] {
        event_replay::save_meta(home, &ThreadMeta {
            thread_id: id.into(), agent: "codex".into(), cwd: None, location: None, title: None,
            native_session_id: None, model: None, parent: None, account_profile: None, side_session: false,
        }).unwrap();
        event_replay::append(home, &ThreadEvent {
            thread_id: ThreadId(id.into()), seq: 1, at_ms: 1,
            event: AgentEvent::Started { native_session_id: format!("native-{id}"), model: "model".into() },
        }).unwrap();
    }
    let other = agent_projects::create(home, "Other".into(), String::new(), String::new(), vec![]).unwrap();
    agent_projects::set_projects(home, &["h-previous", "h-main", "h-child"].map(key), Some(project.id.clone())).unwrap();
    agent_projects::set_project(home, &key("h-elsewhere"), Some(other.id)).unwrap();
    tasks::set_coordinator(home, &project.id, key("h-previous")).unwrap();
    for (index, child) in ["h-child", "h-elsewhere"].into_iter().enumerate() {
        for (phase, kind, text) in [
            (ItemPhase::Started, ItemKind::ToolCall, "mcp__hisyocode__hisyocode_thread_launch {}".to_owned()),
            (ItemPhase::Completed, ItemKind::Other { name: "tool_result".into() }, format!(r#"{{"thread_id":"{child}"}}"#)),
        ] {
            event_replay::append(home, &ThreadEvent {
                thread_id: ThreadId("h-main".into()), seq: 2 + index as u64 * 2 + u64::from(phase == ItemPhase::Completed), at_ms: 2,
                event: AgentEvent::Item {
                    turn_id: "turn".into(), item_id: format!("call-{index}"), phase, kind, text, exit_code: None, outcome: None,
                },
            }).unwrap();
        }
    }
    let (view, cx) = cx.add_window_view(|_, _| {
        let sessions = ["h-previous", "h-main", "h-child", "h-elsewhere"].map(|id| {
            super::super::tests::session(id, id, TurnStatus::Completed)
        });
        let mut root = RootView::with_sessions(sessions.to_vec());
        root.refresh.home = Some(home.to_owned());
        root.term_base = Some(home.to_owned());
        root.sidebar = Sidebar::load_from(home.to_owned());
        root.live = LivePanel::fake(FakeScript::new("native"));
        root.reload_agent_projects();
        root.list.select(1);
        root
    });
    cx.simulate_resize(gpui::size(px(1280.), px(900.)));
    view.read_with(cx, |root, _| assert!(root.sidebar_layout().1.is_empty()));
    click(cx, "thread-actions");
    click(cx, "thread-menu-project");
    click(cx, "thread-coordinate");

    assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key("h-main")));
    let members = agent_projects::members(home).unwrap();
    assert!(members[&key("h-main")].coordinator && !members[&key("h-previous")].coordinator);
    assert_eq!(members[&key("h-previous")].project.as_ref(), Some(&project.id));
    view.read_with(cx, |root, _| {
        assert!(root.last_error.is_none(), "{:?}", root.last_error);
        assert!(!root.thread_actions_open);
        assert_eq!(root.fill.status.as_deref(), Some("調整役にしました"));
        assert!(!root.can_become_coordinator(&key("h-main")) && root.can_become_coordinator(&key("h-previous")));
        let (sections, parents, _) = root.sidebar_layout();
        assert_eq!(parents, BTreeMap::from([(key("h-child"), key("h-main"))]));
        let (group, _) = Projects::group(&project);
        assert_eq!(sections.iter().find(|(id, _, _)| *id == format!("{group}/coordinator")).unwrap().2, [key("h-main")]);
        assert_eq!(root.sidebar.store.threads[&key("h-elsewhere")].launched_by, Some(key("h-main")));
    });
    draw(cx);
    let parent = cx.debug_bounds("thread-codex/h-main").unwrap();
    let child = cx.debug_bounds("thread-codex/h-child").unwrap();
    assert!(child.top() >= parent.bottom() && child.left() > parent.left());
    assert!(cx.debug_bounds("thread-coordinator-codex/h-main").is_some());
    view.update(cx, |root, _| {
        assert!(root.visible_sidebar_keys().contains(&key("h-child")));
        root.open_children.insert(key("h-main"), false);
        assert!(!root.visible_sidebar_keys().contains(&key("h-child")));

        // AI を切り替えると、次の依頼は新しいスレッドで始まる。調整役も引き継ぐ。
        let pending = hisyocode_core::providers::provider_switch::PendingSwitch {
            provider: "claude".into(), model: None, effort: None, budget_bytes: 0,
            handoff_prompt: String::new(), handoff_bytes: 0, handoff_clips: 0, truncated: false,
        };
        for (id, coordinator) in [("h-main", true), ("h-previous", false)] {
            let mut session = root.sidebar_session(&key(id)).unwrap().clone();
            session.cwd = Some(home.to_owned());
            let Ok(super::super::LocalSendTarget::SwitchProvider { params, .. }) = root.provider_switch_target(&session, &pending)
                else { panic!("missing switch target") };
            assert_eq!(params.project.unwrap().coordinator, coordinator, "{id}");
        }
    });
}

#[gpui::test]
fn project_goal_undo_does_not_cross_editor_projects(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let project_a = agent_projects::create(home.path(), "A".into(), "goal".into(), String::new(), vec![]).unwrap();
    let project_b = agent_projects::create(home.path(), "B".into(), String::new(), String::new(), vec![]).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.refresh.home = Some(home.path().to_owned());
        root.reload_agent_projects();
        root
    });
    view.update(cx, |root, _| {
        root.edit_agent_project(Some(project_a.id.clone()));
        let field = InputField::AgentProject(Field::Goal);
        root.commit_input(field, "goal".into(), 4);
        root.commit_input(field, String::new(), 0);
        assert_eq!(root.project_editor.as_ref().unwrap().goal, "");
        root.close_project_editor();
        root.edit_agent_project(Some(project_b.id.clone()));
        assert!(!root.apply_text_history(field, false));
        assert_eq!(root.project_editor.as_ref().unwrap().goal, "");
    });
}
