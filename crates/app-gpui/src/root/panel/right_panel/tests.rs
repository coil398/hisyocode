use std::path::Path;
use super::*;
use crate::root::tests::{session, temp_home};
use hisyocode_core::{event_replay, session::{AgentKind, TurnStatus}};
use std::fs;

const WSL_HOME: &str = "/home/fixture";
const WSL_PROJECT: &str = "/home/fixture/project";

fn wsl_session(id: &str) -> Session {
    hisyocode_core::session::from_agent(&hisyocode_core::scan::Agent {
        runtime: "claude".into(),
        session_id: id.into(),
        name: "WSL fixture".into(),
        cwd: WSL_PROJECT.into(),
        path: format!(r"\\wsl.localhost\Ubuntu\home\fixture\.claude\projects\fixture\{id}.jsonl"),
        ..Default::default()
    })
}

#[gpui::test]
fn mcp_tab_lists_servers_the_selected_session_loads(cx: &mut gpui::TestAppContext) {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join(".mcp.json"),
        r#"{"mcpServers":{"fixture-server":{"command":"fixture-mcp","args":["--stdio"],"env":{"SECRET":"hidden"}}}}"#,
    ).unwrap();
    let cwd = project.path().to_owned();
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut claude = session("claude", "Claude", TurnStatus::Completed);
        claude.agent = AgentKind::Claude;
        claude.cwd = Some(cwd);
        let mut root = RootView::with_sessions(vec![claude]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Mcp);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| {
        let rows = root.right_panel.mcp.rows();
        let row = rows.iter().find(|row| row.server.name == "fixture-server").unwrap();
        assert_eq!(row.target.as_deref(), Some("fixture-mcp --stdio"));
    });
    assert!(cx.debug_bounds("mcp-server").is_some());
    assert!(cx.debug_bounds("mcp-source").is_some_and(|bounds| bounds.size.width > px(0.)));
}

#[gpui::test]
fn mcp_tab_renders_cli_servers_with_the_shared_server_row(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut session = session("opencode", "OpenCode", TurnStatus::Completed);
        session.agent = AgentKind::OpenCode;
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Mcp);
        root.set_cli_mcp_for_test(vec![hisyocode_core::providers::provider_status::CliMcpServer {
            name: "fixture-cli-server".into(),
            transport: Some("stdio".into()),
            target: Some("fixture-mcp --stdio".into()),
            source: Some("project".into()),
            connection: Some(hisyocode_core::agent::McpConnection::Connected),
            status: None,
            error: None,
        }]);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("mcp-server").is_some());
    assert!(cx.debug_bounds("mcp-source").is_some_and(|bounds| bounds.size.width > px(0.)));
    assert!(cx.debug_bounds("mcp-status").is_some());
}

#[gpui::test]
fn mcp_tab_switches_persist_in_agent_mcp_settings(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::mcp_selection::{Provider, Server, Source};

    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join(".mcp.json"),
        r#"{"mcpServers":{"fixture-panel":{"command":"fixture-mcp"}}}"#).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut claude = session("claude", "Claude", TurnStatus::Completed);
        claude.agent = AgentKind::Claude;
        claude.cwd = Some(project.path().to_owned());
        let mut root = RootView::with_sessions(vec![claude]);
        root.list.select(0);
        root.start_state_writer(home.path().to_owned());
        root.show_panel_tab(PanelTab::Mcp);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let server = Server { source: Source::Project, name: "fixture-panel".into() };
    for id in ["panel-mcp-Project-fixture-panel", "panel-mcp-connectors"] {
        let click = cx.debug_bounds(id).unwrap().center();
        cx.simulate_click(click, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }
    view.read_with(cx, |root, _| {
        assert!(!root.fill.prefs.mcp.enabled(Provider::Claude, &server));
        assert!(root.fill.prefs.mcp.claude_ai);
    });
    let prefs = hisyocode_core::ui_prefs::load(home.path()).mcp;
    assert!(!prefs.enabled(Provider::Claude, &server));
    assert!(prefs.claude_ai);
}

#[gpui::test]
fn hooks_tab_paints_wsl_user_and_project_hooks_when_the_background_read_finishes(
    cx: &mut gpui::TestAppContext,
) {
    let host = tempfile::tempdir().unwrap();
    let wsl_root = host.path().join("Ubuntu");
    let user = wsl_root.join("home/fixture");
    let project = user.join("project");
    let user_settings = user.join(".claude/settings.json");
    let project_settings = project.join(".claude/settings.json");
    fs::create_dir_all(user_settings.parent().unwrap()).unwrap();
    fs::create_dir_all(project_settings.parent().unwrap()).unwrap();
    let write_claude_hook = |path: &Path, event: &str, matcher: &str, command: &str| {
        let settings = serde_json::json!({
            "hooks": {(event): [{
                "matcher": matcher,
                "hooks": [{"type": "command", "command": command}]
            }]}
        });
        fs::write(path, settings.to_string()).unwrap();
    };
    write_claude_hook(&user_settings, "PreToolUse", "Bash", "fixture-user");
    write_claude_hook(&project_settings, "PostToolUse", "", "fixture-project");
    let codex_home = host.path().join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(codex_home.join("config.toml"), "notify = [\"fixture-codex\"]").unwrap();
    for (base, command) in [(&user, "fixture-cursor-user"), (&project, "fixture-cursor-project")] {
        fs::create_dir_all(base.join(".cursor")).unwrap();
        let hooks = serde_json::json!({"hooks":{"beforeShellExecution":[{"command":command}]}});
        fs::write(base.join(".cursor/hooks.json"), hooks.to_string()).unwrap();
    }

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut codex = session("codex-hooks", "Codex fixture", TurnStatus::Completed);
        codex.agent = AgentKind::Codex;
        codex.cwd = Some(host.path().to_owned());
        let mut root = RootView::with_sessions(vec![wsl_session("wsl-hooks"), codex]);
        root.models.entries.push(hisyocode_core::providers::model_catalog::ModelList {
            provider: "codex".into(),
            location: Location::Native,
            models: vec![hisyocode_core::providers::model_catalog::Model {
                id: "test".into(),
                name: "Test".into(),
                ..Default::default()
            }],
            state: hisyocode_core::providers::model_catalog::ModelState::Ready,
            failure: None,
            fetched_at_ms: None,
        });
        root.term_base = Some(host.path().to_owned());
        root.right_panel.filesystems.remember_wsl("Ubuntu", wsl_root, WSL_HOME);
        root.show_panel_tab(PanelTab::Prompts);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    view.update(cx, |root, cx| {
        root.select_key(&ThreadKey("claude/wsl-hooks".into()));
        root.show_panel_tab(PanelTab::Hooks);
        cx.notify();
    });
    assert!(cx.debug_bounds("session-hook-0").is_none());
    view.read_with(cx, |root, _| assert!(root.right_panel.hooks.reading));
    cx.run_until_parked();
    assert!(cx.debug_bounds("session-hook-0").is_some());
    assert!(cx.debug_bounds("session-hook-1").is_some());
    assert!(cx.debug_bounds("hook-provider-toggle").is_none());
    view.read_with(cx, |root, _| {
        let rows = &root.right_panel.hooks.rows;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].hook.source, user_settings);
        assert_eq!(rows[0].hook.event, "PreToolUse");
        assert_eq!(rows[0].hook.matcher.as_deref(), Some("Bash"));
        assert_eq!(rows[0].hook.action, "fixture-user");
        assert_eq!(rows[1].hook.source, project_settings);
        assert_eq!(rows[1].hook.event, "PostToolUse");
        assert_eq!(rows[1].hook.action, "fixture-project");
    });

    view.update(cx, |root, cx| {
        root.new_thread.open = true;
        root.new_thread.location = Location::Native;
        root.new_thread.cwd = host.path().to_string_lossy().into_owned();
        root.new_thread.provider = Some(hisyocode_core::agent::ProviderId("codex".into()));
        cx.notify();
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let rows = &root.right_panel.hooks.rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hook.provider, session_hooks::Provider::Codex);
        assert_eq!(rows[0].hook.action, "fixture-codex");
    });

    view.update(cx, |root, cx| {
        root.new_thread.open = false;
        root.new_thread.provider = None;
        root.select_key(&ThreadKey("codex/codex-hooks".into()));
        cx.notify();
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let rows = &root.right_panel.hooks.rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hook.provider, session_hooks::Provider::Codex);
        assert_eq!(rows[0].hook.action, "fixture-codex");
    });
}

