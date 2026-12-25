use super::*;
use crate::root::{Focus, tests::session};
use hisyocode_core::session::TurnStatus;

fn select_range(root: &mut RootView) {
    root.pick_preview_target(Theme::current());
    let state = &mut root.right_panel.preview;
    let report = serde_json::json!({
        "event": "selected", "token": state.token, "url": "http://localhost:8989",
        "target": { "kind": "range", "rect": { "x": 2, "y": 3, "width": 11, "height": 20 } }
    });
    assert!(state.receive(protocol::parse(&report.to_string()).unwrap()));
    state.set_text(PreviewField::Comment, "余白を確認".into());
}

fn open_preview(root: &mut RootView) {
    root.show_panel_tab(PanelTab::Browser);
    root.open_development_preview("http://localhost:8989").unwrap();
}

fn draw(cx: &mut gpui::VisualTestContext) {
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
}

#[gpui::test]
fn preview_field_keys_keep_the_conversation_and_only_enter_in_css_runs_a_trial(
    cx: &mut gpui::TestAppContext,
) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![
            session("previous", "previous", TurnStatus::Completed),
            session("preview-keys", "preview", TurnStatus::Completed),
            session("next", "next", TurnStatus::Completed),
        ]);
        root.list.select(1);
        open_preview(&mut root);
        root.composer.set_draft("送信前の下書き");
        root.pick_preview_target(Theme::current());
        let state = &mut root.right_panel.preview;
        let report = serde_json::json!({
            "event": "selected", "token": state.token, "url": "http://localhost:8989",
            "target": { "kind": "element", "selector": "#target", "tag": "p", "text": "",
                "rect": { "x": 2, "y": 3, "width": 11, "height": 20 }, "computed": {} }
        });
        assert!(state.receive(protocol::parse(&report.to_string()).unwrap()));
        state.set_text(PreviewField::Css, "color: red".into());
        root
    });
    cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(880.)));
    let owner = view.read_with(cx, |root, _| root.displayed_key());
    for (field, selector, expected_trial) in [
        (PreviewField::Comment, "preview-comment", None),
        (PreviewField::Css, "preview-css", Some(1)),
    ] {
        draw(cx);
        let input = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(input, gpui::Modifiers::default());
        for stroke in ["enter", "up", "down"] {
            cx.simulate_keystrokes(stroke);
            view.read_with(cx, |root, _| {
                assert_eq!(root.focus, Focus::PreviewField(field));
                assert_eq!(root.displayed_key(), owner);
                assert_eq!(root.composer.draft, "送信前の下書き");
                assert_eq!(root.right_panel.preview.pending_trial, expected_trial);
            });
        }
        cx.simulate_keystrokes("escape");
        assert_eq!(view.read_with(cx, |root, _| root.focus), Focus::Composer);
    }
}

#[gpui::test]
fn cleared_preview_comment_does_not_edit_or_switch_the_conversation(
    cx: &mut gpui::TestAppContext,
) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![
            session("previous", "previous", TurnStatus::Completed),
            session("preview-keys", "preview", TurnStatus::Completed),
            session("next", "next", TurnStatus::Completed),
        ]);
        root.list.select(1);
        open_preview(&mut root);
        select_range(&mut root);
        root.composer.set_draft("送信前の下書き");
        root
    });
    cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(880.)));
    draw(cx);
    let input = cx.debug_bounds("preview-comment").unwrap().center();
    cx.simulate_click(input, gpui::Modifiers::default());
    let owner = view.update(cx, |root, cx| {
        assert_eq!(root.focus, Focus::PreviewField(PreviewField::Comment));
        assert_eq!(
            root.input_target(),
            Some(InputField::Preview(PreviewField::Comment))
        );
        root.right_panel.preview.clear_selection();
        assert!(root.input_target().is_none());
        cx.notify();
        root.displayed_key().unwrap()
    });
    for stroke in ["backspace", "shift-up", "shift-down"] {
        cx.simulate_keystrokes(stroke);
        view.read_with(cx, |root, _| {
            assert_eq!(root.focus, Focus::PreviewField(PreviewField::Comment));
            assert_eq!(root.displayed_key().as_ref(), Some(&owner));
            assert_eq!(root.composer.draft, "送信前の下書き");
            assert!(root.marked.is_empty());
        });
    }
}

