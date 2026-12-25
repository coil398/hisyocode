use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::px;
use hisyocode_core::session::TurnStatus;
use hisyocode_core::settings::sidebar_plugins;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::project::workspaces::Workspace;

use crate::root::RootView;
use crate::settings::Page;
use crate::webview::{WebInsertDispatch, WebInsertOutcome};

#[gpui::test]
fn web_plugin_reports_insert_only_after_confirmation(cx: &mut gpui::TestAppContext) {
    let (_home, view, cx) = setup_root(cx, Vec::new());
    const LINK: &str = "https://example.com/docs";

    for reply in [
        Some(WebInsertOutcome::Inserted),
        Some(WebInsertOutcome::NoInput),
        Some(WebInsertOutcome::TimedOut),
        Some(WebInsertOutcome::Failed),
    ] {
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(outcome) = reply {
            tx.send(outcome).unwrap();
        }
        view.update(cx, |root, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("previous".into()));
            root.fill.status = None;
            root.finish_web_insert("muse", LINK, WebInsertDispatch::Pending(rx), cx);
            assert!(root.fill.status.is_none());
        });
        cx.run_until_parked();
        drop(tx);

        let (status, clipboard) = match reply {
            Some(WebInsertOutcome::Inserted) => ("Muse の入力欄に追加しました", "previous"),
            Some(WebInsertOutcome::NoInput) => ("入力欄が見つからないためコピーしました", LINK),
            Some(WebInsertOutcome::TimedOut | WebInsertOutcome::Failed) | None => {
                ("リンクをコピーしました", LINK)
            }
        };
        view.read_with(cx, |root, _| {
            assert_eq!(root.fill.status.as_deref(), Some(status));
        });
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                Some(clipboard)
            );
        });
    }
}

struct TmpHome(PathBuf);

impl TmpHome {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hisyocode-plugins-ui-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TmpHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn setup_root(
    cx: &mut gpui::TestAppContext,
    sessions: Vec<hisyocode_core::session::Session>,
) -> (TmpHome, gpui::Entity<RootView>, &mut gpui::VisualTestContext) {
    let home = TmpHome::new("view");
    let dir = home.0.clone();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(sessions);
        root.term_base = Some(dir.clone());
        root.start_plugins(&dir);
        root
    });
    cx.simulate_resize(gpui::size(px(1100.), px(880.)));
    (home, view, cx)
}

fn draw_webview_frame(cx: &mut gpui::VisualTestContext) {
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
}

