use super::*;

#[test]
fn storage_cleanup_shows_a_confirmation_and_preserves_user_files() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join(".hisyocode");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("list-cache.json"), "cache").unwrap();
    std::fs::write(data.join("config.json"), "user setting").unwrap();
    let plan = hisyocode_core::storage::cleanup_plan(home.path(), hisyocode_core::storage::now_ms());
    assert!(plan.items.iter().any(|item| item.label.ends_with("list-cache.json")));
    assert!(!plan.items.iter().any(|item| item.label.ends_with("config.json")));

    let mut root = RootView::with_sessions(Vec::new());
    root.term_base = Some(home.path().to_owned());
    let plan = Arc::new(plan);
    root.request_storage_cleanup(plan.clone());
    let pending = root.pending_confirm.as_ref().unwrap();
    assert_eq!(pending.command, "storage.cleanup");
    assert!(pending.title.contains("この PC"));
    assert!(pending.detail.contains("list-cache.json"));
    assert!(pending.detail.contains("合計"));
    assert!(data.join("list-cache.json").exists());
    root.dispatch("palette.close").unwrap();
    assert!(root.pending_storage_plan.is_none());
    assert!(data.join("list-cache.json").exists());

    root.request_storage_cleanup(plan);
    root.confirm_pending().unwrap();
    assert!(!data.join("list-cache.json").exists());
    assert_eq!(std::fs::read_to_string(data.join("config.json")).unwrap(), "user setting");
    assert_eq!(root.storage_freed, Some(5));
}

#[gpui::test]
fn settings_scroll_reaches_the_end_on_wide_window(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("settings-scroll", "設定", TurnStatus::Completed)]);
        root.settings.open = true;
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_resize(size(px(1280.), px(520.)));
    draw(cx);
    let baseline_max = view.read_with(cx, |root, _| root.settings.scroll().max_offset().height);
    assert!(baseline_max > px(0.));

    cx.simulate_resize(size(px(3440.), px(520.)));
    draw(cx);
    view.update(cx, |root, cx| {
        root.settings.scroll().scroll_to_bottom();
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        let max = root.settings.scroll().max_offset().height;
        assert_eq!(max, baseline_max);
        assert_eq!(root.settings.scroll().offset().y, -max);
    });
}