#[gpui::test]
fn folded_or_covered_preview_hides_and_restores_with_its_inputs(
    cx: &mut gpui::TestAppContext,
) {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("notes.txt");
    std::fs::write(&file, "Local file").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![
            session("preview-visibility", "preview", TurnStatus::Completed),
            session("other", "other", TurnStatus::Completed),
        ]);
        root.list.select(0);
        open_preview(&mut root);
        select_range(&mut root);
        root.right_panel.preview.set_text(PreviewField::Css, "color: blue".into());
        root
    });
    cx.simulate_resize(gpui::size(gpui::px(900.), gpui::px(880.)));
    let visible = |cx: &mut gpui::VisualTestContext| {
        draw(cx);
        view.read_with(cx, |root, _| root.plugins.webview.borrow().is_visible())
    };
    assert!(visible(cx));
    view.update(cx, |root, cx| {
        root.right_panel.overflow_open = true;
        cx.notify();
    });
    assert!(!visible(cx));
    view.update(cx, |root, cx| {
        root.right_panel.overflow_open = false;
        root.load_file_view(&file).unwrap();
        cx.notify();
    });
    assert!(visible(cx));
    assert!(view.read_with(cx, |root, _| root.file_view().is_some()));
    view.update(cx, |root, cx| {
        root.show_conversation();
        cx.notify();
    });
    let side_shortcut = if cfg!(target_os = "macos") { "cmd-j" } else { "ctrl-j" };
    cx.simulate_keystrokes(side_shortcut);
    assert!(!visible(cx));
    let widths = cx.update(|window, cx| view.read(cx).window_widths(window));
    assert!(widths.side > 0.);
    assert_eq!(widths.panel, 0.);
    cx.simulate_keystrokes(side_shortcut);
    assert!(visible(cx));

    for change_tab in [true, false] {
        view.update(cx, |root, cx| {
            if change_tab {
                root.show_panel_tab(PanelTab::Files);
            } else {
                root.toggle_right_panel();
            }
            cx.notify();
        });
        assert!(!visible(cx));
        view.update(cx, |root, cx| {
            root.show_panel_tab(PanelTab::Browser);
            cx.notify();
        });
        assert!(visible(cx));
        view.read_with(cx, |root, _| {
            let state = &root.right_panel.preview;
            assert_eq!(state.text(PreviewField::Comment), "余白を確認");
            assert_eq!(state.text(PreviewField::Css), "color: blue");
        });
    }

    view.update(cx, |root, cx| {
        root.list.select(1);
        cx.notify();
    });
    assert!(!visible(cx));
    view.read_with(cx, |root, _| {
        assert!(root.right_panel.preview.page.is_none());
        assert!(root.right_panel.preview.text(PreviewField::Comment).is_empty());
        assert!(root.right_panel.preview.text(PreviewField::Css).is_empty());
    });
}