#[gpui::test]
fn artifacts_only_apply_for_the_current_thread(cx: &mut gpui::TestAppContext) {
    use super::super::tests::session;
    use hisyocode_core::session::TurnStatus;

    let home = tempfile::tempdir().unwrap();
    let mut first = session("artifact-from", "前のスレッド", TurnStatus::Completed);
    let mut second = session("artifact-to", "次のスレッド", TurnStatus::Completed);
    for (session, name) in [(&mut first, "first.png"), (&mut second, "second.png")] {
        let path = home.path().join(name);
        std::fs::write(&path, "").unwrap();
        session.cwd = Some(home.path().to_path_buf());
        session.turns[0].items.push(TurnItem::Attachment { path });
    }
    let next = ThreadKey::of(&second);
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(vec![first, second]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Artifacts);
        root
    });
    let obsolete = view.update(cx, |root, cx| {
        root.sync_artifacts(cx);
        let generation = root.right_panel.artifacts.generation;
        root.select_key(&next);
        root.show_panel_tab(PanelTab::Artifacts);
        root.sync_artifacts(cx);
        generation
    });
    cx.run_until_parked();
    view.update(cx, |root, _| {
        assert!(!root.current_artifact_rows(obsolete));
        let rows = &root.right_panel.artifacts.rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "second.png");
        assert_eq!(rows[0].thumb.as_deref(), Some(home.path().join("second.png").as_path()));
    });
}

#[gpui::test]
fn browser_tab_keeps_servers_after_a_failed_read_and_redraws_only_on_changes(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let cwd = folder.path().to_owned();
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut thread = session("ports", "Ports", TurnStatus::Completed);
        thread.cwd = Some(cwd);
        let mut root = RootView::with_sessions(vec![thread]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Browser);
        root.right_panel.port_project = root.terminal_project().ok().map(PanelSource::Local);
        root.right_panel.port_read_at = Some(Instant::now());
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let count = crate::root::root_regions::NotifyCount::watch(&view, cx);
    let accept = |cx: &mut gpui::VisualTestContext, ports: Result<BTreeMap<u16, String>, String>| {
        view.update(cx, |root, cx| {
            let project = root.right_panel.port_project.clone().unwrap();
            root.right_panel.port_read_at = Some(Instant::now());
            root.accept_browser_ports(&project, ports, Ok(Vec::new()), cx);
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        count.take()
    };
    let ports = BTreeMap::from([(5173, "http://localhost:5173".to_owned())]);
    assert_eq!(accept(cx, Ok(ports.clone())), (0, 1));
    assert!(cx.debug_bounds("browser-local-port-5173").is_some());
    assert_eq!(accept(cx, Ok(ports.clone())), (0, 0));
    assert_eq!(accept(cx, Err("失敗".into())), (0, 1));
    assert!(cx.debug_bounds("browser-local-port-5173").is_some());
    assert!(cx.debug_bounds("ports-error").is_some());
    assert_eq!(accept(cx, Err("失敗".into())), (0, 0));
    assert_eq!(accept(cx, Ok(ports)), (0, 1));
    view.read_with(cx, |root, _| assert!(root.right_panel.ports.error.is_none()));
}

#[gpui::test]
fn panel_contents_survive_hiding_and_reconnecting_but_not_a_thread_switch(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::session_prompts::{ContextBreakdown, ContextBreakdownSource, ContextCategory};
    let home = tempfile::tempdir().unwrap();
    let mut agy_thread = session("agy", "Antigravity", TurnStatus::Completed);
    agy_thread.agent = AgentKind::Other("agy".into());
    let view = cx.new(|_| {
        let claude = |id: &str| {
            let mut session = session(id, id, TurnStatus::Completed);
            session.agent = AgentKind::Claude;
            session
        };
        let mut root = RootView::with_sessions(vec![claude("one"), claude("two"), agy_thread]);
        root.term_base = Some(home.path().to_owned());
        root.fill.prefs.thread_info.visible = false;
        root.list.select(0);
        root
    });
    view.update(cx, |root, cx| {
        // ホバーを外して載せ直しても、最初の描画から内訳を出す。
        root.context_gauge_hovered = true;
        root.right_panel.prompts.source = root.prompt_source();
        root.right_panel.prompts.checked_at = Some(Instant::now());
        root.right_panel.prompts.data.context_breakdown = Some(ContextBreakdown {
            source: ContextBreakdownSource::Reported,
            categories: vec![ContextCategory { id: "messages".into(), label: "Messages".into(), tokens: 10 }],
            total_tokens: None, window_tokens: None,
        });
        root.sync_session_prompts(cx);
        assert!(root.thread_context_breakdown().is_some());
        root.context_gauge_hovered = false;
        root.sync_session_prompts(cx);
        root.context_gauge_hovered = true;
        assert!(root.thread_context_breakdown().is_some());
        // 接続して native_id が分かっても同じ会話なら残す。
        if let Some(PanelSource::Local(query)) = &mut root.right_panel.prompts.source {
            query.native_id = Some("native".into());
        }
        root.sync_session_prompts(cx);
        assert!(root.thread_context_breakdown().is_some());
        root.list.select(1);
        assert!(root.thread_context_breakdown().is_none());
        root.sync_session_prompts(cx);
        assert!(root.right_panel.prompts.data.context_breakdown.is_none());

        // 成果物の一覧はタブを離れて戻っても残す。
        root.show_panel_tab(PanelTab::Artifacts);
        root.sync_artifacts(cx);
        root.right_panel.artifacts.rows = vec![ArtifactRow {
            index: 0, label: "a.png".into(), detail: String::new(), glyph: Icon::File, path: None, thumb: None, git: false,
        }];
        root.show_panel_tab(PanelTab::Diff);
        root.sync_artifacts(cx);
        root.show_panel_tab(PanelTab::Artifacts);
        root.sync_artifacts(cx);
        assert_eq!(root.right_panel.artifacts.rows.len(), 1);
        root.list.select(0);
        root.sync_artifacts(cx);
        assert!(root.right_panel.artifacts.rows.is_empty());

        // Antigravity の子一覧は接続が始まっても残す。
        root.list.select(2);
        root.show_panel_tab(PanelTab::Subagents);
        root.sync_agy_subagents(cx);
        root.right_panel.agy.children = vec![agy::Child {
            id: "child".into(), role: String::new(), type_name: String::new(), state: String::new(),
            transcript: Default::default(),
        }];
        if let Some(PanelSource::Local(source)) = &mut root.right_panel.agy.source {
            source.native_id = Some("native".into());
        }
        root.sync_agy_subagents(cx);
        assert_eq!(root.right_panel.agy.children.len(), 1);
        root.show_panel_tab(PanelTab::Files);
        root.sync_agy_subagents(cx);
        root.show_panel_tab(PanelTab::Subagents);
        root.sync_agy_subagents(cx);
        assert_eq!(root.right_panel.agy.children.len(), 1);
        root.list.select(0);
        root.sync_agy_subagents(cx);
        assert!(root.right_panel.agy.children.is_empty());
    });
}

#[gpui::test]
fn hooks_stay_listed_after_leaving_and_returning_to_the_tab(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join(".claude")).unwrap();
    fs::write(home.path().join(".claude/settings.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo done"}]}]}}"#).unwrap();
    let view = cx.new(|_| {
        let claude = |id: &str| {
            let mut session = session(id, id, TurnStatus::Completed);
            session.agent = AgentKind::Claude;
            session.cwd = None;
            session
        };
        let mut root = RootView::with_sessions(vec![claude("one"), claude("two")]);
        root.term_base = Some(home.path().to_owned());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Hooks);
        root
    });
    view.update(cx, |root, cx| root.sync_session_hooks(cx));
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert_eq!(root.right_panel.hooks.rows.len(), 1);
        root.show_panel_tab(PanelTab::Diff);
        root.sync_session_hooks(cx);
        root.show_panel_tab(PanelTab::Hooks);
        root.sync_session_hooks(cx);
        assert_eq!(root.right_panel.hooks.rows.len(), 1);
        // 戻ったときは読み直す。
        assert!(root.right_panel.hooks.reading);
        root.list.select(1);
        root.sync_session_hooks(cx);
        assert!(root.right_panel.hooks.rows.is_empty());
    });
}

