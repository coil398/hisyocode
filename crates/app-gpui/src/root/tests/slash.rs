use super::*;

pub(super) fn slash_command(name: &str, description: &str) -> SlashCommand {
    SlashCommand { name: name.into(), description: description.into() }
}

fn completion_thread(id: &str, provider: &str, commands: Vec<SlashCommand>) -> ThreadInfo {
    ThreadInfo {
        parent: None,
        delegated: false,
        account_profile: None,
        thread_id: ThreadId(id.into()),
        provider: ProviderId(provider.into()),
        native_session_id: None,
        status: SessionStatus::Idle,
        pending_approvals_count: 0,
        started_at_ms: 0,
        location: Location::Native,
        supports_images: false,
        prompt_title: None,
        available_commands: Some(commands), sidebar: None,
        last_outcome: None,
    }
}

pub(super) fn root_with_slash_commands(row: Session, commands: Vec<SlashCommand>) -> RootView {
    let thread = completion_thread(&row.id.0, session_list::runtime_name(&row.agent), commands);
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.live.threads.push(thread);
    root
}

fn scrollable_slash_commands() -> Vec<SlashCommand> {
    (0..20).map(|index| slash_command(&format!("skill-{index:02}"), &format!("説明 {index}"))).collect()
}

#[test]
fn app_slash_executes_before_the_queue_and_fresh_launch() {
    let mut row = session("slash-commands", "Slash", TurnStatus::Running);
    row.agent = AgentKind::Codex;
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.focus = Focus::Composer;
    root.composer.send_mode = "queue".into();
    root.composer.set_draft("/mcp");
    root.handle_key("enter").unwrap();
    assert_eq!(root.panel_tab(), Some(PanelTab::Mcp));
    assert!(root.composer.draft.is_empty());
    assert!(root.queue.threads.is_empty());

    root.open_new_thread().unwrap();
    root.composer.set_draft("/permissions");
    root.dispatch("composer.sendAndNew").unwrap();
    assert_eq!(root.composer_menu, Some(ComposerMenu::Approval));
    assert!(root.composer.draft.is_empty());

    root.composer.set_draft("/status");
    assert_eq!(root.dispatch("composer.send"), Err("スレッドを選んでください".into()));
    assert_eq!(root.composer.draft, "/status");
    root.composer.set_draft("/help");
    root.dispatch("composer.send").unwrap();
    assert_eq!(root.composer.draft, "/");
    assert!(root.slash_commands().iter().any(|command| command.name == "mcp"));
}

#[test]
fn swarm_board_slash_opens_tab_only_for_agy_and_leaves_swarm_to_provider() {
    let mut agy = session("slash-swarm-agy", "Agy", TurnStatus::Running);
    agy.agent = AgentKind::Other("agy".into());
    let agy_key = ThreadKey::of(&agy);
    let mut codex = session("slash-swarm-codex", "Codex", TurnStatus::Running);
    codex.agent = AgentKind::Codex;
    let codex_key = ThreadKey::of(&codex);
    let mut root = RootView::with_sessions(vec![agy, codex]);
    root.focus = Focus::Composer;

    root.select_key(&agy_key);
    root.composer.set_draft("/swarm");
    assert!(root.app_slash_route().is_none());

    root.composer.set_draft("/swarm board");
    root.handle_key("enter").unwrap();
    assert_eq!(root.panel_tab(), Some(PanelTab::Swarm));
    assert!(root.composer.draft.is_empty());

    root.select_key(&codex_key);
    root.composer.set_draft("/swarm board");
    assert_eq!(
        root.handle_key("enter"),
        Err("Antigravity の会話で開けます".into())
    );
}