#[test]
fn preview_yields_to_app_dialogs_and_backdrops() {
    use crate::root::{ComposerMenu, PendingConfirm, ProviderId, SidebarContext, SidebarMenu};
    use crate::root::link_menu::{LinkItem, MenuTarget};
    use hisyocode_core::session::TurnItem;
    use hisyocode_server::mcp::mcp_auth::{PendingApproval, Scope};

    let folder = tempfile::tempdir().unwrap();
    let cases: &[(&str, fn(&mut RootView))] = &[
        ("settings", |root| root.settings.open = true),
        ("usage", |root| root.usage_page.open = true),
        ("palette", |root| root.palette.open = true),
        ("confirmation", |root| root.pending_confirm = Some(PendingConfirm {
            command: "test".into(),
            title: String::new(),
            detail: String::new(),
            thread_keys: Vec::new(),
        })),
        ("workspace editor", |root| root.edit_workspace(None)),
        ("sidebar menu", |root| root.sidebar_menu = Some(SidebarMenu::Filter)),
        ("sidebar context", |root| root.show_sidebar_context(
            SidebarContext::Thread(root.displayed_key().unwrap()), gpui::Point::default(),
        )),
        ("context menu", |root| root.open_context_menu(
            MenuTarget::Link(LinkItem::web("page", "http://localhost")), gpui::Point::default(),
        )),
        ("thread actions", |root| root.thread_actions_open = true),
        ("thread info", |root| root.thread_info_open = true),
        ("composer menu", |root| root.composer_menu = Some(ComposerMenu::Model)),
        ("branch picker", |root| root.project_git.picker = true),
        ("bookmarks", |root| root.plugins.bookmarks_open = true),
        ("fork", |root| root.open_fork_dialog().unwrap()),
        ("rollback", |root| root.open_rollback_dialog().unwrap()),
        ("switch AI", |root| root.open_provider_switch_dialog(
            ProviderId("claude".into()), "sonnet".into(), None,
        ).unwrap()),
        ("transfer", |root| root.open_transfer_dialog().unwrap()),
        ("delegate", |root| root.open_delegate_dialog().unwrap()),
        ("work split", |root| root.open_work_split(None).unwrap()),
        ("fanout", |root| root.open_fanout_dialog()),
        ("schedule", |root| root.open_schedule_dialog().unwrap()),
        ("automation", |root| root.open_automation().unwrap()),
        ("provider config", |root| root.open_provider_config(false).unwrap()),
        ("guest sharing", |root| root.open_guest_share(&root.displayed_key().unwrap()).unwrap()),
        ("terminal history", |root| root.open_terminal_history()),
        ("MCP approval", |root| root.settings.mcp.pending = Some(PendingApproval {
            id: "preview-test".into(),
            client_name: "Test client".into(),
            redirect_uri: "http://localhost/callback".into(),
            scope: Scope::Read,
        })),
    ];
    for (name, open) in cases {
        let mut row = session("preview-dialog", "preview", TurnStatus::Completed);
        row.cwd = Some(folder.path().to_owned());
        row.turns[0].items.push(TurnItem::UserMessage { text: "Preview this page".into() });
        let mut root = RootView::with_sessions(vec![row]);
        root.term_base = Some(folder.path().to_owned());
        root.list.select(0);
        open_preview(&mut root);
        assert!(root.can_show_development_preview(), "{name}");
        open(&mut root);
        assert!(root.preview_visible(), "{name}");
        assert!(!root.can_show_development_preview(), "{name}");
    }
}

#[gpui::test]
fn preview_hides_when_an_image_is_opened_or_annotated(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::{session::conversation_image::ConversationImage, session::TurnItem};

    let folder = tempfile::tempdir().unwrap();
    let image = folder.path().join("image.png");
    image::RgbaImage::new(16, 16).save(&image).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("preview-image", "preview", TurnStatus::Completed);
        row.turns[0].items = vec![
            TurnItem::OtherTool { name: "Read".into() },
            TurnItem::OutputImages {
                images: vec![ConversationImage::reference(image.to_str().unwrap(), "")],
                tool: true,
            },
        ];
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        open_preview(&mut root);
        root
    });
    cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(880.)));
    let visible = |cx: &mut gpui::VisualTestContext| {
        draw(cx);
        view.read_with(cx, |root, _| root.plugins.webview.borrow().is_visible())
    };
    assert!(visible(cx));
    let thumbnail = cx.debug_bounds("transcript-image-thumbnail").unwrap().center();
    cx.simulate_click(thumbnail, gpui::Modifiers::default());
    assert!(!visible(cx));
    assert!(view.read_with(cx, |root, _| root.lightbox.is_some()));
    cx.simulate_keystrokes("escape");
    assert!(visible(cx));

    cx.update(|window, cx| view.update(cx, |root, cx| root.open_annotation(&image, window, cx)));
    assert!(!visible(cx));
    assert!(view.read_with(cx, |root, _| root.annotation.is_some()));
    cx.simulate_keystrokes("escape");
    assert!(visible(cx));
}