#[gpui::test]
fn dot_actions_capture_the_public_url_and_fit_settings_viewports(
    cx: &mut gpui::TestAppContext,
) {
    let (_home, view, cx) = setup_root(cx, Vec::new());
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    let custom_url = "https://example.com/custom-dot";
    view.update(cx, |root, cx| {
        root.toggle_plugin_enabled("dot").unwrap();
        root.save_plugin_url("dot", custom_url).unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    assert!(cx.debug_bounds("plugin-row-dot").is_some());
    let sidebar_open = cx.debug_bounds("plugin-open-dot-chatgpt").unwrap();
    assert!(sidebar_open.left() >= px(0.) && sidebar_open.right() <= px(960.));
    cx.update(|_, app| app.open_url("https://example.invalid/test-reset"));
    cx.simulate_click(sidebar_open.center(), gpui::Modifiers::default());
    assert_eq!(cx.opened_url().as_deref(), Some(sidebar_plugins::DOT_URL));
    view.read_with(cx, |root, _| {
        assert_eq!(root.plugin_url("dot").as_deref(), Some(custom_url));
        assert!(root.is_plugin_enabled("dot"));
        assert!(!root.displaying_web_plugin());
        assert!(!root.plugins.webview.borrow().is_visible());
    });

    view.update(cx, |root, cx| {
        root.settings.open = true;
        root.settings.select_page(Page::Plugins);
        cx.notify();
    });
    for (width, height) in [(960., 720.), (720., 480.)] {
        cx.simulate_resize(gpui::size(px(width), px(height)));
        draw_webview_frame(cx);
        let card = cx.debug_bounds("settings-row-plugin-dot").unwrap();
        let viewport = cx.debug_bounds("settings-scroll").unwrap();
        view.update(cx, |root, _| {
            let scroll = root.settings.scroll();
            let y = scroll.offset().y + viewport.top() - card.top() + px(8.);
            scroll.set_offset(gpui::point(px(0.), y));
        });
        draw_webview_frame(cx);
        let card = cx.debug_bounds("settings-row-plugin-dot").unwrap();
        let toggle = cx.debug_bounds("plugin-toggle-dot").unwrap();
        let open = cx.debug_bounds("plugin-settings-open-dot-chatgpt").unwrap();
        assert!(card.left() >= px(0.) && card.right() <= px(width));
        assert!(
            card.top() >= px(0.) && card.bottom() <= px(height),
            "size={width}x{height}, card={card:?}"
        );
        assert!(
            toggle.bottom() <= open.top(),
            "size={width}x{height}, toggle={toggle:?}, open={open:?}"
        );
        assert!(open.left() >= px(0.) && open.right() <= px(width));
        cx.update(|_, app| app.open_url("https://example.invalid/test-reset"));
        cx.simulate_click(open.center(), gpui::Modifiers::default());
        assert_eq!(cx.opened_url().as_deref(), Some(sidebar_plugins::DOT_URL));
    }
    view.update(cx, |root, cx| {
        root.settings.open = false;
        root.dispatch("sidebar.toggle").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    let rail_open = cx.debug_bounds("plugin-rail-dot").unwrap();
    assert!(rail_open.left() >= px(0.) && rail_open.right() <= px(720.));
    assert!(rail_open.top() >= px(0.) && rail_open.bottom() <= px(480.));
    cx.update(|_, app| app.open_url("https://example.invalid/test-reset"));
    cx.simulate_click(rail_open.center(), gpui::Modifiers {
        control: !cfg!(target_os = "macos"),
        platform: cfg!(target_os = "macos"),
        ..Default::default()
    });
    assert_eq!(cx.opened_url().as_deref(), Some(sidebar_plugins::DOT_URL));
    cx.simulate_click(rail_open.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        assert!(root.displaying_web_plugin());
        assert_eq!(root.plugins.selected.as_deref(), Some("dot"));
        assert_eq!(root.plugins.page_url_draft, custom_url);
    });
    view.update(cx, |root, cx| {
        root.dispatch("sidebar.toggle").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    let sidebar_open = cx.debug_bounds("plugin-open-dot-chatgpt").unwrap();
    assert!(sidebar_open.left() >= px(0.) && sidebar_open.right() <= px(720.));
    cx.update(|_, app| app.open_url("https://example.invalid/test-reset"));
    cx.simulate_click(sidebar_open.center(), gpui::Modifiers::default());
    assert_eq!(cx.opened_url().as_deref(), Some(sidebar_plugins::DOT_URL));
}

#[gpui::test]
fn webview_returns_focus_after_gpui_mouse_down_hide_and_composer_focus(cx: &mut gpui::TestAppContext) {
    use crate::webview::FocusReason;

    let (_home, view, cx) = setup_root(cx, Vec::new());
    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggle:muse").unwrap();
        root.dispatch("plugin.select:muse").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    assert!(view.read_with(cx, |root, _| root.plugins.webview.borrow().is_visible()));
    cx.simulate_mouse_down(gpui::point(px(5.), px(120.)), gpui::MouseButton::Middle, gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(view.read_with(cx, |root, _| {
        let host = root.plugins.webview.borrow();
        host.is_visible() && host.last_focus_reason() == Some(FocusReason::MouseDown)
    }));

    view.update(cx, |root, cx| {
        root.handle_key("ctrl-n").unwrap();
        assert_eq!(root.plugins.webview.borrow().pending_focus_reason(), Some(FocusReason::Hidden));
        cx.notify();
    });
    draw_webview_frame(cx);
    assert!(view.read_with(cx, |root, _| {
        let host = root.plugins.webview.borrow();
        root.new_thread.open && host.has_view("muse") && !host.is_visible()
            && host.last_focus_reason() == Some(FocusReason::Hidden)
    }));

    cx.update(|window, cx| {
        view.update(cx, |root, cx| {
            window.blur();
            root.sync_text_input(window, cx);
            root.ensure_focus(cx).focus(window);
            root.sync_text_input(window, cx);
            let host = root.plugins.webview.borrow();
            assert_eq!(host.pending_focus_reason(), Some(FocusReason::TextInput));
            assert_eq!(host.last_focus_reason(), Some(FocusReason::Hidden));
        });
    });
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |root, _| root.plugins.webview.borrow().last_focus_reason()),
        Some(FocusReason::TextInput));
}

#[gpui::test]
fn webview_applies_only_after_layout_and_reuses_the_view(cx: &mut gpui::TestAppContext) {
    let (_home, view, cx) = setup_root(cx, Vec::new());
    let draw = |cx: &mut gpui::VisualTestContext| {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    };
    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggle:muse").unwrap();
        root.dispatch("plugin.select:muse").unwrap();
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("plugin-webview-canvas").is_some());
    assert!(!view.read_with(cx, |root, _| root.plugins.webview.borrow().has_view("muse")));

    // A change before the posted task runs must cancel the queued show.
    view.update(cx, |root, cx| {
        root.dispatch("palette.open").unwrap();
        cx.notify();
    });
    cx.run_until_parked();
    assert!(!view.read_with(cx, |root, _| root.plugins.webview.borrow().has_view("muse")));

    cx.simulate_keystrokes("escape");
    draw_webview_frame(cx);
    let first_bounds = view.read_with(cx, |root, _| {
        root.plugins.webview.borrow().last_bounds("muse").unwrap()
    });
    view.update(cx, |root, cx| {
        root.select_plugin_with_url("muse", Some("https://muse.ai/board")).unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);

    cx.simulate_resize(gpui::size(px(1250.), px(950.)));
    draw(cx);
    assert_eq!(view.read_with(cx, |root, _| {
        root.plugins.webview.borrow().last_bounds("muse")
    }), Some(first_bounds));
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let webview = root.plugins.webview.borrow();
        assert!(webview.is_visible());
        assert_ne!(webview.last_bounds("muse"), Some(first_bounds));
    });

    // A replacement view would have lost the original page in its history.
    view.update(cx, |root, cx| {
        root.dispatch("plugin.back").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    assert_eq!(view.read_with(cx, |root, _| {
        root.plugins.webview.borrow().current_url("muse").map(str::to_owned)
    }).as_deref(), Some("https://muse.ai"));
}

#[gpui::test]
fn background_muse_title_shows_three_unread_and_opening_clears_it(cx: &mut gpui::TestAppContext) {
    let session = super::super::tests::session(
        "unread", "Unread", hisyocode_core::session::TurnStatus::Completed,
    );
    let key = ThreadKey::of(&session);
    let (_home, view, cx) = setup_root(cx, vec![session]);
    cx.update(|window, _| window.activate_window());
    view.update(cx, |root, cx| {
        root.refresh.frame.features.notify = false;
        root.dispatch("plugin.toggle:muse").unwrap();
        root.select_plugin("muse").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.update(cx, |root, cx| {
        root.select_key(&key);
        cx.notify();
    });
    draw_webview_frame(cx);
    view.update(cx, |root, cx| {
        root.plugins.webview.borrow().report_unread("muse",
            r#"{"type":"hisyocode.metadata","title":"(3) Muse","initial":true,"title_changed":false,"icon_changed":false}"#,
        );
        assert!(root.sync_web_unread(cx));
        assert_eq!(root.unread.web_count("muse"), 3);
        cx.notify();
    });
    draw_webview_frame(cx);
    assert!(cx.debug_bounds("unread-count-3").is_some());
    view.update(cx, |root, cx| {
        root.select_plugin("muse").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| assert_eq!(root.unread.web_count("muse"), 0));
}

#[gpui::test]
fn webview_reports_invalid_saved_url_and_recovers(cx: &mut gpui::TestAppContext) {
    let (_home, view, cx) = setup_root(cx, Vec::new());
    const LINK: &str = "https://example.com/docs";
    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggle:muse").unwrap();
        root.plugins.config.state_mut("muse").url = Some("https://[".into());
        root.dispatch("plugin.select:muse").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        let webview = root.plugins.webview.borrow();
        assert_eq!(webview.error("muse"), Some("URL が正しくありません"));
        assert!(!webview.has_view("muse"));
    });

    view.update(cx, |root, cx| root.insert_link_to_web_plugin("muse", LINK, None, cx));
    draw_webview_frame(cx);
    cx.update(|_, cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some(LINK)
        );
    });

    view.update(cx, |root, cx| {
        root.select_plugin_with_url("muse", Some("https://muse.ai")).unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        let webview = root.plugins.webview.borrow();
        assert!(webview.is_visible());
        assert!(webview.error("muse").is_none());
    });
}

#[gpui::test]
fn disconnected_plugins_stay_hidden_and_connected_appear_in_sidebar(
    cx: &mut gpui::TestAppContext,
) {
    let (_home, view, cx) = setup_root(cx, Vec::new());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("plugins-group").is_none());

    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggle:muse").unwrap();
        root.dispatch("plugin.toggle:grok-bot").unwrap();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("plugins-group").is_some());
    assert!(cx.debug_bounds("plugin-row-muse").is_some());
    assert!(cx.debug_bounds("plugin-row-grok-bot").is_some());
}

#[gpui::test]
fn sidebar_builtin_plugins_follow_default_order(cx: &mut gpui::TestAppContext) {
    let (_home, view, cx) = setup_root(cx, Vec::new());
    view.update(cx, |root, _| {
        for id in &sidebar_plugins::BUILTIN_PLUGIN_ORDER[..6] {
            root.plugins.config.state_mut(id).enabled = true;
        }
    });
    view.read_with(cx, |root, _| {
        let ids: Vec<_> = root
            .visible_sidebar_plugins()
            .iter()
            .map(|desc| desc.id.as_str())
            .collect();
        assert_eq!(ids, sidebar_plugins::BUILTIN_PLUGIN_ORDER[..6]);
    });
}

#[gpui::test]
fn sidebar_plugins_collapse_and_persist(cx: &mut gpui::TestAppContext) {
    let (home, view, cx) = setup_root(cx, Vec::new());
    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggle:muse").unwrap();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("plugin-row-muse").is_some());
    let expanded_h = cx.debug_bounds("plugins-group").unwrap().size.height;

    let toggle = cx.debug_bounds("plugins-group-toggle").unwrap().center();
    cx.simulate_click(toggle, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let collapsed_h = cx.debug_bounds("plugins-group").unwrap().size.height;
    assert!(collapsed_h < expanded_h);
    assert!(view.read_with(cx, |root, _| root.plugins.config.collapsed));
    assert!(sidebar_plugins::load_config(&home.0).collapsed);

    let toggle = cx.debug_bounds("plugins-group-toggle").unwrap().center();
    cx.simulate_click(toggle, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(cx.debug_bounds("plugins-group").unwrap().size.height, expanded_h);
    assert!(view.read_with(cx, |root, _| !root.plugins.config.collapsed));
    assert!(!sidebar_plugins::load_config(&home.0).collapsed);
}

#[gpui::test]
fn sidebar_plugins_hide_keeps_connections_and_can_restore(cx: &mut gpui::TestAppContext) {
    let (_home, view, cx) = setup_root(cx, Vec::new());
    view.update(cx, |root, cx| {
        root.workspaces.put(Workspace {
            id: 0,
            name: "Sample".into(),
            folder: "/tmp/sample".into(),
            ..Default::default()
        });
        root.dispatch("plugin.toggle:muse").unwrap();
        root.dispatch("plugin.toggle:grok-bot").unwrap();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let plugins_before = cx.debug_bounds("plugins-group").unwrap();
    let ws_before = cx.debug_bounds("workspace-heading").unwrap();
    assert!(plugins_before.top() < ws_before.top());

    let hide = cx.debug_bounds("plugins-hide").unwrap().center();
    cx.simulate_click(hide, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let ws_hidden = cx.debug_bounds("workspace-heading").unwrap();
    assert!(ws_hidden.top() < ws_before.top());
    assert!(view.read_with(cx, |root, _| {
        root.plugins.config.hidden
            && !root.has_visible_sidebar_plugins()
            && root.is_plugin_enabled("muse")
            && root.is_plugin_enabled("grok-bot")
    }));

    view.update(cx, |root, cx| {
        root.dispatch("plugins.toggleVisible").unwrap();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let plugins_after = cx.debug_bounds("plugins-group").unwrap();
    let ws_after = cx.debug_bounds("workspace-heading").unwrap();
    assert!(plugins_after.top() < ws_after.top());
    assert_eq!(ws_after.top(), ws_before.top());
    assert!(view.read_with(cx, |root, _| {
        !root.plugins.config.hidden && root.has_visible_sidebar_plugins()
    }));
}

#[gpui::test]
fn sidebar_plugins_switch_between_top_and_bottom(cx: &mut gpui::TestAppContext) {
    let (_home, view, cx) = setup_root(cx, Vec::new());
    view.update(cx, |root, cx| {
        root.workspaces.put(Workspace {
            id: 0,
            name: "Sample".into(),
            folder: "/tmp/sample".into(),
            ..Default::default()
        });
        root.dispatch("plugin.toggle:muse").unwrap();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    let plugins = cx.debug_bounds("plugins-group").unwrap();
    let workspace = cx.debug_bounds("workspace-heading").unwrap();
    assert!(plugins.top() < workspace.top());

    let move_btn = cx.debug_bounds("plugins-position-toggle").unwrap().center();
    cx.simulate_click(move_btn, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    let plugins = cx.debug_bounds("plugins-group").unwrap();
    let workspace = cx.debug_bounds("workspace-heading").unwrap();
    assert!(plugins.top() > workspace.top());

    let move_btn = cx.debug_bounds("plugins-position-toggle").unwrap().center();
    cx.simulate_click(move_btn, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    let plugins = cx.debug_bounds("plugins-group").unwrap();
    let workspace = cx.debug_bounds("workspace-heading").unwrap();
    assert!(plugins.top() < workspace.top());
}

#[gpui::test]
fn selecting_web_plugin_opens_page_and_selecting_thread_leaves_it(
    cx: &mut gpui::TestAppContext,
) {
    let session = crate::root::tests::session("s1", "thread one", TurnStatus::Completed);
    let key = ThreadKey::of(&session);
    let (_home, view, cx) = setup_root(cx, vec![session]);
    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggle:muse").unwrap();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    let row = cx.debug_bounds("plugin-row-muse").unwrap().center();
    cx.simulate_click(row, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("plugin-page-header").is_some());
    assert!(cx.debug_bounds("plugin-page-body").is_some());
    assert!(cx.debug_bounds("detail-header").is_none());
    assert!(view.read_with(cx, |root, _| root.displaying_web_plugin()));

    view.update(cx, |root, cx| {
        root.select_key(&key);
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("detail-header").is_some());
    assert!(view.read_with(cx, |root, _| {
        !root.displaying_web_plugin() && root.displayed_key() == Some(key.clone())
    }));
}

#[gpui::test]
fn muse_webview_reopens_with_file_tabs_and_after_context_menu(cx: &mut gpui::TestAppContext) {
    let session = crate::root::tests::session("s-muse", "thread one", TurnStatus::Completed);
    let key = ThreadKey::of(&session);
    let (home, view, cx) = setup_root(cx, vec![session]);
    let file = home.0.join("notes.txt");
    fs::write(&file, "notes").unwrap();
    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggle:muse").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);

    let click = |cx: &mut gpui::VisualTestContext, selector| {
        let position = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(position, gpui::Modifiers::default());
        draw_webview_frame(cx);
    };
    let assert_muse_visible = |cx: &mut gpui::VisualTestContext| {
        assert!(cx.debug_bounds("plugin-page-body").is_some());
        assert!(cx.debug_bounds("plugin-webview-canvas").is_some());
        view.read_with(cx, |root, _| {
            assert!(root.file_view().is_none(), "Muse still has a file selected");
            let webview = root.plugins.webview.borrow();
            assert_eq!(webview.active_id(), Some("muse"));
            assert!(webview.is_visible());
            let bounds = webview.last_bounds("muse").unwrap();
            assert!(bounds.width > 1.0 && bounds.height > 1.0);
        });
    };
    let select_thread = |cx: &mut gpui::VisualTestContext| {
        view.update(cx, |root, cx| {
            root.select_key(&key);
            cx.notify();
        });
        draw_webview_frame(cx);
    };
    let open_file = |cx: &mut gpui::VisualTestContext| {
        view.update(cx, |root, cx| {
            root.load_file_view(&file).unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        assert!(cx.debug_bounds("file-view").is_some());
        view.read_with(cx, |root, _| {
            assert_eq!(root.file_view().map(|open| &open.path), Some(&file));
            assert!(!root.plugins.webview.borrow().is_visible());
        });
    };

    click(cx, "plugin-row-muse");
    assert_muse_visible(cx);

    select_thread(cx);
    open_file(cx);
    click(cx, "plugin-row-muse");
    assert_muse_visible(cx);
    select_thread(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.file_view().map(|open| &open.path), Some(&file));
    });

    click(cx, "plugin-row-muse");
    open_file(cx);
    click(cx, "plugin-row-muse");
    assert_muse_visible(cx);
    assert!(cx.debug_bounds("file-tab-0").is_some());
    click(cx, "file-tab-0");
    assert!(view.read_with(cx, |root, _| !root.plugins.webview.borrow().is_visible()));
    click(cx, "conversation-tab");
    assert_muse_visible(cx);

    click(cx, "plugin-page-url");
    let url = cx.debug_bounds("plugin-page-url").unwrap().center();
    cx.simulate_mouse_down(url, gpui::MouseButton::Right, gpui::Modifiers::default());
    cx.simulate_mouse_up(url, gpui::MouseButton::Right, gpui::Modifiers::default());
    draw_webview_frame(cx);
    assert!(cx.debug_bounds("text-context-menu").is_some());
    assert!(cx.debug_bounds("plugin-page-body").is_some());
    view.read_with(cx, |root, _| {
        assert!(root.context_menu.is_some());
        assert!(!root.plugins.webview.borrow().is_visible());
    });

    cx.simulate_keystrokes("escape");
    draw_webview_frame(cx);
    assert!(view.read_with(cx, |root, _| root.context_menu.is_none()));
    assert_muse_visible(cx);
}

#[gpui::test]
fn sidebar_thread_copy_keeps_embedded_plugins_visible(cx: &mut gpui::TestAppContext) {
    let session = crate::root::tests::session("plugin-copy", "thread to copy", TurnStatus::Completed);
    let key = ThreadKey::of(&session);
    let (_home, view, cx) = setup_root(cx, vec![session]);
    view.update(cx, |root, cx| {
        root.sidebar.collapsed = false;
        root.fill.sidebar.width = 280;
        root.fill.prefs.right_panel.open = false;
        cx.notify();
    });
    for plugin in ["muse", "gemini"] {
        view.update(cx, |root, cx| {
            root.toggle_plugin_enabled(plugin).unwrap();
            root.select_plugin(plugin).unwrap();
            cx.notify();
        });
        draw_webview_frame(cx);
        let normal_bounds = view.read_with(cx, |root, _| {
            let webview = root.plugins.webview.borrow();
            assert_eq!(webview.active_id(), Some(plugin));
            assert!(webview.is_visible());
            webview.last_bounds(plugin).unwrap()
        });
        let position = cx.debug_bounds("thread-codex/plugin-copy").unwrap().center();
        cx.simulate_mouse_down(position, gpui::MouseButton::Right, gpui::Modifiers::default());
        cx.simulate_mouse_up(position, gpui::MouseButton::Right, gpui::Modifiers::default());
        draw_webview_frame(cx);
        let menu = cx.debug_bounds("sidebar-thread-menu").unwrap();
        assert!(normal_bounds.x >= f64::from(f32::from(menu.right())));
        assert!(view.read_with(cx, |root, _| root.plugins.webview.borrow().is_visible()));

        let copy = cx.debug_bounds("thread-menu-copy").unwrap().center();
        cx.simulate_mouse_move(copy, None, gpui::Modifiers::default());
        draw_webview_frame(cx);
        let submenu = cx.debug_bounds("thread-submenu").unwrap();
        view.read_with(cx, |root, _| {
            let webview = root.plugins.webview.borrow();
            assert!(webview.is_visible());
            assert!(webview.last_bounds(plugin).unwrap().x >= f64::from(f32::from(submenu.right())));
        });
        let reference = cx.debug_bounds("copy.ref").unwrap().center();
        cx.simulate_click(reference, gpui::Modifiers::default());
        draw_webview_frame(cx);
        view.read_with(cx, |root, _| {
            assert!(root.sidebar_context.is_none());
            assert_eq!(root.last_copied.as_ref(), Some(&key.0));
            let webview = root.plugins.webview.borrow();
            assert_eq!(webview.active_id(), Some(plugin));
            assert!(webview.is_visible());
            assert_eq!(webview.last_bounds(plugin), Some(normal_bounds));
        });
    }
}

#[gpui::test]
fn plugins_settings_page_renders_all_cards_and_adds_custom_plugin(
    cx: &mut gpui::TestAppContext,
) {
    let (_home, view, cx) = setup_root(cx, Vec::new());
    view.update(cx, |root, cx| {
        root.dispatch("settings.open").unwrap();
        root.settings.select_page(Page::Plugins);
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    for selector in [
        "settings-row-plugins-visibility",
        "settings-row-plugins-position",
        "settings-row-hermes",
        "settings-row-notion",
        "settings-row-plugin-muse",
        "settings-row-plugin-grok-bot",
        "settings-row-plugin-chatgpt",
        "settings-row-plugin-dot",
        "settings-row-plugin-claude",
        "settings-row-plugin-gemini",
        "settings-row-plugins-custom",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
    }

    view.update(cx, |root, cx| {
        root.plugins.custom_name = "My Docs".into();
        root.plugins.custom_url = "example.com/docs".into();
        root.dispatch("plugin.addCustom").unwrap();
        root.dispatch("settings.close").unwrap();
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("plugin-row-my-docs").is_some());
}

#[gpui::test]
fn web_plugin_browser_nav_bookmarks_and_visibility(cx: &mut gpui::TestAppContext) {
    let session = crate::root::tests::session("s-web", "thread one", TurnStatus::Completed);
    let key = ThreadKey::of(&session);
    let (_home, view, cx) = setup_root(cx, vec![session]);
    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggle:muse").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);

    let row = cx.debug_bounds("plugin-row-muse").unwrap().center();
    cx.simulate_click(row, gpui::Modifiers::default());
    draw_webview_frame(cx);

    for selector in [
        "plugin-page-header",
        "plugin-page-url",
        "plugin-webview-canvas",
        "plugin-nav-back",
        "plugin-nav-forward",
        "plugin-nav-reload",
        "plugin-nav-home",
        "plugin-bookmarks-toggle",
        "plugin-page-open",
        "plugin-page-settings",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
    }
    for old_selector in ["plugin-page-probe", "plugin-bookmark-add", "plugin-page-mcp"] {
        assert!(cx.debug_bounds(old_selector).is_none(), "unexpected {old_selector}");
    }

    view.read_with(cx, |root, _| {
        let wv = root.plugins.webview.borrow();
        assert_eq!(wv.active_id(), Some("muse"));
        assert!(wv.is_visible());
        assert!(wv.has_view("muse"));
        assert_eq!(wv.current_url("muse"), Some("https://muse.ai"));
        assert!(wv.data_dir().ends_with(".hisyocode/webview"));
        let bounds = wv.last_bounds("muse").expect("muse bounds");
        assert!(bounds.width > 0.0 && bounds.height > 0.0);
    });

    let url_box = cx.debug_bounds("plugin-page-url").unwrap().center();
    cx.simulate_click(url_box, gpui::Modifiers::default());
    draw_webview_frame(cx);
    #[cfg(target_os = "macos")]
    cx.simulate_keystrokes("cmd-a");
    #[cfg(not(target_os = "macos"))]
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("https://muse.ai/board/1");
    cx.simulate_keystrokes("enter");
    draw_webview_frame(cx);

    view.read_with(cx, |root, _| {
        let wv = root.plugins.webview.borrow();
        assert_eq!(wv.current_url("muse"), Some("https://muse.ai/board/1"));
    });

    view.update(cx, |root, cx| {
        root.dispatch("plugin.back").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.plugins.webview.borrow().current_url("muse"), Some("https://muse.ai"));
    });

    view.update(cx, |root, cx| {
        root.dispatch("plugin.forward").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(
            root.plugins.webview.borrow().current_url("muse"),
            Some("https://muse.ai/board/1")
        );
    });

    view.update(cx, |root, cx| {
        root.dispatch("plugin.reload").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(
            root.plugins.webview.borrow().current_url("muse"),
            Some("https://muse.ai/board/1")
        );
    });

    view.update(cx, |root, cx| {
        root.dispatch("plugin.home").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert_eq!(root.plugins.webview.borrow().current_url("muse"), Some("https://muse.ai"));
        assert!(root.plugins.webview.borrow().is_visible());
    });

    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggleBookmarks").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    assert!(cx.debug_bounds("plugin-bookmarks-popover").is_some());
    view.read_with(cx, |root, _| {
        assert!(root.plugins.bookmarks_open);
        assert!(!root.plugins.webview.borrow().is_visible());
    });

    view.update(cx, |root, cx| {
        root.select_plugin_with_url("muse", "https://muse.ai/saved".into())
            .unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.plugins.bookmarks_open);
        let wv = root.plugins.webview.borrow();
        assert!(wv.is_visible());
        assert_eq!(wv.current_url("muse"), Some("https://muse.ai/saved"));
    });

    view.update(cx, |root, cx| {
        root.dispatch("settings.open").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.plugins.webview.borrow().is_visible());
    });

    view.update(cx, |root, cx| {
        root.dispatch("settings.close").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert!(root.plugins.webview.borrow().is_visible());
    });

    view.update(cx, |root, cx| {
        root.dispatch("palette.open").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.plugins.webview.borrow().is_visible());
    });

    cx.simulate_keystrokes("escape");
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert!(root.plugins.webview.borrow().is_visible());
    });

    view.update(cx, |root, cx| {
        root.select_key(&key);
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert!(!root.plugins.webview.borrow().is_visible());
    });

    view.update(cx, |root, cx| {
        root.dispatch("plugin.select:muse").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        let wv = root.plugins.webview.borrow();
        assert!(wv.is_visible());
        assert_eq!(wv.current_url("muse"), Some("https://muse.ai/saved"));
    });
}

#[gpui::test]
fn pending_web_insert_is_copied_if_selection_changes(cx: &mut gpui::TestAppContext) {
    let (_home, view, cx) = setup_root(cx, Vec::new());
    const LINK: &str = "https://example.com/docs";
    view.update(cx, |root, cx| {
        root.dispatch("plugin.toggle:muse").unwrap();
        root.dispatch("plugin.select:muse").unwrap();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.update(cx, |root, cx| {
        root.insert_link_to_web_plugin("muse", LINK, None, cx);
        root.leave_plugin();
        cx.notify();
    });
    draw_webview_frame(cx);
    view.read_with(cx, |root, _| {
        assert!(root.plugins.webview.borrow().last_inserted("muse").is_none());
    });
    cx.update(|_, cx| {
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(LINK));
    });
}

#[gpui::test]
fn web_plugin_accepts_link_drag_drop_and_right_click_insert(cx: &mut gpui::TestAppContext) {
    use crate::root::right_panel::PanelTab;
    use gpui::{MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent};
    use hisyocode_core::session::TurnItem;

    let home = TmpHome::new("drop");
    let work_dir = home.0.clone();
    let mut session = crate::root::tests::session("s-drop", "drop test", TurnStatus::Completed);
    session.cwd = Some(work_dir);
    let mut detail = session.clone();
    detail.turns[0].items.push(TurnItem::AssistantMessage {
        text: "参考 [公式](https://example.com/docs)".into(),
    });

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session]);
        root.term_base = Some(home.0.clone());
        root.start_plugins(&home.0);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(880.)));
    let draw = |cx: &mut gpui::VisualTestContext| {
        draw_webview_frame(cx);
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    };

    view.update(cx, |root, cx| {
        root.list.select(0);
        root.list.set_detail(detail);
        root.seed_test_issue(
            "github.com/acme/demo",
            hisyocode_core::git::github::Issue {
                number: 42,
                title: "リンク挿入".into(),
                labels: Vec::new(),
                author: Some(hisyocode_core::git::github::User {
                    login: "alice".into(),
                }),
                updated_at: "2026-11-29T10:00:00Z".into(),
                url: "https://github.com/acme/demo/issues/42".into(),
                state: "OPEN".into(),
            },
            cx.background_executor().now(),
        );
        root.dispatch("plugin.toggle:muse").unwrap();
        cx.notify();
    });
    draw(cx);

    let row = cx.debug_bounds("plugin-row-muse").unwrap().center();
    cx.simulate_click(row, gpui::Modifiers::default());
    draw(cx);

    assert!(cx.debug_bounds("github-issue-42").is_some());
    view.read_with(cx, |root, _| {
        assert!(root.displaying_web_plugin());
        let wv = root.plugins.webview.borrow();
        assert!(wv.is_visible());
        assert!(wv.last_bounds("muse").is_some());
    });

    let drag_to_plugin = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let link_bounds = cx.debug_bounds(selector).expect(selector);
        let start = link_bounds.center();
        let mid = gpui::point(start.x - px(6.), start.y);
        let end = cx.debug_bounds("plugin-page-body").unwrap().center();
        cx.simulate_event(MouseDownEvent {
            position: start,
            button: MouseButton::Left,
            click_count: 1,
            ..Default::default()
        });
        cx.simulate_event(MouseMoveEvent {
            position: mid,
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        });
        draw(cx);
        let drag_active = cx.update(|_, app| app.has_active_drag());
        let (webview_visible, webview_active, webview_bounds) = view.read_with(cx, |root, _| {
            let webview = root.plugins.webview.borrow();
            (
                webview.is_visible(),
                webview.active_id().map(str::to_owned),
                webview.last_bounds("muse"),
            )
        });
        assert!(
            !webview_visible,
            "link drag did not hide webview: selector={selector}, bounds={link_bounds:?}, \
                 start={start:?}, mid={mid:?}, active_drag={drag_active}, \
                 webview_visible={webview_visible}, active_id={webview_active:?}, \
                 webview_bounds={webview_bounds:?}"
        );
        cx.simulate_event(MouseMoveEvent {
            position: end,
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        });
        draw(cx);
        cx.simulate_event(MouseUpEvent {
            position: end,
            button: MouseButton::Left,
            click_count: 1,
            ..Default::default()
        });
        draw(cx);
    };

    drag_to_plugin(cx, "github-issue-42");
    assert!(cx.debug_bounds("plugin-page-status").is_some());
    view.read_with(cx, |root, _| {
        assert!(root.displaying_web_plugin());
        let wv = root.plugins.webview.borrow();
        assert_eq!(
            wv.last_inserted("muse"),
            Some("https://github.com/acme/demo/issues/42")
        );
        assert!(wv.last_drop_pos("muse").is_some());
        assert_eq!(root.fill.status.as_deref(), Some("Muse の入力欄に追加しました"));
    });

    let issue_bounds = cx.debug_bounds("github-issue-42").unwrap();
    let issue_pos = issue_bounds.center();
    let menu_open_before = view.read_with(cx, |root, _| root.context_menu.is_some());
    cx.simulate_event(MouseDownEvent {
        position: issue_pos,
        button: MouseButton::Right,
        click_count: 1,
        ..Default::default()
    });
    cx.simulate_event(MouseUpEvent {
        position: issue_pos,
        button: MouseButton::Right,
        click_count: 1,
        ..Default::default()
    });
    draw(cx);

    let menu_bounds = cx.debug_bounds("text-context-menu");
    let (menu_open_after, webview_visible) = view.read_with(cx, |root, _| {
        (root.context_menu.is_some(), root.plugins.webview.borrow().is_visible())
    });
    assert!(
        menu_bounds.is_some(),
        "right-click context menu missing: issue_bounds={issue_bounds:?}, \
             issue_pos={issue_pos:?}, menu_open_before={menu_open_before}, \
             menu_open_after={menu_open_after}, webview_visible={webview_visible}"
    );
    view.read_with(cx, |root, _| {
        assert!(!root.plugins.webview.borrow().is_visible());
    });

    let insert_btn = cx.debug_bounds("link-menu-insert").unwrap().center();
    cx.simulate_click(insert_btn, gpui::Modifiers::default());
    draw(cx);

    view.read_with(cx, |root, _| {
        assert!(root.displaying_web_plugin());
        assert!(root.context_menu.is_none());
        let wv = root.plugins.webview.borrow();
        assert!(wv.is_visible());
        assert_eq!(
            wv.last_inserted("muse"),
            Some("https://github.com/acme/demo/issues/42")
        );
        assert!(wv.last_drop_pos("muse").is_none());
        assert_eq!(root.fill.status.as_deref(), Some("Muse の入力欄に追加しました"));
    });

    view.update(cx, |root, cx| {
        root.show_panel_tab(PanelTab::Browser);
        cx.notify();
    });
    draw(cx);
    assert!(cx.debug_bounds("browser-thread-url-0").is_some());

    drag_to_plugin(cx, "browser-thread-url-0");
    view.read_with(cx, |root, _| {
        assert_eq!(
            root.plugins.webview.borrow().last_inserted("muse"),
            Some("https://example.com/docs")
        );
    });

    view.update(cx, |root, _| {
        root.plugins.webview.borrow_mut().set_stub_no_input("muse", true);
    });
    drag_to_plugin(cx, "browser-thread-url-0");
    view.read_with(cx, |root, _| {
        assert_eq!(
            root.fill.status.as_deref(),
            Some("入力欄が見つからないためコピーしました")
        );
    });
    cx.update(|_, cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some("https://example.com/docs")
        );
    });
}