#[gpui::test]
fn claude_slash_popup_uses_the_selected_threads_report(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut claude = session("claude-1", "Claude", TurnStatus::Completed);
        claude.agent = AgentKind::Claude;
        let mut other = session("claude-2", "Other Claude", TurnStatus::Completed);
        other.agent = AgentKind::Claude;
        let mut acp = session("acp-1", "Cursor", TurnStatus::Completed);
        acp.agent = AgentKind::Cursor;
        let mut root = RootView::with_sessions(vec![claude, other, acp]);
        root.live.threads = vec![
            completion_thread("claude-1", "claude", vec![
                slash_command("compact", "Compact context"),
                slash_command("tools:review", "Review changes"),
            ]),
            completion_thread("claude-2", "claude", vec![slash_command("other-project", "")]),
            completion_thread("acp-1", "cursor", vec![slash_command("acp-command", "ACP description")]),
        ];
        root.select_key(&ThreadKey("claude/claude-1".into()));
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_input("/");
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("slash-completions-popup").is_some());
    assert!(cx.debug_bounds("slash-command-/compact").is_some());
    assert!(cx.debug_bounds("slash-command-/tools:review").is_some());
    assert!(cx.debug_bounds("slash-command-/mcp").is_some());
    assert!(cx.debug_bounds("slash-command-/hisyocode-guide").is_none());

    for (id, selector) in [
        ("claude/claude-2", "slash-command-/other-project"),
        ("cursor/acp-1", "slash-command-/acp-command"),
    ] {
        view.update(cx, |root, cx| {
            root.select_key(&ThreadKey(id.into()));
            root.composer.set_draft("/");
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds(selector).is_some());
        view.read_with(cx, |root, _| assert_eq!(root.slash_commands().iter().filter(|command| command.name == "mcp").count(), 1));
    }

    view.update(cx, |root, cx| {
        root.select_key(&ThreadKey("claude/claude-1".into()));
        root.live.threads[0].available_commands = Some(vec![slash_command("new-skill", "New skill")]);
        root.composer.set_draft("/");
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let row = cx.debug_bounds("slash-command-/new-skill").unwrap().center();
    cx.simulate_click(row, gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "/new-skill "));
}

#[gpui::test]
fn fresh_claude_slash_popup_loads_the_project_before_launch(cx: &mut gpui::TestAppContext) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().join(".claude/commands");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("fixture-project.md"), "---\ndescription: Project command\n---\n").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.live.providers.push(hisyocode_core::agent::ProviderInfo {
            id: ProviderId("claude".into()),
            capabilities: Capabilities::none(),
            availability: hisyocode_core::agent::Availability::Ready { version: "fixture".into() },
        });
        root.open_folder_path(project.path()).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_input("/context");
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("slash-command-/context").is_some());
    view.update(cx, |root, cx| {
        root.composer.set_draft("");
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_input("/fixture-project");
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("slash-command-/fixture-project").is_some());
    cx.simulate_keystrokes("tab");
    view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "/fixture-project ");
        assert!(root.live.threads.is_empty());
    });
}

#[gpui::test]
fn at_sign_lists_project_files_and_tab_inserts_the_path(cx: &mut gpui::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("hisyocode-mention-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
    std::fs::write(dir.join("README.md"), "x").unwrap();
    let cwd = dir.display().to_string();
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.new_thread.open = true;
        root.new_thread.cwd = cwd;
        root.focus = Focus::Composer;
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.simulate_input("見て @main");
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("slash-completions-popup").is_some());
    assert!(cx.debug_bounds("slash-command-@src/main.rs").is_some());
    assert!(cx.debug_bounds("slash-command-@README.md").is_none());
    cx.simulate_keystrokes("tab");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "見て @src/main.rs "));
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
fn goal_banner_shows_progress_and_controls_only_for_supported_running_threads(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, FakeScript};
    use hisyocode_core::session::{GoalStatus, ThreadGoal};
    let goal = ThreadGoal {
        objective: "配信準備を進める".into(), status: GoalStatus::Active,
        tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20,
    };
    let mut script = FakeScript::new("goal-native");
    script.capabilities.goal_pause = true;
    script.after_start.push(AgentEvent::GoalUpdated { goal });
    let mut live = LivePanel::fake(script);
    live.cwd = "/tmp/example".into();
    let thread = live.start().unwrap();
    let refresh_goal = |root: &mut RootView, thread: &ThreadId, status: Option<GoalStatus>| {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            root.live.refresh();
            let window = root.live.events_since(thread, 0).unwrap();
            let goal = window.events.iter().rev().find_map(|event| match &event.event {
                AgentEvent::GoalUpdated { goal } => Some(Some(goal.clone())),
                AgentEvent::GoalCleared => Some(None),
                _ => None,
            });
            if let Some(goal) = goal.filter(|goal| goal.as_ref().map(|goal| goal.status) == status) {
                root.list.selected_session_mut().unwrap().goal = goal;
                break;
            }
            assert!(Instant::now() < deadline, "goal event missing for {status:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    live.providers[0].capabilities.goal_pause = false;
    let session_id = thread.0.clone();
    let (view, cx) = cx.add_window_view(move |_, _| {
        let row = session(&session_id, "目標", TurnStatus::Running);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.live = live;
        root
    });
    cx.simulate_resize(size(px(960.), px(640.)));
    view.update(cx, |root, cx| { refresh_goal(root, &thread, Some(GoalStatus::Active)); cx.notify(); });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    for selector in ["thread-goal-banner", "thread-goal-objective", "thread-goal-status-目標を追跡中",
        "thread-goal-tokens-250 / 1k (25%)", "thread-goal-progress", "thread-goal-time-1 分未満"] {
        assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
    }

    assert!(cx.debug_bounds("thread.goalPause").is_none());
    assert!(cx.debug_bounds("thread.goalResume").is_none());
    assert!(cx.debug_bounds("thread.goalClear").is_none());

    view.update(cx, |root, cx| { root.live.providers[0].capabilities.goal_pause = true; cx.notify(); });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    for (command, status) in [
        ("thread.goalPause", Some(GoalStatus::Paused)),
        ("thread.goalResume", Some(GoalStatus::Active)),
        ("thread.goalClear", None),
    ] {
        let button = cx.debug_bounds(command).unwrap_or_else(|| panic!("missing {command}"));
        cx.simulate_click(button.center(), gpui::Modifiers::default());
        view.update(cx, |root, cx| { refresh_goal(root, &thread, status); cx.notify(); });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        if status == Some(GoalStatus::Paused) {
            assert!(cx.debug_bounds("thread-goal-status-一時停止中").is_some());
        }
    }
    view.update(cx, |root, cx| assert!(root.render_thread_goal(cx).is_none()));
}

#[gpui::test]
fn goal_banner_follows_replayed_updates_and_clear(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, ThreadEvent};
    use hisyocode_core::event_replay::{merge_sessions, session_from_events};
    use hisyocode_core::session::{GoalStatus, ThreadGoal};

    let id = "goal-replay";
    let event = |seq, event| ThreadEvent { thread_id: ThreadId(id.into()), seq, at_ms: seq, event };
    let goal = ThreadGoal {
        objective: "配信準備を進める".into(), status: GoalStatus::Active,
        tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20,
    };
    let updated = event(1, AgentEvent::GoalUpdated { goal });
    let cleared = event(2, AgentEvent::GoalCleared);
    let scanned = session(id, "目標", TurnStatus::Completed);
    let owned = session_from_events(id, None, std::slice::from_ref(&updated));
    let rows = merge_sessions(vec![scanned], vec![owned]);
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut root = RootView::with_sessions(rows);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(640.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("thread-goal-banner").is_some());

    view.update(cx, |root, cx| {
        let previously_listed = root.list.selected_session().unwrap().clone();
        let owned = session_from_events(id, None, &[updated, cleared]);
        let row = merge_sessions(vec![previously_listed], vec![owned]).pop().unwrap();
        root.list.set_detail(row);
        assert!(root.render_thread_goal(cx).is_none());
    });
}