#[gpui::test]
fn project_settings_only_show_content_for_the_selected_folder(cx: &mut gpui::TestAppContext) {
    use crate::settings::Page;
    let home = hisyocode_core::sys::home_dir();
    let project = home.join("project-settings-qa");
    std::fs::create_dir_all(&project).unwrap();
    hisyocode_core::project::project_actions::add(&project, "確認", "echo", vec![]).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.dispatch("settings.open").unwrap();
        root.settings.select_page(Page::Project);
        root
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("settings-scroll").is_some());
    assert!(cx.debug_bounds("settings-project-empty").is_some());
    assert!(cx.debug_bounds("settings-row-project-actions").is_none());
    assert!(cx.debug_bounds("settings-row-repository").is_none());
    assert!(cx.debug_bounds("settings-row-issues").is_none());
    view.update(cx, |root, cx| {
        root.open_new_thread().unwrap();
        root.set_fresh_folder(project.display().to_string());
        root.settings.open = true;
        root.last_issues = Some((project.clone(), "完了".into()));
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert_eq!(view.read_with(cx, |root, _| root.settings_cwd().map(std::path::Path::to_path_buf)),
        Some(project.clone()));
    assert!(cx.debug_bounds("settings-row-project-actions").is_some());
    assert!(cx.debug_bounds("settings-row-repository").is_some());
    assert!(cx.debug_bounds("settings-row-issues").is_some());
    assert!(cx.debug_bounds("settings-row-version").is_none());
    view.update(cx, |root, cx| {
        root.set_fresh_folder(home.display().to_string());
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    view.update(cx, |root, cx| {
        root.settings.select_page(Page::About);
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    for row in ["settings-row-version", "settings-row-log-path", "settings-row-diagnostics.export"] {
        assert!(cx.debug_bounds(row).is_some());
    }
    std::fs::remove_dir_all(project).unwrap();
}

#[gpui::test]
fn new_header_and_settings_buttons_open_their_own_inputs(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![session("g2", "検索対象", TurnStatus::Completed)]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let search = cx.debug_bounds("find.open").unwrap();
    cx.simulate_click(search.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        assert!(root.find.open);
        assert_eq!(root.focus, Focus::Find);
        assert!(!root.palette.open);
    });

    view.update(cx, |root, cx| {
        root.dispatch("settings.open").unwrap();
        root.settings.select_page(crate::settings::Page::Connection);
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    let trigger = cx.debug_bounds("settings-peer-menu").unwrap();
    cx.simulate_click(trigger.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    let link = cx.debug_bounds("remote.link").unwrap();
    cx.simulate_click(link.center(), gpui::Modifiers::default());
    view.update(cx, |root, _| {
        assert_eq!(root.palette.argument.map(|(id, _)| id), Some("remote.link"));
        root.type_text("invalid-address");
        assert!(root.dispatch("confirm").is_err());
        assert!(root.palette.open);
        assert_eq!(root.palette.query, "invalid-address");
    });
}

#[test]
fn usage_palette_settings_and_escape_preserve_the_fresh_draft() {
    let mut root = RootView::with_sessions(vec![session("s", "one", TurnStatus::Completed)]);
    root.dispatch("thread.new").unwrap();
    root.type_text("draft");
    root.dispatch("palette.open").unwrap();
    root.type_text("usage.open");
    complete_palette_fixture(&mut root);
    root.handle_key("enter").unwrap();
    assert!(root.usage_page.open && root.new_thread.open);
    assert!(root.input_target().is_none());

    root.handle_key("ctrl-,").unwrap();
    assert!(root.settings.open);
    root.handle_key("escape").unwrap();
    assert!(!root.settings.open && root.usage_page.open);
    root.handle_key("escape").unwrap();
    assert!(!root.usage_page.open && root.new_thread.open);
    assert_eq!(root.focus, Focus::Composer);

    root.dispatch("usage.open").unwrap();
    let key = ThreadKey::of(&root.list.sessions[0]);
    root.select_key(&key);
    assert!(!root.usage_page.open && !root.new_thread.open);
    assert_eq!(root.selected_key(), Some(key));
}

#[test]
fn palette_asks_for_the_link_url_before_connecting() {
    let mut root = RootView::with_sessions(vec![]);
    root.dispatch("palette.open").unwrap();
    root.type_text("remote.link");
    complete_palette_fixture(&mut root);
    root.handle_key("enter").unwrap();
    assert_eq!(root.palette.argument.map(|(id, _)| id), Some("remote.link"));
    assert!(root.palette.query.is_empty());
    root.handle_key("enter").unwrap();
    assert!(root.palette.open);
    assert!(!root.remote_busy);
    root.handle_key("escape").unwrap();
    assert!(!root.palette.open);
    assert!(root.palette.argument.is_none());
}

#[gpui::test]
fn language_switch_updates_visible_surfaces_and_survives_reopening(cx: &mut gpui::TestAppContext) {
    use crate::theme::hover_test::Labels;
    use hisyocode_core::ui_prefs;

    let home = tempfile::tempdir().unwrap();
    let clock = cx.executor();
    cx.update(crate::app_menu::install);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_startup(
            vec![session("language", "会話タイトル", TurnStatus::Completed)],
            crate::fill::FillState::load_from(home.path()),
            Settings::new(),
        );
        root.settings.provider_status_loaded = true;
        root.start_state_writer(home.path().to_owned());
        root.list.select(0);
        root.dispatch("settings.open").unwrap();
        root
    });
    cx.simulate_resize(size(px(1200.), px(960.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let track = |cx: &mut gpui::VisualTestContext, labels: &[&'static str]| {
        cx.update(|_, app| app.set_global(Labels(labels.iter()
            .map(|label| (SharedString::from(*label), None)).collect())));
    };
    let painted = |cx: &mut gpui::VisualTestContext, label: &str| {
        cx.update(|_, app| app.global::<Labels>().0.get(label).is_some_and(Option::is_some))
    };

    track(cx, &["一般", "言語"]);
    draw(cx);
    assert!(painted(cx, "一般"));
    assert!(painted(cx, "言語"));
    track(cx, &["General", "Language", "Text size"]);
    let english = cx.debug_bounds("settings-language-en").unwrap().center();
    cx.simulate_click(english, gpui::Modifiers::default());
    draw(cx);
    for label in ["General", "Language", "Text size"] {
        assert!(painted(cx, label), "{label}");
    }
    cx.update(|_, app| assert_eq!(crate::app_menu::applied_language(app), UiLanguage::En));
    view.read_with(cx, |root, _| {
        assert_eq!(root.fill.prefs.language, UiLanguage::En);
        assert_eq!(root.fill.status.as_deref(), Some("Display language set to English."));
    });

    let search = cx.debug_bounds("settings-search").unwrap().center();
    cx.simulate_click(search, gpui::Modifiers::default());
    cx.simulate_input("Conversation width");
    draw(cx);
    assert!(cx.debug_bounds("settings-result-chat-width").is_some());

    let close = cx.debug_bounds("settings-close").unwrap().center();
    cx.simulate_click(close, gpui::Modifiers::default());
    draw(cx);
    track(cx, &["Rename thread"]);
    let menu = cx.debug_bounds("thread-actions").unwrap().center();
    cx.simulate_click(menu, gpui::Modifiers::default());
    draw(cx);
    assert!(painted(cx, "Rename thread"));

    track(cx, &["Rename thread"]);
    cx.simulate_keystrokes("ctrl-k");
    cx.simulate_input("Rename thread");
    draw(cx);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(80));
    cx.run_until_parked();
    draw(cx);
    assert!(painted(cx, "Rename thread"));
    view.read_with(cx, |root, _| {
        let item = root.palette.selected_item().unwrap();
        assert_eq!(item.id, "thread.rename");
        assert_eq!(item.label, "Rename thread");
    });

    track(cx, &["Select a conversation"]);
    view.update(cx, |root, cx| {
        root.palette.close();
        root.list.selected = None;
        assert_eq!(root.dispatch("thread.copyRef"), Err("未選択".into()));
        assert_eq!(root.fill.announcement.as_deref(), Some("Error: Select a conversation"));
        root.list.select(0);
        drop(root.state_writer.take());
        cx.notify();
    });
    draw(cx);
    assert!(painted(cx, "Select a conversation"));

    let fill = crate::fill::FillState::load_from(home.path());
    assert_eq!(fill.prefs.language, UiLanguage::En);
    track(cx, &["General", "Language"]);
    cx.update(|_, app| crate::app_menu::apply_language(UiLanguage::Ja, app));
    let (view, cx) = cx.cx.add_window_view(|_, _| {
        let mut root = RootView::with_startup(Vec::new(), fill, Settings::new());
        root.settings.provider_status_loaded = true;
        root.start_state_writer(home.path().to_owned());
        root.dispatch("settings.open").unwrap();
        root
    });
    cx.simulate_resize(size(px(1200.), px(960.)));
    draw(cx);
    assert!(painted(cx, "General"));
    assert!(painted(cx, "Language"));
    cx.update(|_, app| assert_eq!(crate::app_menu::applied_language(app), UiLanguage::En));

    cx.simulate_keystrokes("ctrl-k");
    cx.simulate_input("Set display language to Japanese");
    draw(cx);
    cx.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(80));
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    draw(cx);
    view.update(cx, |root, _| {
        assert_eq!(root.fill.prefs.language, UiLanguage::Ja);
        assert_eq!(root.fill.status.as_deref(), Some("表示言語を日本語にしました"));
        drop(root.state_writer.take());
    });
    assert_eq!(ui_prefs::load(home.path()).language, UiLanguage::Ja);
}

#[gpui::test]
fn settings_navigation_and_search_preserve_the_previous_view(cx: &mut gpui::TestAppContext) {
    use crate::settings::Page;

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.settings.provider_status_loaded = true;
        root.focus = Focus::List;
        root.dispatch("settings.open").unwrap();
        root
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("settings-panel").is_some());
    assert!(cx.debug_bounds("settings-row-theme").is_some());
    assert!(cx.debug_bounds("settings-row-history").is_none());
    view.update(cx, |root, cx| {
        root.handle_key("down").unwrap();
        assert_eq!(root.settings.page(), Page::Project);
        root.handle_key("down").unwrap();
        assert_eq!(root.settings.page(), Page::Keys);
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("settings-row-keys.list").is_some());
    let nav_focus = view.read_with(cx, |root, _| root.focus_handle.clone().unwrap());
    cx.simulate_keystrokes("tab");
    cx.update(|window, _| assert!(!nav_focus.is_focused(window)));
    cx.simulate_keystrokes("shift-tab");
    cx.update(|window, _| assert!(nav_focus.is_focused(window)));
    let search = cx.debug_bounds("settings-search").unwrap();
    cx.simulate_click(search.center(), gpui::Modifiers::default());
    view.update(cx, |root, cx| {
        root.type_text("ログの場所");
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("settings-result-log-path").is_some());
    view.update(cx, |root, cx| {
        root.handle_key("enter").unwrap();
        assert_eq!(root.settings.page(), Page::About);
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("settings-row-log-path").is_some());
    let close = cx.debug_bounds("settings-close").unwrap();
    cx.simulate_click(close.center(), gpui::Modifiers::default());
    view.update(cx, |root, cx| {
        assert!(!root.settings.open);
        assert_eq!(root.focus, Focus::List);
        root.dispatch("settings.open").unwrap();
        assert_eq!(root.settings.page(), Page::About);
        root.handle_key("escape").unwrap();
        assert_eq!(root.focus, Focus::List);
        cx.notify();
    });
}

#[gpui::test]
fn settings_color_theme_switches_and_persists_isolated(
    cx: &mut gpui::TestAppContext,
) {
    struct ResetTheme;
    impl Drop for ResetTheme {
        fn drop(&mut self) {
            Theme::set_preset(ThemePreset::Default);
            Theme::set_light(false);
        }
    }
    let _reset = ResetTheme;

    let dir = std::env::temp_dir().join(format!(
        "hisyocode-theme-ui-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let pairing = dir.join("pairing");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.settings = crate::settings::Settings::with_pairing_file(pairing);
        root.settings.provider_status_loaded = true;
        root.dispatch("settings.open").unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());

    let claude_btn = cx.debug_bounds("settings-color-theme-claude").unwrap();
    cx.simulate_click(claude_btn.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    view.read_with(cx, |root, _| {
        assert_eq!(root.settings.theme_preset, ThemePreset::Claude);
        assert_eq!(Theme::current(), ThemePreset::Claude.theme(false));
    });
    assert_eq!(
        std::fs::read_to_string(dir.join("ui-theme")).unwrap(),
        "dark:claude"
    );

    let agy_btn = cx.debug_bounds("settings-color-theme-antigravity").unwrap();
    cx.simulate_click(agy_btn.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    view.read_with(cx, |root, _| {
        assert_eq!(root.settings.theme_preset, ThemePreset::Antigravity);
        assert_eq!(Theme::current(), ThemePreset::Antigravity.theme(false));
    });

    view.update(cx, |root, cx| {
        root.dispatch("settings.colorTheme.codex").unwrap();
        root.dispatch("settings.toggleTheme").unwrap();
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    view.read_with(cx, |root, _| {
        assert_eq!(root.settings.theme_preset, ThemePreset::Codex);
        assert!(root.settings.light);
        assert_eq!(Theme::current(), ThemePreset::Codex.theme(true));
    });
    assert_eq!(
        std::fs::read_to_string(dir.join("ui-theme")).unwrap(),
        "light:codex"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
