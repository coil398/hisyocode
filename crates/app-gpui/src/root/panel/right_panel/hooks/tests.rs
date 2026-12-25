use super::*;
use crate::root::{right_panel::PanelTab, tests::session};
use std::cell::Cell;
use hisyocode_core::{
    session::{AgentKind, TurnStatus},
    session::session_hooks::Filesystems,
};

fn hook(provider: Provider, event: &str, action: &str) -> Hook {
    Hook {
        provider,
        scope: Scope::User,
        event: event.into(),
        matcher: None,
        action: action.into(),
        source: "/home/me/.claude/settings.json".into(),
        kind: "command".into(),
        timeout: None,
    }
}

#[test]
fn groups_providers_and_maps_events_in_lifecycle_order() {
    use Provider::{Antigravity, Claude, Codex, Cursor};
    let filesystem = Filesystems::default()
        .resolve("/home/me".into(), &Location::Native)
        .unwrap();
    let rows = prepare_rows(
        [
            (Cursor, "sessionEnd"),
            (Claude, "Stop"),
            (Codex, "SessionStart"),
            (Cursor, "beforeShellExecution"),
            (Claude, "PermissionRequest"),
            (Claude, "UserPromptSubmit"),
            (Claude, "PreCompact"),
            (Claude, "PreToolUse"),
            (Claude, "PostToolUse"),
            (Cursor, "preToolUse"),
            (Cursor, "beforesubmitprompt"),
            (Antigravity, "PostInvocation"),
            (Antigravity, "PreInvocation"),
            (Claude, "SubagentStop"),
            (Claude, "SessionStart"),
        ]
        .into_iter()
        .map(|(provider, event)| hook(provider, event, "run"))
        .collect(),
        &filesystem,
        &Location::Native,
        None,
    );
    let grouped = groups(&rows);
    assert_eq!(
        grouped.keys().copied().collect::<Vec<_>>(),
        [Claude, Codex, Cursor, Antigravity]
    );
    let names = |provider| {
        grouped[&provider]
            .keys()
            .map(|(_, name)| *name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(Claude),
        [
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PermissionRequest",
            "PostToolUse",
            "Stop",
            "SubagentStop",
            "PreCompact"
        ]
    );
    assert_eq!(
        names(Cursor),
        ["UserPromptSubmit", "PreToolUse", "SessionEnd"]
    );
    assert_eq!(grouped[&Cursor][&event_key("PreToolUse")].len(), 2);
    assert_eq!(names(Antigravity), ["PreInvocation", "PostInvocation"]);
}

#[test]
fn merges_identical_entries_and_preserves_distinct_settings() {
    let mut original = hook(Provider::Claude, "PreToolUse", "bash ./guard.sh");
    original.matcher = Some("Edit|Write|MultiEdit".into());
    let mut other_command = original.clone();
    other_command.action.push_str(" --strict");
    let mut other_source = original.clone();
    other_source.source = "/repo/.claude/settings.json".into();
    let mut other_timeout = original.clone();
    other_timeout.timeout = Some(3.into());
    let mut other_matcher = original.clone();
    other_matcher.matcher = Some("Write".into());
    assert_eq!(
        merge_entries([
            original.clone(),
            other_command.clone(),
            original.clone(),
            other_source.clone(),
            original.clone(),
            other_timeout.clone(),
            other_matcher.clone()
        ].into_iter().map(|hook| ConfiguredHook { hook, description: None }).collect())
            .into_iter().map(|(entry, count)| (entry.hook, count)).collect::<Vec<_>>(),
        [
            (original, 3),
            (other_command, 1),
            (other_source, 1),
            (other_timeout, 1),
            (other_matcher, 1)
        ],
    );
    assert_eq!(
        matcher_chips("Edit | Write | MultiEdit"),
        ["Edit", "Write", "MultiEdit"]
    );
    assert_eq!(matcher_chips("Bash(git|npm)"), ["Bash(git|npm)"]);
}

#[test]
fn decodes_inline_echo_json_without_running_it() {
    let mut entry = hook(
        Provider::Claude,
        "PermissionRequest",
        r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"deny","message":"差し戻し\n確認してください"}}}'"#,
    );
    let json = entry.inline_json().unwrap();
    assert_eq!(
        json["hookSpecificOutput"]["decision"]["message"],
        "差し戻し\n確認してください"
    );
    assert_eq!(echo_preview(&entry.action, &json), "echo · deny · 差し戻し");
    entry.action =
        r#"echo -n "{\"hookSpecificOutput\":{\"additionalContext\":\"日本語で答える\"}}""#
            .into();
    let json = entry.inline_json().unwrap();
    assert_eq!(echo_preview(&entry.action, &json), "echo · 日本語で答える");
    entry.action.push_str(" && ./script.sh");
    assert!(entry.inline_json().is_none());
}