#[gpui::test]
fn slash_completion_click_applies_command_and_focuses_composer(
    cx: &mut gpui::TestAppContext,
) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = root_with_slash_commands(
            session("slash-click", "Slash", TurnStatus::Completed),
            vec![slash_command("zyx-skill", "独自手順")],
        );
        root.composer.set_draft("/zyx");
        root.focus = Focus::List;
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let item = cx.debug_bounds("slash-item-0").unwrap().center();
    cx.simulate_click(item, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    view.read_with(cx, |root, _| {
        assert_eq!(root.focus, Focus::Composer);
        assert!(
            root.composer.draft.starts_with("/zyx-skill"),
            "{}",
            root.composer.draft
        );
    });
}

#[gpui::test]
fn slash_completion_wheel_scrolls_past_ten_rows(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = root_with_slash_commands(
            session("slash-list", "Slash", TurnStatus::Completed), scrollable_slash_commands(),
        );
        root.composer.set_draft("/");
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let list = cx.debug_bounds("slash-completion-list").unwrap();
    let row_height = cx.debug_bounds("slash-item-0").unwrap().size.height;
    assert_eq!(list.size.height, row_height * 10.);
    let position = list.center();
    cx.simulate_event(gpui::ScrollWheelEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), -(row_height * 8.))),
        ..Default::default()
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let row = cx.debug_bounds("slash-item-15").expect("row 15 should be visible after scrolling");
    let list = cx.debug_bounds("slash-completion-list").unwrap();
    assert!(row.top() >= list.top() && row.bottom() <= list.bottom());
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "/"));
}

#[gpui::test]
fn slash_completion_down_keeps_highlighted_row_visible(cx: &mut gpui::TestAppContext) {
    let (_view, cx) = cx.add_window_view(|_, _| {
        let mut root = root_with_slash_commands(
            session("slash-list", "Slash", TurnStatus::Completed), scrollable_slash_commands(),
        );
        root.composer.set_draft("/");
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    for _ in 0..15 {
        cx.simulate_keystrokes("down");
        cx.update(|window, cx| window.draw(cx).clear());
    }
    let row = cx.debug_bounds("slash-item-15").expect("highlighted row should be rendered");
    let list = cx.debug_bounds("slash-completion-list").unwrap();
    assert!(row.top() >= list.top() && row.bottom() <= list.bottom());
}

#[gpui::test]
fn slash_completion_wheel_does_not_scroll_transcript(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = root_with_slash_commands(
            session_with_user("slash-scroll", "本文\n".repeat(80).as_str()), scrollable_slash_commands(),
        );
        root.composer.set_draft("/");
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let before = view.read_with(cx, |root, _| root.detail_scroll.offset());
    let list = cx.debug_bounds("slash-completion-list").unwrap();
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: list.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-300.))),
        ..Default::default()
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let after = view.read_with(cx, |root, _| root.detail_scroll.offset());
    assert_eq!(after, before);
}