#[gpui::test]
fn prompts_tab_renders_and_expands_sections_for_the_selected_thread(cx: &mut gpui::TestAppContext) {
    const ID: &str = "aab13313-1331-4a31-8133-aabbccddeeff";
    let host = tempfile::tempdir().unwrap();
    let wsl_root = host.path().join("Ubuntu");
    let home = wsl_root.join("home/fixture");
    let project = home.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("CLAUDE.md"), "# Project instructions\nUse the fixture.").unwrap();
    let logs = home.join(".claude/projects/fixture");
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join(format!("{ID}.jsonl")), concat!(
        "{\"type\":\"user\",\"timestamp\":\"2026-11-28T12:01:00Z\",\"message\":{\"content\":\"typed question\"}}\n",
        "{\"type\":\"user\",\"isMeta\":true,\"message\":{\"content\":\"injected context\"}}\n",
        "{\"type\":\"attachment\",\"attachment\":{\"type\":\"hook_additional_context\",\"hookEvent\":\"UserPromptSubmit\",\"content\":[\"日本語で答えてください\"]}}\n",
    )).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let other = session("other", "Other", TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![wsl_session(ID), other]);
        root.term_base = Some(host.path().to_owned());
        root.right_panel.filesystems.remember_wsl("Ubuntu", wsl_root, WSL_HOME);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Hooks);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    view.update(cx, |root, cx| {
        root.show_panel_tab(PanelTab::Prompts);
        cx.notify();
    });
    assert!(cx.debug_bounds("prompt-instructions").is_none());
    view.read_with(cx, |root, _| assert!(root.right_panel.prompts.reading));
    cx.run_until_parked();
    assert!(cx.debug_bounds("prompt-instructions").is_some());
    assert!(cx.debug_bounds("prompt-turns").is_some());
    for (header, body) in [("prompt-file", "prompt-file-text"), ("prompt-turn", "prompt-turn-text")] {
        assert!(cx.debug_bounds(body).is_none());
        let row = cx.debug_bounds(header).unwrap().center();
        cx.simulate_click(row, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds(body).is_some());
    }
    assert!(cx.debug_bounds("prompt-hook-event").is_some());
    view.read_with(cx, |root, _| {
        assert_eq!(root.right_panel.prompts.data.turns[0].context, [
            InjectedPrompt::Text("injected context".into()),
            InjectedPrompt::Hook(hisyocode_core::session::HookContext {
                event: "UserPromptSubmit".into(), text: "日本語で答えてください".into(),
            }),
        ]);
    });
    view.update(cx, |root, cx| {
        root.select_key(&ThreadKey("codex/other".into()));
        assert_eq!(root.list.selected_session().unwrap().id.0, "other");
        cx.notify();
    });
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.panel_tab(), Some(PanelTab::Prompts));
        let data = &root.right_panel.prompts.data;
        assert!(data.instructions.is_empty());
        assert!(data.turns.is_empty());
    });
}