#[test]
fn new_thread_accepts_preview_annotations_only_for_its_current_draft() {
    let mut root = RootView::new();
    root.open_new_thread().unwrap();
    open_preview(&mut root);
    root.composer.set_draft("新しいスレッドの下書き");
    select_range(&mut root);
    root.append_preview_annotation().unwrap();
    assert!(root.new_thread.open);
    assert!(root.composer.draft.starts_with("新しいスレッドの下書き\n\n"));
    assert!(root.composer.draft.ends_with("余白を確認"));

    select_range(&mut root);
    root.close_new_thread();
    root.open_new_thread().unwrap();
    root.composer.set_draft("次の下書き");
    assert!(root.append_preview_annotation().is_err());
    assert_eq!(root.composer.draft, "次の下書き");
}

#[test]
fn new_thread_accepts_preview_annotation_from_a_read_only_thread() {
    let mut root = RootView::new();
    let external = root.list.open_external(session(
        "external-preview",
        "external",
        TurnStatus::Completed,
    ));
    root.list.select(root.list.index_of(&external).unwrap());
    assert!(root.showing_external_thread());

    root.open_new_thread().unwrap();
    assert!(root.new_thread.open);
    assert!(root.showing_external_thread());
    open_preview(&mut root);
    select_range(&mut root);
    root.append_preview_annotation().unwrap();
    assert!(root.composer.draft.ends_with("余白を確認"));
}

#[test]
fn empty_composer_accepts_preview_annotation_without_a_selected_thread() {
    let mut root = RootView::new();
    assert!(root.empty_composer());
    open_preview(&mut root);
    select_range(&mut root);
    root.append_preview_annotation().unwrap();
    assert!(root.empty_composer());
    assert!(root.composer.draft.ends_with("余白を確認"));
}

#[test]
fn adds_the_annotation_to_the_active_draft_and_rejects_a_switched_thread() {
    let mut root = RootView::with_sessions(vec![
        session("preview-a", "first", TurnStatus::Completed),
        session("preview-b", "second", TurnStatus::Completed),
    ]);
    root.list.select(0);
    root.show_panel_tab(PanelTab::Browser);
    root.composer.set_draft("既存の下書き");
    root.open_development_preview("http://localhost:8989")
        .unwrap();
    select_range(&mut root);
    root.append_preview_annotation().unwrap();
    assert!(root.composer.draft.starts_with("既存の下書き\n\n### "));
    assert!(root.composer.draft.contains("http://localhost:8989"));
    assert!(root.composer.draft.contains("x=2, y=3, 11 × 20 px"));
    assert!(root.composer.draft.ends_with("余白を確認"));

    select_range(&mut root);
    let first = root.displayed_key();
    root.list.select(1);
    assert_ne!(root.displayed_key(), first);
    root.composer.set_draft("切替先の下書き");
    assert!(root.append_preview_annotation().is_err());
    assert_eq!(root.composer.draft, "切替先の下書き");
    assert!(root.right_panel.preview.page.is_none());
}

#[gpui::test]
fn browser_page_leaves_the_panel_resize_handle_draggable(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("preview-resize", "preview", TurnStatus::Completed)]);
        root.list.select(0);
        open_preview(&mut root);
        root
    });
    cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(880.)));
    draw(cx);
    let handle = cx.debug_bounds("right-panel-resize").unwrap();
    let page = view.read_with(cx, |root, _| root.plugins.webview.borrow().last_bounds(protocol::ID).unwrap());
    assert!(page.x >= f64::from(f32::from(handle.right())), "{page:?} overlaps {handle:?}");
    let start = gpui::point(handle.center().x, gpui::px((page.y + page.height / 2.) as f32));
    let end = gpui::point(start.x + gpui::px(40.), start.y);
    cx.simulate_event(gpui::MouseDownEvent { position: start, click_count: 1, ..Default::default() });
    cx.simulate_event(gpui::MouseMoveEvent {
        position: end, pressed_button: Some(gpui::MouseButton::Left), ..Default::default()
    });
    cx.simulate_event(gpui::MouseUpEvent { position: end, click_count: 1, ..Default::default() });
    draw(cx);
    let moved = view.read_with(cx, |root, _| root.plugins.webview.borrow().last_bounds(protocol::ID).unwrap());
    assert_eq!(moved.x, page.x + 40.);
    assert_eq!(moved.width, page.width - 40.);
}