#[test]
fn source_paths_use_linux_separators_and_the_selected_home() {
    let home = Path::new(r"\\wsl.localhost\Ubuntu\home\me");
    assert_eq!(
        path_label(
            Path::new(r"\\wsl$\Ubuntu\home\me\.claude\settings.json"),
            home
        ),
        "~/.claude/settings.json"
    );
    assert_eq!(
        path_label(
            Path::new(r"\\wsl.localhost\Ubuntu\home\me-other\project\.claude\settings.json"),
            home
        ),
        "/home/me-other/project/.claude/settings.json"
    );
    assert_eq!(
        path_label(
            Path::new(r"\\wsl.localhost\Ubuntu\etc\claude-code\managed-settings.json"),
            home
        ),
        "/etc/claude-code/managed-settings.json"
    );
    assert_eq!(
        path_label(Path::new("/home/me/guard.sh"), home),
        "~/guard.sh"
    );
}

#[test]
fn reads_only_a_bounded_leading_description_from_a_wsl_script() {
    let root = tempfile::tempdir().unwrap();
    let filesystem =
        Filesystems::default().remember_wsl("Ubuntu", root.path().into(), "/home/me");
    let location = Location::Wsl {
        distro: "Ubuntu".into(),
    };
    let script = filesystem.home().join("folder/guard script.sh");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(
        &script,
        format!(
            "#!/bin/bash\n# ガードを実行\n# 保存先を確認\n# {}\n# large payload\nexit 0\n",
            "x".repeat(5000)
        ),
    )
    .unwrap();
    let entry = hook(
        Provider::Claude,
        "PreToolUse",
        r#"bash "${HOME}/folder/guard script.sh" --check"#,
    );
    let rows = prepare_rows(vec![entry], &filesystem, &location, None);
    assert_eq!(
        rows[0].command.path.as_deref(),
        Some("~/folder/guard script.sh")
    );
    assert_eq!(rows[0].command.after, " --check");
    assert_eq!(
        rows[0].description.as_deref(),
        Some("ガードを実行\n保存先を確認")
    );
}

fn recorded_hook(
    label: &str,
    status: HookStatus,
    exit_code: Option<i32>,
    at: Option<u64>,
    duration_ms: Option<u64>,
) -> HookRun {
    HookRun {
        event: "PreToolUse".into(),
        label: label.into(),
        status,
        exit_code,
        at,
        duration_ms,
        source: None,
        output: "fixture output".into(),
    }
}

#[test]
fn attributes_only_unique_firings_and_uses_last_recorded_result() {
    let mut bash = hook(Provider::Claude, "PreToolUse", "bash ./guard.sh");
    bash.matcher = Some("Bash".into());
    let mut edits = hook(Provider::Claude, "PreToolUse", "python3 ./check.py");
    edits.matcher = Some("Edit|Write".into());
    let codex = hook(Provider::Codex, "PreToolUse", "bash ./guard.sh");
    let filesystem = Filesystems::default()
        .resolve("/home/me".into(), &Location::Native)
        .unwrap();
    let rows = prepare_rows(
        vec![bash.clone(), edits, bash, codex],
        &filesystem,
        &Location::Native,
        None,
    );
    let runs = [
        recorded_hook(
            "PreToolUse:Bash",
            HookStatus::Succeeded,
            Some(0),
            Some(1000),
            Some(75),
        ),
        recorded_hook(
            "PreToolUse:Bash",
            HookStatus::Failed,
            Some(1),
            Some(3000),
            Some(250),
        ),
        recorded_hook("PreToolUse", HookStatus::Unknown, None, None, None),
    ];
    let (stats, unmatched) = attribute_firings(
        &rows,
        Some(Provider::Claude),
        runs.iter().enumerate().map(|(index, run)| Firing {
            turn: 1,
            index,
            run,
        }),
    );
    assert_eq!(stats[0].count(), Some(2));
    let last = stats[0].last().unwrap();
    assert_eq!(
        (last.status, last.exit_code, last.at, last.duration_ms),
        (HookStatus::Failed, Some(1), Some(3000), Some(250))
    );
    assert_eq!(stats[1].count(), None);
    assert_eq!(stats[2].count(), Some(0));
    assert_eq!(unmatched[0].run, &runs[2]);
}