#[gpui::test]
fn shell_child_opens_the_provider_transcript(cx: &mut gpui::TestAppContext) {
    const CHILD: &str = "019d9ae1-9afe-7d92-8d3d-9d372536083a";
    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join(".codex/sessions/2023/11/14");
    fs::create_dir_all(&directory).unwrap();
    let child = directory.join(format!("rollout-2023-11-14T22-13-20-{CHILD}.jsonl"));
    let events = [
        serde_json::json!({"type":"session_meta","timestamp":1700000000001_u64,"payload":{"id":CHILD,"cwd":"/child","source":"exec"}}),
        serde_json::json!({"type":"event_msg","timestamp":1700000000002_u64,"payload":{"type":"user_message","message":"Child prompt"}}),
        serde_json::json!({"type":"event_msg","timestamp":1700000000003_u64,"payload":{"type":"agent_message","message":"Child reply"}}),
    ];
    fs::write(&child, events.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
    fs::write(home.path().join("codex-test-state.txt"), format!("OBSERVATION_ROLLOUT_THREAD_ID={CHILD}\n")).unwrap();
    fs::write(home.path().join("codex-test-done"), "EXIT=0\n").unwrap();

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut parent = session("parent", "Parent", TurnStatus::Completed);
        parent.agent = AgentKind::Claude;
        parent.turns[0].items.push(TurnItem::Command {
            command: "python3 ~/scripts/codex-run.py --work-dir ~ --run-id test".into(),
            context: hisyocode_core::session::CommandContext {
                started_at: Some(1_700_000_000_000), cwd: None,
            },
            exit_code: Some(0), output: None, end: Default::default(),
        });
        let mut root = RootView::with_sessions(vec![parent]);
        root.term_base = Some(home.path().to_owned());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Subagents);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    let row = cx.debug_bounds("shell-child-0").expect("shell-launched Codex row");
    cx.simulate_click(row.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    draw(cx);
    view.read_with(cx, |root, _| {
        let child = root.list.selected_session().unwrap();
        assert_eq!(child.id.0, CHILD);
        assert!(child.turns.iter().flat_map(|turn| &turn.items).any(|item| {
            matches!(item, TurnItem::AssistantMessage { text } if text == "Child reply")
        }));
    });
}

#[gpui::test]
fn claude_agent_card_shows_latest_activity_and_opens_one_child(cx: &mut gpui::TestAppContext) {
    const NATIVE: &str = "019d9ae1-9afe-7d92-8d3d-9d372536083a";
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join(".claude/projects/-work");
    let directory = project.join(NATIVE).join("subagents");
    fs::create_dir_all(&directory).unwrap();
    fs::write(project.join(format!("{NATIVE}.jsonl")), "").unwrap();
    let transcript = directory.join("agent-explorer.jsonl");
    let records = [
        serde_json::json!({"type":"user","sessionId":NATIVE,"cwd":"/work","isSidechain":true,
            "timestamp":1700000000001_u64,"message":{"role":"user","content":"Inspect the UI"}}),
        serde_json::json!({"type":"assistant","sessionId":NATIVE,"cwd":"/work","isSidechain":true,
            "timestamp":1700000000002_u64,"message":{"role":"assistant","content":[
                {"type":"text","text":"Checking the UI"},
                {"type":"tool_use","id":"toolu_bash","name":"Bash","input":{"command":"cargo test -p hisyocode"}},
            ]}}),
    ];
    fs::write(&transcript, format!("{}\n{}\n", records[0], records[1])).unwrap();
    fs::write(transcript.with_extension("meta.json"), r#"{"toolUseId":"toolu_agent"}"#).unwrap();
    event_replay::save_meta(home.path(), &event_replay::ThreadMeta {
        side_session: false, account_profile: None, thread_id: "h-parent".into(), agent: "claude".into(),
        cwd: Some("/work".into()), location: Some(Location::Native), title: None, native_session_id: Some(NATIVE.into()),
        model: None, parent: None,
    }).unwrap();

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut parent = session("h-parent", "Parent", TurnStatus::Running);
        parent.agent = AgentKind::Claude;
        for id in ["toolu_agent", "toolu_missing"] {
            parent.turns[0].items.push(TurnItem::ProviderSubagent(subagents::Report {
                id: id.into(), title: Some("Inspect UI".into()), status: subagents::Status::Running,
                summary: "Inspect the UI".into(), started_at: None, updated_at: 1700000000003,
            }));
        }
        let mut root = RootView::with_sessions(vec![parent]);
        root.term_base = Some(home.path().to_owned());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Subagents);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    view.read_with(cx, |root, _| {
        let child = &root.shell_children(&root.panel_key().unwrap())[0];
        assert!(child.preview.as_deref().is_some_and(|text| text.contains("cargo test -p hisyocode")));
    });
    view.update(cx, |root, cx| {
        let mut child = session("agent-explorer", "Existing child", TurnStatus::Running);
        child.agent = AgentKind::Claude;
        child.parent = Some(root.list.selected_session().unwrap().id.clone());
        root.list.open_external(child);
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("shell-child-0").is_none());
    assert!(cx.debug_bounds("child-thread-0").is_none());

    let missing = cx.debug_bounds("provider-child-1").expect("unmatched card");
    cx.simulate_click(missing.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("provider-child-summary-1").is_some());

    let linked = cx.debug_bounds("provider-child-0").expect("matched Claude card");
    cx.simulate_click(linked.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    draw(cx);
    view.read_with(cx, |root, _| {
        let child = root.list.selected_session().unwrap();
        assert_eq!(child.id.0, "agent-explorer");
        assert!(child.turns.iter().flat_map(|turn| &turn.items).any(|item| {
            matches!(item, TurnItem::AssistantMessage { text } if text == "Checking the UI")
        }));
    });
}

#[gpui::test]
fn subagent_rows_keep_their_height_when_the_list_exceeds_the_viewport(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut parent = session("parent", "Parent", TurnStatus::Completed);
        parent.agent = AgentKind::Codex;
        parent.turns[0].items.push(TurnItem::ProviderSubagent(hisyocode_core::subagents::Report {
            id: "provider-child-0".into(),
            title: Some("Subagent with a visible title".into()),
            status: hisyocode_core::subagents::Status::Completed,
            summary: "A preview line that keeps the row multi-line.".into(),
            started_at: Some(1_000),
            updated_at: 121_000,
        }));
        let mut root = RootView::with_sessions(vec![parent]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Subagents);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(420.)));
    let min_row_height = cx.update(|window, _| theme::CONTROL_H.to_pixels(window.rem_size()) * 1.5);
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    draw(cx);
    let one_row_height = cx.debug_bounds("provider-child-0").unwrap().size.height;
    assert!(one_row_height > min_row_height, "one row height: {one_row_height:?}");

    view.update(cx, |root, cx| {
        let items = &mut root.list.sessions[0].turns[0].items;
        for index in 1..20 {
            items.push(TurnItem::ProviderSubagent(hisyocode_core::subagents::Report {
                id: format!("provider-child-{index}"),
                title: Some(format!("Subagent {index} with a visible title")),
                status: hisyocode_core::subagents::Status::Completed,
                summary: "A preview line that keeps the row multi-line.".into(),
                started_at: Some(1_000),
                updated_at: 121_000,
            }));
        }
        cx.notify();
    });
    draw(cx);
    let first_row_height = cx.debug_bounds("provider-child-0").unwrap().size.height;
    let last_row_height = cx.debug_bounds("provider-child-19").unwrap().size.height;
    assert!(first_row_height > min_row_height, "first row height: {first_row_height:?}");
    assert!(last_row_height > min_row_height, "last row height: {last_row_height:?}");
    assert_eq!(first_row_height, one_row_height, "first row after adding 19 rows");
    assert_eq!(last_row_height, one_row_height, "last row after adding 19 rows");
}

#[gpui::test]
fn agy_subagents_load_expand_and_refresh_for_the_selected_thread(cx: &mut gpui::TestAppContext) {
    const PARENT: &str = "11111111-1111-4111-8111-111111111111";
    const CHILD: &str = "22222222-2222-4222-8222-222222222222";
    const ROW: &str = "agy-child-22222222-2222-4222-8222-222222222222";
    const DETAIL: &str = "agy-child-detail-22222222-2222-4222-8222-222222222222";

    let home = temp_home("agy-subagents");
    event_replay::save_meta(&home, &event_replay::ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: "h-parent".into(),
        agent: "agy".into(),
        cwd: None,
        location: Some(Location::Native),
        title: None,
        native_session_id: Some(PARENT.into()),
        model: None,
        parent: None,
    }).unwrap();
    let brain = home.join(".gemini/antigravity-cli/brain");
    let descriptor = brain.join(PARENT).join(format!(".system_generated/subagents/{CHILD}.json"));
    fs::create_dir_all(descriptor.parent().unwrap()).unwrap();
    let set_state = |state: &str| {
        fs::write(&descriptor, serde_json::json!({
            "conversationId": CHILD, "state": state,
            "subagentDescriptor": {"role": "Auditor", "typeName": "research"},
        }).to_string()).unwrap();
    };
    set_state("SUBAGENT_STATE_ALIVE");
    let transcript = brain.join(CHILD).join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(transcript, concat!(
        "{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Review fixtures.\"}\n",
        "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-28T00:00:02Z\",\"model\":\"example-model\",\"content\":\"Done.\"}\n",
    )).unwrap();

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut parent = session("h-parent", "Parent", TurnStatus::Running);
        parent.agent = AgentKind::Other("agy".into());
        let other = session("other", "Other", TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![parent, other]);
        root.term_base = Some(home.clone());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Subagents);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds(DETAIL).is_none());
    let row_center = cx.debug_bounds(ROW).unwrap().center();
    cx.simulate_click(row_center, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds(DETAIL).is_some());
    assert_eq!(view.read_with(cx, |root, _| root.right_panel.agy.children[0].status(root.right_panel.agy.children[0].transcript.updated_at.unwrap_or(0), true)), subagents::Status::Running);

    set_state("SUBAGENT_STATE_DEAD");
    view.update(cx, |root, cx| {
        root.right_panel.agy.checked_at = None;
        root.sync_agy_subagents(cx);
    });
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds(DETAIL).is_some());
    assert_eq!(view.read_with(cx, |root, _| root.right_panel.agy.children[0].status(root.right_panel.agy.children[0].transcript.updated_at.unwrap_or(0), true)), subagents::Status::Completed);

    view.update(cx, |root, cx| {
        root.select_key(&ThreadKey("codex/other".into()));
        assert_eq!(root.list.selected_session().unwrap().id.0, "other");
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.right_panel.agy.source.is_none());
        assert!(root.right_panel.agy.children.is_empty());
        assert_eq!(root.panel_tab(), Some(PanelTab::Subagents));
    });
    fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn agy_worker_tab_is_visible_only_for_agy_and_shows_orchestrator_progress(
    cx: &mut gpui::TestAppContext,
) {
    const PARENT: &str = "44444444-4444-4444-8444-444444444444";

    let home = temp_home("agy-worker");
    event_replay::save_meta(
        &home,
        &event_replay::ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "h-agy-worker".into(),
            agent: "agy".into(),
            cwd: None,
            location: Some(Location::Native),
            title: None,
            native_session_id: Some(PARENT.into()),
            model: None,
            parent: None,
        },
    )
    .unwrap();

    let log = home
        .join(".gemini/antigravity-cli/brain")
        .join(PARENT)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        &log,
        concat!(
            "{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-11-29T10:00:00Z\",\"content\":\"直して\"}\n",
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:02Z\",\"model\":\"gemini-pro-orchestrator-neon\",\"input_tokens\":1200,\"cache_read_tokens\":400,\"output_tokens\":100,\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"src/main.rs\"}}]}\n",
            "{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:05Z\",\"model\":\"gemini-pro-orchestrator-neon\",\"input_tokens\":300,\"cache_read_tokens\":900,\"output_tokens\":80,\"tool_calls\":[{\"name\":\"exit_plan_mode\",\"args\":{\"plan\":\"右パネルにタブを出す\"}}]}\n",
            "{\"step_index\":3,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:10Z\",\"model\":\"gemini-flash-worker-agy\",\"input_tokens\":2500,\"cache_read_tokens\":1000,\"output_tokens\":220,\"content\":\"編集した\",\"tool_calls\":[{\"name\":\"update_steps\",\"args\":{\"steps\":\"[{\\\"status\\\":\\\"done\\\",\\\"title\\\":\\\"調査\\\"},{\\\"status\\\":\\\"in_progress\\\",\\\"title\\\":\\\"テスト\\\"}]\"}},{\"name\":\"edit_file\",\"args\":{\"Path\":\"crates/app-gpui/src/right_panel.rs\"}}]}\n"
        ),
    )
    .unwrap();

    let mut parent = session("h-agy-worker", "Agy Thread", TurnStatus::Running);
    parent.agent = AgentKind::Other("agy".into());
    let agy_key = ThreadKey::of(&parent);
    let other = session("other", "Codex Thread", TurnStatus::Completed);
    let other_key = ThreadKey::of(&other);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![parent, other]);
        root.term_base = Some(home.clone());
        root.select_key(&other_key);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    draw(cx);
    assert!(cx.debug_bounds("right-panel-tab-worker").is_none());
    view.read_with(cx, |root, _| assert!(!root.is_agy_panel_session()));

    view.update(cx, |root, cx| {
        root.select_key(&agy_key);
        cx.notify();
    });
    draw(cx);

    view.update(cx, |root, cx| {
        root.show_panel_tab(PanelTab::Subagents);
        root.sync_agy_subagents(cx);
    });
    draw(cx);
    let more = cx.debug_bounds("right-panel-more").unwrap().center();
    cx.simulate_click(more, gpui::Modifiers::default());
    draw(cx);
    let worker_tab = cx
        .debug_bounds("right-panel-tab-worker")
        .expect("worker tab in the overflow menu for agy")
        .center();
    cx.simulate_click(worker_tab, gpui::Modifiers::default());
    draw(cx);
    cx.run_until_parked();
    draw(cx);

    for selector in [
        "agy-worker-summary",
        "agy-worker-steps",
        "agy-worker-models",
        "agy-worker-plan",
        "agy-worker-runs",
        "agy-worker-run-3",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
    }
    assert!(cx.debug_bounds("agy-worker-run-detail-3").is_none());
    let run_row = cx.debug_bounds("agy-worker-run-3").unwrap().center();
    cx.simulate_click(run_row, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("agy-worker-run-detail-3").is_some());

    view.update(cx, |root, cx| {
        root.select_key(&other_key);
        cx.notify();
    });
    draw(cx);
    cx.simulate_click(worker_tab, gpui::Modifiers::default());
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.is_agy_panel_session());
        assert_eq!(root.panel_tab(), Some(PanelTab::Files));
    });

    view.update(cx, |root, cx| {
        root.select_key(&agy_key);
        cx.notify();
    });
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("right-panel-tab-worker").is_some());
    view.read_with(cx, |root, _| {
        assert!(root.is_agy_panel_session());
        assert_eq!(root.panel_tab(), Some(PanelTab::Worker));
    });

    fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn agy_swarm_tab_renders_live_state_fallback_and_toggle(cx: &mut gpui::TestAppContext) {
    const COORD: &str = "77777777-7777-4777-8777-777777777777";
    const WORKER: &str = "88888888-8888-4888-8888-888888888888";

    let home = temp_home("agy-swarm");
    event_replay::save_meta(
        &home,
        &event_replay::ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "h-agy-swarm".into(),
            agent: "agy".into(),
            cwd: None,
            location: Some(Location::Native),
            title: None,
            native_session_id: Some(COORD.into()),
            model: None,
            parent: None,
        },
    )
    .unwrap();

    let swarm_dir = home
        .join(".gemini/antigravity-cli/brain")
        .join(COORD)
        .join(".system_generated/swarm");
    fs::create_dir_all(&swarm_dir).unwrap();
    fs::write(
        swarm_dir.join("members.json"),
        format!(
            r#"{{
  "title": "Swarm 検証",
  "members": {{
    "coordinator": {{
      "conversation_id": "{COORD}",
      "role": "coordinator",
      "wake_mode": "working",
      "model": "gemini-pro",
      "last_read_seq": 2,
      "killed": false
    }},
    "impl-ui": {{
      "conversation_id": "{WORKER}",
      "role": "worker",
      "wake_mode": "mentions",
      "model": "gemini-flash",
      "last_read_seq": 1,
      "killed": false
    }}
  }}
}}"#
        ),
    )
    .unwrap();
    fs::write(
        swarm_dir.join("plan.json"),
        r#"{
  "goal": {"title": "右パネル対応", "line": "Swarm ボードを表示する"},
  "tasks": {"impl-ui": "UI とテストを実装"},
  "threads": [{"title": "UI", "goal": "ライブ表示", "tasks": ["swarm_view.rs"]}]
}"#,
    )
    .unwrap();
    fs::write(
        swarm_dir.join("board.jsonl"),
        concat!(
            r#"{"seq":1,"agent":"coordinator","text":"1行目\n2行目の詳細","time":"09:00:00","kind":"brief"}"#,
            "\n",
            r#"{"seq":2,"agent":"impl-ui","text":"短い進捗","time":"09:01:00"}"#,
            "\n"
        ),
    )
    .unwrap();

    let mut agy_thread = session("h-agy-swarm", "Agy Swarm", TurnStatus::Running);
    agy_thread.agent = AgentKind::Other("agy".into());
    let agy_key = ThreadKey::of(&agy_thread);

    let mut empty_agy = session("h-agy-empty", "Agy Empty", TurnStatus::Completed);
    empty_agy.agent = AgentKind::Other("agy".into());
    let empty_key = ThreadKey::of(&empty_agy);

    let other = session("other-swarm", "Codex Thread", TurnStatus::Completed);
    let other_key = ThreadKey::of(&other);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![agy_thread, empty_agy, other]);
        root.term_base = Some(home.clone());
        root.select_key(&other_key);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    draw(cx);

    assert!(cx.debug_bounds("right-panel-tab-swarm").is_none());
    view.update(cx, |root, _| {
        assert_eq!(
            root.dispatch("panel.swarm"),
            Err("Antigravity の会話で開けます".into())
        );
    });

    view.update(cx, |root, cx| {
        root.select_key(&agy_key);
        root.dispatch("panel.swarm").unwrap();
        cx.notify();
    });
    draw(cx);
    cx.run_until_parked();
    draw(cx);

    view.read_with(cx, |root, _| {
        assert_eq!(root.panel_tab(), Some(PanelTab::Swarm));
    });
    for selector in [
        "right-panel-swarm-scroll",
        "agy-swarm-summary",
        "agy-swarm-plan",
        "agy-swarm-members",
        "agy-swarm-member-0",
        "agy-swarm-member-1",
        "agy-swarm-board",
        "agy-swarm-msg-2",
        "agy-swarm-msg-1",
        "agy-swarm-msg-body-2",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
    }
    // 降順表示（#2 が #1 より上）
    let msg2_top = cx.debug_bounds("agy-swarm-msg-2").unwrap().top();
    let msg1_top = cx.debug_bounds("agy-swarm-msg-1").unwrap().top();
    assert!(msg2_top < msg1_top, "expected #2 above #1");

    // 複数行メッセージ（#1）はクリックで展開・折畳できる
    assert!(cx.debug_bounds("agy-swarm-msg-body-1").is_none());
    let msg1_center = cx.debug_bounds("agy-swarm-msg-1").unwrap().center();
    cx.simulate_click(msg1_center, gpui::Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("agy-swarm-msg-body-1").is_some());

    // 同じ内容で再同期しても右パネルを再描画しない
    let count = crate::root::root_regions::NotifyCount::watch(&view, cx);
    view.update(cx, |root, cx| {
        root.right_panel.swarm.checked_at = Some(Instant::now() - Duration::from_secs(60));
        root.sync_agy_swarm(cx);
    });
    cx.run_until_parked();
    assert_eq!(count.take(), (0, 0));

    // Swarm がない agy スレッドに切り替えると空状態になる
    view.update(cx, |root, cx| {
        root.select_key(&empty_key);
        root.sync_agy_swarm(cx);
        cx.notify();
    });
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("agy-swarm-empty").is_some());

    // 非 agy スレッドに切り替えると Files タブにフォールバックする
    view.update(cx, |root, cx| {
        root.select_key(&other_key);
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.panel_tab(), Some(PanelTab::Files));
    });

    // agy スレッドで panel.swarm をもう一度呼ぶと右パネルが閉じる
    view.update(cx, |root, cx| {
        root.select_key(&agy_key);
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.panel_tab(), Some(PanelTab::Swarm));
    });
    view.update(cx, |root, _| {
        root.dispatch("panel.swarm").unwrap();
        assert_eq!(root.panel_tab(), None);
    });

    fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn lsp_tab_displays_status_dot_rss_mib_and_expands_stderr(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::lsp::{
        InstallMethod, InstallProgress, InstallStage, LspProvenance, ServerDetection,
        ServerSourceKind, ServerState, ServerStatusSnapshot,
    };

    let project = tempfile::tempdir().unwrap();
    let cwd = project.path().to_path_buf();
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().to_path_buf();
    let (view, cx) = cx.add_window_view(move |_, _| {
        let mut s = session("lsp-tab", "LSP Tab", TurnStatus::Completed);
        s.cwd = Some(cwd.clone());
        let mut root = RootView::with_sessions(vec![s]);
        root.term_base = Some(home_path.clone());
        root.start_state_writer(home_path);
        root.list.select(0);
        root.right_panel.lsp.test_override = true;
        root.right_panel.lsp.source = Some(lsp_panel::LspPanelSource::Local {
            root: cwd.clone(),
            location: Location::Native,
        });
        root.right_panel.lsp.statuses = vec![
            ServerStatusSnapshot {
                server_id: "rust-analyzer".into(),
                display_name: "rust-analyzer".into(),
                root: cwd.clone(),
                location: Location::Native,
                state: ServerState::Indexing,
                progress_title: Some("crate index".into()),
                progress_percent: Some(65),
                rss_bytes: Some(128 * 1024 * 1024),
                resolved_path: Some(PathBuf::from("/usr/bin/rust-analyzer")),
                source_kind: ServerSourceKind::SystemPath,
                stderr_tail: vec!["warning: sample stderr line".into()],
                last_error: None,
                install_progress: None,
                provenance: Some(LspProvenance::External {
                    path: PathBuf::from("/home/u/.rustup/toolchains/stable/bin/rust-analyzer"),
                    manager: Some("rustup".into()),
                    version: Some("1.85.0".into()),
                }),
                skip_reason: None,
                project_command_unapproved: false,
            },
            ServerStatusSnapshot {
                server_id: "gopls".into(),
                display_name: "gopls".into(),
                root: cwd.clone(),
                location: Location::Native,
                state: ServerState::Failed,
                progress_title: None,
                progress_percent: None,
                rss_bytes: None,
                resolved_path: None,
                source_kind: ServerSourceKind::NotFound,
                stderr_tail: vec!["boom".into()],
                last_error: Some("起動に失敗しました".into()),
                install_progress: None,
                provenance: None,
                skip_reason: Some("go が必要".into()),
                project_command_unapproved: false,
            },
            ServerStatusSnapshot {
                server_id: "pyright".into(),
                display_name: "pyright".into(),
                root: cwd,
                location: Location::Native,
                state: ServerState::Installing,
                progress_title: None,
                progress_percent: None,
                rss_bytes: None,
                resolved_path: None,
                source_kind: ServerSourceKind::Managed,
                stderr_tail: Vec::new(),
                last_error: None,
                install_progress: Some(InstallProgress {
                    server_id: "pyright".into(),
                    stage: InstallStage::Downloading,
                    percent: Some(42),
                    message: Some("取得中".into()),
                }),
                provenance: Some(LspProvenance::Managed {
                    path: PathBuf::from("/home/u/.hisyocode/lsp/bin/pyright-langserver"),
                    version: None,
                    method: InstallMethod::Npm,
                }),
                skip_reason: None,
                project_command_unapproved: false,
            },
        ];
        root.right_panel.lsp.detected = vec![ServerDetection {
            server_id: "rust-analyzer".into(),
            display_name: "rust-analyzer".into(),
            languages: vec!["rust".into()],
            installed: true,
            resolved_path: Some(PathBuf::from("/usr/bin/rust-analyzer")),
            source: ServerSourceKind::SystemPath,
            version: Some("1.85.0".into()),
            can_install: true,
            can_remove: false,
            enabled: true,
            provenance: Some(LspProvenance::External {
                path: PathBuf::from("/home/u/.rustup/toolchains/stable/bin/rust-analyzer"),
                manager: Some("rustup".into()),
                version: Some("1.85.0".into()),
            }),
            skip_reason: None,
            update_available: None,
        }];
        root.show_panel_tab(PanelTab::Lsp);
        root
    });

    cx.simulate_resize(gpui::size(px(1200.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    assert!(cx.debug_bounds("right-panel-lsp-scroll").is_some());
    assert!(cx.debug_bounds("lsp-panel-summary").is_some());
    assert!(cx.debug_bounds("lsp-panel-stop-all").is_some());
    assert!(cx.debug_bounds("lsp-server-rust-analyzer").is_some());
    assert!(cx.debug_bounds("lsp-dot-rust-analyzer").is_some());
    assert!(cx.debug_bounds("lsp-rss-rust-analyzer").is_some());
    assert!(cx.debug_bounds("lsp-prov-rust-analyzer").is_some());
    assert!(cx.debug_bounds("lsp-project-toggle-rust-analyzer").is_some());
    assert!(cx.debug_bounds("lsp-server-gopls").is_some());
    assert!(cx.debug_bounds("lsp-cancel-pyright").is_some());
    assert!(cx.debug_bounds("lsp-stderr-body-rust-analyzer").is_none());

    // Expand stderr tail via expandable_panel_row and confirm copy button appears.
    let toggle = cx.debug_bounds("lsp-stderr-toggle-rust-analyzer").unwrap().center();
    cx.simulate_click(toggle, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("lsp-stderr-body-rust-analyzer").is_some());
    assert!(cx.debug_bounds("lsp-stderr-copy-rust-analyzer").is_some());

    // Folder-level switch persists to disabled_project_servers.
    let folder_toggle = cx
        .debug_bounds("lsp-project-toggle-rust-analyzer")
        .unwrap()
        .center();
    cx.simulate_click(folder_toggle, gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        let key = project.path().to_string_lossy().into_owned();
        assert_eq!(
            root.fill.prefs.lsp.disabled_project_servers.get(&key),
            Some(&vec!["rust-analyzer".to_string()])
        );
    });

    // Verify helper formatters and Installing label/tone.
    assert_eq!(lsp_panel::format_rss_mib(128 * 1024 * 1024), "128.0 MiB");
    assert_eq!(
        lsp_panel::server_state_label(ServerState::Installing, Some(42), false),
        "導入中 42%"
    );
    assert_eq!(
        lsp_panel::server_state_label(ServerState::Indexing, Some(65), true),
        "読込中 65%"
    );
    assert_eq!(
        lsp_panel::server_state_label(ServerState::Stopped, None, true),
        "待機"
    );
    assert_eq!(
        lsp_panel::provenance_badge(
            Some(&LspProvenance::ProjectLocal {
                path: PathBuf::from("/proj/.venv/bin/pyright"),
            }),
            ServerSourceKind::ProjectLocal,
            None
        )
        .0,
        ".venv"
    );
    assert_eq!(
        lsp_panel::provenance_badge(
            Some(&LspProvenance::ProjectLocal {
                path: PathBuf::from("/proj/node_modules/.bin/typescript-language-server"),
            }),
            ServerSourceKind::ProjectLocal,
            None
        )
        .0,
        "node_modules"
    );
    view.read_with(cx, |root, _| {
        assert_eq!(root.panel_tab(), Some(PanelTab::Lsp));
    });
}

fn lsp_fixture_detection(server_id: &str) -> hisyocode_core::lsp::ServerDetection {
    hisyocode_core::lsp::ServerDetection {
        server_id: server_id.into(),
        display_name: server_id.into(),
        languages: vec!["rust".into()],
        installed: true,
        resolved_path: None,
        source: hisyocode_core::lsp::ServerSourceKind::SystemPath,
        version: None,
        can_install: true,
        can_remove: false,
        enabled: true,
        provenance: None,
        skip_reason: None,
        update_available: None,
    }
}

fn lsp_fixture_status(
    server_id: &str,
    root: &Path,
    state: hisyocode_core::lsp::ServerState,
) -> hisyocode_core::lsp::ServerStatusSnapshot {
    hisyocode_core::lsp::ServerStatusSnapshot {
        server_id: server_id.into(),
        display_name: server_id.into(),
        root: root.to_path_buf(),
        location: Location::Native,
        state,
        progress_title: None,
        progress_percent: None,
        rss_bytes: None,
        resolved_path: None,
        source_kind: hisyocode_core::lsp::ServerSourceKind::SystemPath,
        stderr_tail: Vec::new(),
        last_error: None,
        install_progress: None,
        provenance: None,
        skip_reason: None,
        project_command_unapproved: false,
    }
}

/// Root with the LSP tab open on `project`, a cached detection, and an empty catalog snapshot,
/// i.e. the state after the first background refresh has landed.
fn lsp_seeded_root(project: &Path, home: &Path) -> RootView {
    let mut s = session("lsp-cache", "LSP Cache", TurnStatus::Completed);
    s.cwd = Some(project.to_path_buf());
    let mut root = RootView::with_sessions(vec![s]);
    root.term_base = Some(home.to_path_buf());
    root.list.select(0);
    root.show_panel_tab(PanelTab::Lsp);
    let panel = &mut root.right_panel.lsp;
    panel.source = Some(lsp_panel::LspPanelSource::Local {
        root: project.to_path_buf(),
        location: Location::Native,
    });
    panel.detected = vec![lsp_fixture_detection("fixture-ls")];
    panel.detected_key = Some((Location::Native, project.to_path_buf()));
    panel.backend.set_catalog_cache(Arc::new(LspCatalogCache {
        root: Some(project.to_path_buf()),
        ..Default::default()
    }));
    panel.checked_at = Some(Instant::now());
    root
}

use crate::root::preview::code_reader::lsp_ui::LspCatalogCache;

#[gpui::test]
fn lsp_badges_read_the_catalog_snapshot_after_lsp_toml_is_removed(cx: &mut gpui::TestAppContext) {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cwd = project.path().to_path_buf();
    fs::create_dir_all(cwd.join(".hisyocode")).unwrap();
    fs::write(
        cwd.join(".hisyocode/lsp.toml"),
        "[servers.rust-analyzer]\ncommand = \"fixture-ra\"\n",
    )
    .unwrap();
    fs::write(cwd.join("Cargo.toml"), "[package]\n").unwrap();
    let view = cx.new(|_| {
        let mut root = lsp_seeded_root(&cwd, home.path());
        root.right_panel.lsp.test_override = true;
        root.right_panel.lsp.detected = vec![lsp_fixture_detection("rust-analyzer")];
        let cache = LspCatalogCache::compute(home.path(), Some(&cwd), &root.fill.prefs.lsp);
        assert!(cache.matched_server_ids.contains("rust-analyzer"));
        root.right_panel.lsp.backend.set_catalog_cache(Arc::new(cache));
        root
    });
    // Render paths must keep answering from the snapshot without touching the filesystem.
    fs::remove_dir_all(cwd.join(".hisyocode")).unwrap();
    fs::remove_file(cwd.join("Cargo.toml")).unwrap();
    view.read_with(cx, |root, _| {
        let badge = root.right_panel.lsp.badge_map().remove("rust-analyzer").unwrap();
        assert!(badge.project_command_unapproved);
        assert_eq!(badge.project_command.as_deref(), Some("fixture-ra"));
        assert_eq!(badge.approval_root.as_deref(), Some(cwd.as_path()));

        let by_path = root.lsp_badge_for_path(&cwd.join("src/main.rs")).unwrap();
        assert_eq!(by_path.server_id, "rust-analyzer");
        assert!(by_path.project_command_unapproved);
        assert_eq!(by_path.project_command.as_deref(), Some("fixture-ra"));
        assert!(root.lsp_badge_for_path(&cwd.join("notes.unknown-ext")).is_none());
    });
}

#[gpui::test]
fn lsp_badge_for_path_is_none_until_the_catalog_snapshot_lands(cx: &mut gpui::TestAppContext) {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cwd = project.path().to_path_buf();
    let view = cx.new(|_| {
        let root = lsp_seeded_root(&cwd, home.path());
        *root.right_panel.lsp.backend.catalog.lock().unwrap() = None;
        root
    });
    view.read_with(cx, |root, _| {
        assert!(root.lsp_badge_for_path(&cwd.join("src/main.rs")).is_none());
    });
}

#[gpui::test]
fn lsp_tab_does_not_redetect_or_poll_without_running_servers(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::lsp::ServerState;

    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cwd = project.path().to_path_buf();
    let view = cx.new(|_| lsp_seeded_root(&cwd, home.path()));
    let stale = Instant::now().checked_sub(Duration::from_secs(6)).unwrap();
    view.update(cx, |root, cx| {
        root.right_panel.lsp.checked_at = Some(stale);
        root.sync_lsp_panel(cx);
        let panel = &root.right_panel.lsp;
        assert!(!panel.loading, "no running server: nothing to poll");
        assert_eq!(panel.checked_at, Some(stale));

        // A running server resumes the 5 s status poll, still without re-detecting.
        root.right_panel.lsp.statuses = vec![lsp_fixture_status("fixture-ls", &cwd, ServerState::Ready)];
        root.sync_lsp_panel(cx);
        assert!(root.right_panel.lsp.loading);
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let panel = &root.right_panel.lsp;
        assert!(!panel.loading);
        assert!(panel.checked_at.is_some_and(|at| at > stale));
        assert_eq!(panel.detected, vec![lsp_fixture_detection("fixture-ls")]);
        assert!(panel.statuses.is_empty(), "pool not running: poll reports no servers");
    });
}

#[gpui::test]
fn lsp_status_sync_waits_for_a_new_pool_status_generation(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::lsp::ServerState;

    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cwd = project.path().to_path_buf();
    let view = cx.new(|_| lsp_seeded_root(&cwd, home.path()));
    view.update(cx, |root, cx| {
        let generation = root.right_panel.lsp.backend.get_or_init_pool().status_generation();
        root.right_panel.lsp.status_generation = Some(generation);
        root.right_panel.lsp.statuses =
            vec![lsp_fixture_status("fixture-ls", &cwd, ServerState::Stopped)];
        root.sync_lsp_panel(cx);
        assert_eq!(root.right_panel.lsp.statuses.len(), 1, "same generation: keep statuses");

        root.right_panel.lsp.status_generation = Some(generation.wrapping_add(1));
        root.sync_lsp_panel(cx);
        let panel = &root.right_panel.lsp;
        assert!(panel.statuses.is_empty(), "new generation: mirror the pool");
        assert_eq!(panel.status_generation, Some(generation));
        assert!(!panel.loading);
    });
}

#[gpui::test]
fn lsp_panel_stays_idle_while_settings_are_open(cx: &mut gpui::TestAppContext) {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cwd = project.path().to_path_buf();
    let view = cx.new(|_| lsp_seeded_root(&cwd, home.path()));
    view.update(cx, |root, cx| {
        root.invalidate_lsp_cache();
        root.settings.open = true;
        root.settings.select_page(crate::settings::Page::Lsp);
        root.sync_lsp_panel(cx);
        assert!(!root.right_panel.lsp.loading, "settings page owns LSP reads while open");

        root.settings.open = false;
        root.sync_lsp_panel(cx);
        assert!(root.right_panel.lsp.loading, "closing settings resumes the refresh");
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let panel = &root.right_panel.lsp;
        assert!(!panel.loading);
        assert!(!panel.catalog_dirty);
        assert_eq!(panel.detected_key, Some((Location::Native, cwd.clone())));
        assert!(panel.backend.catalog_cache(Some(&cwd)).is_some());
    });
}

#[gpui::test]
fn lsp_focus_refresh_runs_only_on_selection_or_focus_changes(cx: &mut gpui::TestAppContext) {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cwd = project.path().to_path_buf();
    let view = cx.new(|_| lsp_seeded_root(&cwd, home.path()));
    view.update(cx, |root, cx| {
        root.refresh_lsp_on_focus_or_project_change(true, cx);
        assert_eq!(root.right_panel.lsp.last_project_root.as_deref(), Some(cwd.as_path()));
        assert!(root.right_panel.lsp.catalog_dirty, "gaining focus reloads lsp.toml");

        // Same selection and focus: the project root is not recomputed.
        root.right_panel.lsp.catalog_dirty = false;
        root.right_panel.lsp.last_project_root = None;
        root.refresh_lsp_on_focus_or_project_change(true, cx);
        assert!(root.right_panel.lsp.last_project_root.is_none());
        assert!(!root.right_panel.lsp.catalog_dirty);

        root.selection_revision += 1;
        root.refresh_lsp_on_focus_or_project_change(true, cx);
        assert_eq!(root.right_panel.lsp.last_project_root.as_deref(), Some(cwd.as_path()));
        assert!(!root.right_panel.lsp.catalog_dirty, "selection change alone keeps the catalog");
    });
}