#[gpui::test]
fn browser_address_places_a_preview_and_comment_input_appends_a_draft(
    cx: &mut gpui::TestAppContext,
) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session(
            "preview-ui",
            "preview",
            TurnStatus::Completed,
        )]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Browser);
        root.right_panel.address = "http://localhost:5173".into();
        root.focus = super::super::Focus::BrowserAddress;
        root
    });
    cx.simulate_resize(gpui::size(gpui::px(1100.), gpui::px(880.)));
    cx.simulate_keystrokes("enter");
    let draw = |cx: &mut gpui::VisualTestContext| {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
    };
    draw(cx);
    assert!(cx.debug_bounds("development-preview").is_some());
    view.update(cx, |root, cx| {
        assert!(root.plugins.webview.borrow().is_visible());
        assert_eq!(
            root.plugins.webview.borrow().active_id(),
            Some(protocol::ID)
        );
        select_range(root);
        root.right_panel
            .preview
            .set_text(PreviewField::Comment, String::new());
        cx.notify();
    });
    draw(cx);
    let input = cx.debug_bounds("preview-comment").unwrap().center();
    cx.simulate_click(input, gpui::Modifiers::default());
    draw(cx);
    cx.simulate_input("ここを確認");
    view.update(cx, |root, _| {
        assert_eq!(
            root.right_panel.preview.text(PreviewField::Comment),
            "ここを確認"
        );
        root.append_preview_annotation().unwrap();
        assert!(root.composer.draft.ends_with("ここを確認"));
    });
}

#[gpui::test]
fn ai_browser_open_preserves_terminal_focus(cx: &mut gpui::TestAppContext) {
    const SITE: &str = "http://localhost:8989";
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("browser-ai", "Browser", TurnStatus::Completed)]);
        root.list.select(0);
        root.focus = Focus::Terminal;
        root.browser_session().set_sites(browser::Sites::from([(SITE.into(), true)]));
        root
    });
    let browser = view.read_with(cx, |root, _| root.browser_session());
    std::thread::scope(|scope| {
        let result = scope.spawn(|| browser.submit(browser::Action::Navigate { url: SITE.into() }, || true));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !browser.state().busy {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        view.update(cx, |root, _| {
            root.sync_browser_automation();
            assert_eq!(root.panel_tab(), Some(PanelTab::Browser));
            assert!(root.preview_owned_by_current_conversation());
            assert_eq!(root.focus, Focus::Terminal);
        });
        browser.manual_navigation();
        assert_eq!(result.join().unwrap().err(), Some(browser::INTERRUPTED));
    });
}

#[gpui::test]
fn browser_toolbar_and_palette_share_takeover_permission_and_history(cx: &mut gpui::TestAppContext) {
    const SITE: &str = "http://localhost:8989";
    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("browser-ai", "Browser", TurnStatus::Completed)]);
        root.list.select(0);
        root.set_worktree_test_home(home.path());
        open_preview(&mut root);
        root
    });
    cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(900.)));
    draw(cx);
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        let center = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(center, gpui::Modifiers::default());
        draw(cx);
    };

    click(cx, "browser-allow-site");
    assert_eq!(browser::load_sites(home.path()).get(SITE), Some(&true));
    click(cx, "browser-allow-site");
    assert_eq!(browser::load_sites(home.path()).get(SITE), Some(&false));
    click(cx, "browser-allow-site");

    let browser = view.read_with(cx, |root, _| root.browser_session());
    click(cx, "browser-takeover");
    assert!(browser.state().takeover);
    click(cx, "browser-takeover");
    assert!(!browser.state().takeover);

    view.update(cx, |root, cx| {
        root.fill.prefs.language = hisyocode_core::ui_prefs::UiLanguage::En;
        let labels = crate::palette::commands();
        let english = |id| root.label(labels.iter().find(|(command, _)| *command == id).unwrap().1);
        assert_eq!(english("browser.takeover"), "Take browser control");
        assert_eq!(root.label("AI の操作履歴"), "AI browser history");
        assert_eq!(root.label(browser::TAKEN_OVER), "You have browser control");
        root.dispatch("palette.open").unwrap();
        root.palette.edit_query("Take browser control".into());
        root.palette.refresh_pane_commands(root.fill.prefs.language, |_| true);
        root.submit_palette().unwrap();
        assert!(browser.state().takeover);
        root.dispatch("palette.open").unwrap();
        root.palette.edit_query("Resume AI browser control".into());
        root.palette.refresh_pane_commands(root.fill.prefs.language, |_| true);
        root.submit_palette().unwrap();
        assert!(!browser.state().takeover);
        cx.notify();
    });

    struct Console;
    impl browser::Driver for Console {
        fn execute(&mut self, request: browser::Request) {
            request.authorize(SITE).unwrap();
            request.finish(Ok((browser::Observation {
                url: SITE.into(),
                console: vec![browser::ConsoleEntry { level: "error".into(), message: "preview error".into() }],
                ..browser::Observation::default()
            }, None)));
        }
    }
    std::thread::scope(|scope| {
        let result = scope.spawn(|| browser.submit(browser::Action::Observe, || true));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !browser.state().busy {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        browser.dispatch(&mut Console);
        assert!(result.join().unwrap().is_ok());
    });
    draw(cx);
    click(cx, "browser-history");
    assert!(cx.debug_bounds("browser-history-row-0").is_some());
    view.read_with(cx, |root, _| {
        let rows = root.browser_session().history();
        assert_eq!(rows[0].console_errors, 1);
        assert!(root.browser_history_text(&rows[0]).contains("preview error"));
        assert!(root.browser_history_text(&rows[0]).contains("Observe page"));
    });
    click(cx, "browser-draft-0");
    view.read_with(cx, |root, _| {
        assert!(root.composer.draft.contains("error · preview error"));
    });
}