#[gpui::test]
fn hook_details_and_firings_expand_independently(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".claude/settings.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let command = r#"echo '{"hookSpecificOutput":{"additionalContext":"日本語で答える"}}'"#;
    std::fs::write(
        &config,
        serde_json::json!({"hooks":{"PreToolUse":[{
            "matcher":"Bash", "hooks":[{"type":"command", "command":command, "timeout":15}]
        }]}})
        .to_string(),
    )
    .unwrap();

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut thread = session("hook-stats", "フック", TurnStatus::Completed);
        thread.agent = AgentKind::Claude;
        thread.turns[0].items.push(TurnItem::Hook(recorded_hook(
            "PreToolUse:Bash",
            HookStatus::Succeeded,
            Some(0),
            Some(1000),
            Some(30),
        )));
        let mut root = RootView::with_sessions(vec![thread]);
        root.term_base = Some(home.path().into());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Hooks);
        root
    });
    let draw =
        |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    view.read_with(cx, |root, _| {
        let rows = &root.right_panel.hooks.rows;
        assert_eq!(rows.len(), 1);
        let (turn, items) = root.panel_turns().next().unwrap();
        let run = items
            .iter()
            .find_map(|item| match item {
                TurnItem::Hook(run) => Some(run),
                _ => None,
            })
            .unwrap();
        assert_eq!(turn.index, 0);
        assert_eq!(matching_rows(rows, Some(Provider::Claude), run), [0]);
        let row = &rows[0];
        assert_eq!(row.hook.timeout, Some(15.into()));
        assert_eq!(row.command.before, "echo · 日本語で答える");
    });
    assert!(cx.debug_bounds("hook-json").is_none());
    assert!(cx.debug_bounds("hook-attributed-run").is_none());
    let details = cx.debug_bounds("hook-detail-toggle").unwrap().center();
    cx.simulate_click(details, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("hook-json").is_some());
    assert!(cx.debug_bounds("hook-attributed-run").is_none());
    let block = cx.debug_bounds("hook-full-command").unwrap();
    let start = block.origin + gpui::point(px(9.), px(9.));
    let end = block.bottom_right() - gpui::point(px(2.), px(2.));
    cx.simulate_mouse_move(start, None, gpui::Modifiers::default());
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(end, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        assert_eq!(root.selected_readonly_text().as_deref(), Some(command));
    });
    draw(cx);
    let stats = cx.debug_bounds("hook-firings-toggle").unwrap().center();
    cx.simulate_click(stats, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("hook-json").is_some());
    assert!(cx.debug_bounds("hook-run-toggle").is_some());
    let run = cx.debug_bounds("hook-run-toggle").unwrap().center();
    cx.simulate_click(run, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("hook-run-output").is_some());
    let event = cx.debug_bounds("hook-event-toggle").unwrap().center();
    cx.simulate_click(event, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("hook-provider-toggle").is_none());
}

#[gpui::test]
fn long_hook_command_scrolls_sideways(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".claude/settings.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, serde_json::json!({"hooks":{"PreToolUse":[{
        "matcher":"Bash", "hooks":[{"type":"command", "command":format!("echo {}", "long-argument ".repeat(40))}]
    }]}}).to_string()).unwrap();
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut thread = session("wide-hook", "フック", TurnStatus::Completed);
        thread.agent = AgentKind::Claude;
        let mut root = RootView::with_sessions(vec![thread]);
        root.term_base = Some(home.path().into());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Hooks);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    crate::ui::scroll_tests::draw(cx);
    cx.run_until_parked();
    crate::ui::scroll_tests::draw(cx);
    let details = cx.debug_bounds("hook-detail-toggle").unwrap().center();
    cx.simulate_click(details, gpui::Modifiers::default());
    crate::ui::scroll_tests::assert_scrolls_sideways(cx, "hook-full-command", 0);
}

#[gpui::test]
fn hook_history_2000_runs_is_virtualized(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".claude/settings.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        serde_json::json!({"hooks":{"PreToolUse":[
            {"matcher":"Bash", "hooks":[{"type":"command", "command":"echo bash"}]},
            {"hooks":[{"type":"command", "command":"echo all"}]}
        ]}})
        .to_string(),
    )
    .unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut thread = session("hook-history-2000", "履歴", TurnStatus::Completed);
        thread.agent = AgentKind::Claude;
        for index in 0..2000 {
            let mut run = recorded_hook(
                "PreToolUse:Bash",
                HookStatus::Succeeded,
                Some(0),
                Some(index as u64),
                Some(1),
            );
            run.output = if index == 1999 { "newest output".into() } else { String::new() };
            thread.turns[0].items.push(TurnItem::Hook(run));
        }
        let mut root = RootView::with_sessions(vec![thread]);
        root.term_base = Some(home.path().into());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Hooks);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    draw(cx);
    cx.run_until_parked();
    draw(cx);

    RUN_ROW_COUNT.with(|count| count.set(0));
    draw(cx);
    let rows = RUN_ROW_COUNT.with(Cell::get);
    assert!(cx.debug_bounds("hook-run-toggle").is_some(), "最新の実行行が描画されていません");
    assert!(rows <= 30, "1フレームの run_row 描画数が多すぎます: {rows}");
    view.read_with(cx, |root, _| assert_eq!(root.right_panel.hooks.rows.len(), 2));
}