#[test]
fn stale_selection_and_trial_reports_do_not_change_the_current_selection() {
    let mut state = DevelopmentPreview {
        token: 7,
        picking: true,
        ..Default::default()
    };
    let cancelled = Message::Cancelled { token: 6 };
    assert!(!state.receive(cancelled));
    assert!(state.picking);
    state.pending_trial = Some(3);
    assert!(!state.receive(Message::Trial {
        token: 7,
        request: 2,
        changes: None
    }));
    assert!(!state.receive(Message::Trial {
        token: 6,
        request: 3,
        changes: None
    }));
    assert_eq!(state.pending_trial, Some(3));
    assert!(state.receive(Message::Trial {
        token: 7,
        request: 3,
        changes: None
    }));
    assert!(state.css_error);
}

#[cfg(unix)]
#[test]
fn preview_launch_button_uses_folder_confirmation_before_a_command_runs() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut row = session("preview-project", "launch", TurnStatus::Completed);
    row.cwd = Some(cwd.clone());
    let mut root = RootView::with_sessions(vec![row]);
    root.term_base = Some(home.path().to_owned());
    root.list.select(0);
    root.show_panel_tab(PanelTab::Browser);
    let project = root.terminal_project().unwrap();
    root.right_panel.port_project = Some(super::super::PanelSource::Local(project.clone()));
    let action = project_actions::add(&cwd, "start", "sleep", vec!["60".into()]).unwrap();
    root.toggle_preview_action(action.id.clone()).unwrap();
    assert!(root.running_actions.is_empty());
    assert_eq!(project_actions::permission(home.path(), &project), Ok(None));
    root.confirm_pending().unwrap();
    assert_eq!(
        project_actions::permission(home.path(), &project),
        Ok(Some(true))
    );
    assert_eq!(root.running_actions.len(), 1);
    let key = root.running_actions.keys().next().unwrap().clone();
    let pid = root.running_actions[&key].id();
    root.desktop_services = true;
    root.stop_resident_action(key.clone(), |_| Err(std::io::Error::other("stop failed")))
        .unwrap();
    root.selection_revision += 1;
    let (_, run) = root.manual_jobs.pop_front().unwrap();
    run().unwrap()(&mut root).unwrap();
    assert_eq!(root.running_actions[&key].id(), pid);
    root.desktop_services = false;
    assert!(root.stop_resident_action(key.clone(), |_| Err(std::io::Error::other("stop failed")))
        .is_err());
    assert_eq!(root.running_actions[&key].id(), pid);
    root.toggle_preview_action(action.id).unwrap();
    assert!(root.running_actions.is_empty());
}
