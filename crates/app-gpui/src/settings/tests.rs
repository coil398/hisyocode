use super::*;

mod server;

#[test]
fn phone_notification_settings_language() {
    use phone_auth::NoticeKind;
    for (kind, label) in NoticeKind::ALL.into_iter().zip([
        "Completion notifications", "Failure notifications", "Pending approval notifications",
    ]) {
        assert_eq!(phone_notification_labels(UiLanguage::En, kind, true), (label, "On"));
        assert_eq!(phone_notification_labels(UiLanguage::En, kind, false), (label, "Off"));
        assert_eq!(phone_notification_labels(UiLanguage::Ja, kind, true), (kind.label(), "オン"));
    }
    assert_eq!(phone_notification_registration_label(UiLanguage::En, true), "Notifications registered");
    assert_eq!(phone_notification_registration_label(UiLanguage::En, false), "Notifications not registered");
}

#[test]
fn project_panel_data_loads_worktree_includes_and_action_timing() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join(".worktreeinclude"), ".env\n").unwrap();
    std::fs::write(repo.path().join(".hisyocode-actions.json"), "").unwrap();
    let action = hisyocode_core::project::project_actions::add(repo.path(), "準備", "true", vec![]).unwrap();
    hisyocode_core::project::project_actions::set_when(repo.path(), &action.id, Some("worktree")).unwrap();
    let data = PanelData::load(&repo.path().join("home"), PanelRequest {
        generation: 1, page: Page::Project, cwd: Some(repo.path().to_owned()),
        action_project: Some(hisyocode_core::terminal::ProjectDirectory::new(repo.path(), hisyocode_core::agent::location::Location::Native).unwrap()),
        repo_config_cwd: Some(repo.path().to_owned()), share_url: None, data_revision: (0, 0, 0),
    }, Arc::new(ModelPrefs::default()), String::new(), None, None, Vec::new());
    assert_eq!(data.worktree_includes, [".env"]);
    assert!(data.worktree_include_exists);
    assert_eq!(data.project_actions[0].when.as_deref(), Some("worktree"));
}

#[gpui::test]
fn settings_page_centers_column_and_aligns_title_error_banner_and_body(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.settings.open = true;
        root.settings.select_page(Page::Connection);
        root.last_error = Some("bind failed".into());
        root
    });
    cx.simulate_resize(gpui::size(px(1400.), px(900.)));
    cx.update(|window, cx| window.draw(cx).clear());

    let title = cx.debug_bounds("settings-page-title").unwrap();
    let banner = cx.debug_bounds("settings-error-banner").unwrap();
    let body = cx.debug_bounds("settings-row-listen-scope").unwrap();
    let text = cx.debug_bounds("settings-error-text").unwrap();
    let details = cx.debug_bounds("settings-error-details").unwrap();
    let close = cx.debug_bounds("settings-error-close").unwrap();

    for bounds in [banner, body] {
        assert!((f32::from(bounds.left()) - f32::from(title.left())).abs() <= 1.);
    }
    assert!((f32::from(banner.size.width) - f32::from(theme::WIDE_W)).abs() <= 1.);
    assert!((f32::from(banner.size.width) - f32::from(body.size.width)).abs() <= 1.);
    let region_center = (1400. + f32::from(theme::SETTINGS_NAV_W)) / 2.;
    let scroll = cx.debug_bounds("settings-scroll").unwrap();
    assert!((f32::from(scroll.center().x) - region_center).abs() <= 1.);
    assert!((f32::from(body.center().x) - region_center).abs() <= 2.);
    assert!(close.right() <= banner.right());
    assert!(f32::from(text.left() - banner.left()) <= 40.);
    assert!(details.right() <= close.left());
    assert!(f32::from(close.left() - details.right()) <= 16.);
}

#[gpui::test]
fn commandcode_backend_is_visible_and_selectable_at_narrow_width(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.settings.open = true;
        root.settings.select_page(Page::Providers);
        root.settings.provider_status_loaded = true;
        root.set_worktree_test_home(home.path());
        root
    });
    cx.simulate_resize(gpui::size(px(900.), px(1200.)));
    cx.update(|window, cx| window.draw(cx).clear());
    view.update(cx, |root, cx| {
        root.settings.scroll().scroll_to_bottom();
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let content = cx.debug_bounds("settings-scroll").unwrap();
    for selector in ["deepseek-backend-deepseek", "deepseek-backend-deepinfra", "deepseek-backend-opencode-go", "deepseek-backend-commandcode", "deepseek-backend-fireworks-nexus", "deepseek-backend-custom"] {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}"));
        assert!(bounds.size.width > px(0.));
        assert!(bounds.left() >= content.left() && bounds.right() <= content.right(), "{selector} outside settings width: {bounds:?}");
    }
    let button = cx.debug_bounds("deepseek-backend-commandcode").unwrap();
    cx.simulate_click(button.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    assert_eq!(view.read_with(cx, |root, _| root.settings.deepseek_edit_id().to_owned()), "commandcode");
    let nexus = cx.debug_bounds("deepseek-backend-fireworks-nexus").unwrap();
    cx.simulate_click(nexus.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    view.update(cx, |root, cx| {
        root.settings.scroll().scroll_to_bottom();
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    let ultra = "accounts/fireworks/routers/deepseek-v4p1-flash-1017-ultrafast";
    for selector in ["deepseek-model-deepseek-flash-latest", "deepseek-model-auto", "deepseek-model-accounts/fireworks/routers/deepseek-v4p1-flash-1017-ultrafast"] {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}"));
        assert!(bounds.size.width > px(0.), "{selector}");
        assert!(bounds.left() >= content.left() && bounds.right() <= content.right(), "{selector} outside settings width: {bounds:?}");
    }
    let auto_btn = cx.debug_bounds("deepseek-model-auto").unwrap();
    cx.simulate_click(auto_btn.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    assert_eq!(deepseek_config::load(home.path()).unwrap().backends["fireworks-nexus"].default_model, "auto");
    struct EnvGuard(&'static str);
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(self.0);
        }
    }
    const ENV_KEY: &str = "HISYOCODE_TEST_NEXUS_UI_KEY";
    std::env::set_var(ENV_KEY, "fixture-nexus-env-key");
    let _guard = EnvGuard(ENV_KEY);
    let mut env_cfg = deepseek_config::load(home.path()).unwrap();
    env_cfg.active_backend = "deepseek".into();
    env_cfg.backends.get_mut("fireworks-nexus").unwrap().api_key.clear();
    env_cfg.backends.get_mut("fireworks-nexus").unwrap().api_key_env = ENV_KEY.into();
    deepseek_config::save(home.path(), &env_cfg).unwrap();
    view.update(cx, |root, cx| {
        root.dispatch("deepseek.default:deepseek-flash-latest").unwrap();
        root.activate_command("deepseek.setPrice").unwrap();
        root.palette.edit_query("1.5, 5.0".into());
        root.dispatch("confirm").unwrap();
        let cfg = &root.settings.deepseek_config;
        assert_eq!(cfg.backends["fireworks-nexus"].model_prices[ultra], deepseek_config::ApiPrice { input: 1.2, output: 4.8, cached_input: None });
        assert_eq!(cfg.backends["fireworks-nexus"].model_prices["deepseek-flash-latest"], deepseek_config::ApiPrice { input: 1.5, output: 5.0, cached_input: None });
        assert_eq!(root.settings.deepseek_key_status.get("fireworks-nexus"), Some(&ApiKeyStatus::Environment(ENV_KEY.into())));
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("deepseek.move:down:fireworks-nexus").is_some());
    view.update(cx, |root, _| {
        root.dispatch("deepseek.move:down:fireworks-nexus").unwrap();
    });
    let moved = deepseek_config::load(home.path()).unwrap();
    assert_eq!(moved.priority, vec!["deepseek".to_owned(), "fireworks-nexus".to_owned()]);
}

#[gpui::test]
fn deepseek_api_settings_keep_editing_default_and_routing_separate(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.set_worktree_test_home(home.path());
        root
    });
    let (first, second) = view.update(cx, |root, _| {
        let mut add = |name: &str, price: &str| {
            for (command, value) in [
                ("deepseek.add", name),
                ("deepseek.setBaseUrl", "https://example.test/v1"),
                ("deepseek.setApiKey", "fixture-api-key"),
                ("deepseek.setPrice", price),
            ] {
                root.activate_command(command).unwrap();
                root.palette.edit_query(value.into());
                if command == "deepseek.setApiKey" {
                    assert!(root.palette.secret_argument());
                    assert_eq!(root.palette.selected_item().unwrap().id, command);
                }
                root.dispatch("confirm").unwrap();
            }
            root.settings.deepseek_edit_id().to_owned()
        };
        let first = add("API A", "1, 3");
        let second = add("API B", "2, 3");
        assert_eq!(root.settings.deepseek_config.ordered_backends()[0], first);
        root.dispatch(&format!("deepseek.move:up:{second}")).unwrap();
        assert_eq!(root.settings.deepseek_config.ordered_backends()[0], second);
        root.dispatch("deepseek.toggleRouting").unwrap();
        let saved = deepseek_config::load(home.path()).unwrap();
        assert!(!saved.routing_enabled);
        assert_eq!(saved.priority[0], second);
        root.dispatch("deepseek.toggleRouting").unwrap();
        assert!(root.settings.deepseek_config.routing_enabled);
        root.dispatch("deepseek.autoOrder").unwrap();
        (first, second)
    });
    let config = deepseek_config::load(home.path()).unwrap();
    assert_eq!(config.active_backend, "deepseek");
    assert_eq!(config.ordered_backends()[0], first);
    assert_eq!(config.backend_name(&second), "API B");
    assert_eq!(config.backends[&second].api_key, "fixture-api-key");
}

#[gpui::test]
fn settings_search_clear_button_clears_query(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.dispatch("settings.open").unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(980.), px(760.)));
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("settings-search-clear").is_none());
    view.update(cx, |root, cx| {
        root.settings.set_query("network".into());
        root.settings.search_focused = true;
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("settings-search-clear").is_some());
    let bounds = cx.debug_bounds("settings-search-clear").unwrap();
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(view.read_with(cx, |root, _| root.settings.query.is_empty()));
    assert!(view.read_with(cx, |root, _| root.settings.search_focused));
}

#[gpui::test]
fn switch_moves_its_knob_and_can_be_activated_with_space(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.dispatch("settings.open").unwrap();
        root.settings.select_page(Page::General);
        root
    });
    cx.simulate_resize(gpui::size(px(980.), px(1200.)));
    let id = "workspace.toggleGrouping";
    let knob = "workspace.toggleGrouping-knob";
    cx.update(|window, cx| window.draw(cx).clear());
    let track = cx.debug_bounds(id).unwrap();
    assert!(cx.debug_bounds("settings-scroll").unwrap().contains(&track.center()));
    assert!(cx.debug_bounds(knob).unwrap().center().x < track.center().x);
    cx.simulate_click(track.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(view.read_with(cx, |root, _| root.workspace_grouped()));
    assert!(cx.debug_bounds(knob).unwrap().center().x > track.center().x);
    cx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("space").unwrap() });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(!view.read_with(cx, |root, _| root.workspace_grouped()));
    assert!(cx.debug_bounds(knob).unwrap().center().x < track.center().x);
}

#[gpui::test]
fn model_groups_start_collapsed_and_filter_only_the_open_group(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::{agent::location::Location, providers::model_catalog::{Model, ModelList, ModelState}};
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.settings.open = true;
        root.settings.select_page(Page::Providers);
        root.settings.provider_status_loaded = true;
        root.models.entries = [Location::Native, Location::Wsl { distro: "Ubuntu".into() }]
            .into_iter().map(|location| ModelList {
                provider: "Codex".into(),
                location,
                state: ModelState::Ready,
                failure: None,
                fetched_at_ms: None,
                models: (0..21).map(|index| Model {
                    id: format!("model-{index}"),
                    name: format!("Model {index}"),
                    resolved_id: None,
                    is_default: index == 0,
                    efforts: vec![],
                    default_effort: None,
                    ..Model::default()
                }).collect(),
            }).collect();
        root
    });
    cx.simulate_resize(gpui::size(px(980.), px(760.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let group = "model-group-codex-この PC";
    let filter = "model-group-codex-この PC-filter";
    let model = "model-group-codex-この PC-model-20";
    let list = "settings-row-model-visibility";
    let collapsed = cx.debug_bounds(list).unwrap().size.height;
    assert!(cx.debug_bounds("model-group-codex-WSL2 Ubuntu").is_some());
    assert!(cx.debug_bounds(filter).is_none());
    assert!(cx.debug_bounds(model).is_none());
    let click = cx.debug_bounds(group).unwrap().center();
    cx.simulate_click(click, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("model-group-codex-この PC-true").is_some());
    assert!(cx.debug_bounds("model-group-codex-この PC-false").is_some());
    let expanded = cx.debug_bounds(list).unwrap().size.height;
    assert!(expanded > collapsed);
    let click = cx.debug_bounds(filter).unwrap().center();
    cx.simulate_click(click, gpui::Modifiers::default());
    view.update(cx, |root, cx| { root.type_text("model-20"); cx.notify(); });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds(model).is_some());
    assert_eq!(view.read_with(cx, |root, _| root.settings.filter_text().to_owned()), "model-20");
    assert!(cx.debug_bounds(list).unwrap().size.height < expanded);
    assert!(cx.debug_bounds("model-group-codex-WSL2 Ubuntu-model-20").is_none());
    let click = cx.debug_bounds(group).unwrap().center();
    cx.simulate_click(click, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    assert_eq!(cx.debug_bounds(list).unwrap().size.height, collapsed);
}

#[gpui::test]
fn keys_are_visible_and_actions_belong_to_the_selected_shortcut(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.settings.open = true;
        root.settings.select_page(Page::Keys);
        root
    });
    cx.simulate_resize(gpui::size(px(1100.), px(800.)));
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    let home = hisyocode_core::sys::home_dir();
    let first_thread_command = crate::keys::display_groups(&home)["スレッド"][0].command.clone().unwrap();
    let when_trigger = cx.debug_bounds("settings-key-スレッド-0-when").unwrap().center();
    cx.simulate_click(when_trigger, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    let composer_when = cx.debug_bounds("binding-when-入力欄").unwrap().center();
    cx.simulate_click(composer_when, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    assert_eq!(crate::keys::load(&home).bindings.iter().find(|binding| binding.command == first_thread_command).and_then(|binding| binding.when.as_deref()), Some("composer"), "{:?}", crate::keys::load(&home).bindings);
    let key = cx.debug_bounds("settings-key-スレッド-0").unwrap().center();
    assert!(cx.debug_bounds("keys.bind").is_none());
    cx.simulate_click(key, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("keys.bind").is_some());
    let unassigned = cx.debug_bounds("settings-key-Git-0").unwrap().center();
    cx.simulate_click(unassigned, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    let assign = cx.debug_bounds("keys.bind").unwrap().center();
    cx.simulate_click(assign, gpui::Modifiers::default());
    view.read_with(cx, |root, _| {
        assert_eq!(root.settings.key_edit.as_ref().map(|(keys, command)| (keys.as_str(), command.as_str())), Some(("", "git.branchPicker")));
        assert_eq!(root.palette.argument.map(|(command, _)| command), Some("keys.replace"));
    });
}

#[gpui::test]
fn notification_controls_render_and_update_preferences(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.settings.open = true;
        root
    });
    cx.simulate_resize(gpui::size(px(1100.), px(1200.)));
    cx.update(|window, cx| window.draw(cx).clear());
    for selector in ["notify.completed.otherThread", "notify.completed.always", "notify.completed.off",
        "notify.toggleApproval", "notify.toggleQuestion", "notify.toggleFailed", "notify.toggleScreenReader"] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
    let target = cx.debug_bounds("notify.completed.always").unwrap().center();
    cx.simulate_click(target, gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_eq!(root.fill.prefs.notify.completed, hisyocode_core::ui_prefs::CompletedNotify::Always));
    cx.update(|window, cx| window.draw(cx).clear());
    let target = cx.debug_bounds("notify.toggleQuestion").unwrap().center();
    cx.simulate_click(target, gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert!(!root.fill.prefs.notify.question));
    cx.update(|window, cx| window.draw(cx).clear());
    let target = cx.debug_bounds("notify.toggleScreenReader").unwrap().center();
    cx.simulate_click(target, gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert!(root.fill.prefs.screen_reader_announce));
    cx.simulate_click(target, gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert!(!root.fill.prefs.screen_reader_announce));
}

#[gpui::test]
fn connection_switches_keep_bounds_and_apply_independently_when_running(cx: &mut gpui::TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.live = crate::live::LivePanel::fake(hisyocode_core::agent::FakeScript::new("connection-test"));
        root.settings = Settings::with_pairing_file(temp.path().join("pairing"));
        root.settings.open = true;
        root.settings.select_page(Page::Connection);
        root.settings.start_on("127.0.0.1:0", Supervisor::new(vec![])).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(900.)));
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    let detail = cx.debug_bounds("settings-connection-details").unwrap().center();
    let modifiers = gpui::Modifiers::default();
    cx.simulate_click(detail, modifiers);
    cx.update(|window, cx| window.draw(cx).clear());

    let measured = ["settings-row-listen-scope", "settings-row-connection-autostart",
        "settings-lan", "settings-connection-autostart", "settings-row-server",
        "settings-row-listen-address", "settings-row-link-url"];
    let before = measured.map(|id| cx.debug_bounds(id).unwrap());
    let running_at_start = view.read_with(cx, |root, _| root.settings.addr.clone());
    let autostart = before[3].center();
    cx.simulate_mouse_move(autostart, None, modifiers);
    cx.simulate_mouse_down(autostart, gpui::MouseButton::Left, modifiers);
    cx.update(|window, cx| window.draw(cx).clear());
    assert_eq!(before, measured.map(|id| cx.debug_bounds(id).unwrap()));
    cx.simulate_mouse_up(autostart, gpui::MouseButton::Left, modifiers);
    view.read_with(cx, |root, _| {
        assert!(!root.settings.connection_enabled());
        assert_eq!(root.settings.addr, running_at_start);
    });

    let scope = before[2].center();
    cx.simulate_click(scope, modifiers);
    cx.update(|window, cx| window.draw(cx).clear());
    assert_eq!(before, measured.map(|id| cx.debug_bounds(id).unwrap()));
    view.read_with(cx, |root, _| {
        assert!(!root.settings.lan);
        assert!(root.settings.server_toggle_on());
        assert!(root.settings.server_transition.is_some());
    });
    let deadline = Instant::now() + LISTEN_WAIT;
    while !view.update(cx, |root, cx| {
        root.settings.poll_server();
        cx.notify();
        root.settings.is_running()
    }) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    cx.update(|window, cx| window.draw(cx).clear());
    assert_eq!(before, measured.map(|id| cx.debug_bounds(id).unwrap()));
    view.read_with(cx, |root, _| {
        assert!(root.settings.addr.as_deref().unwrap().starts_with("127.0.0.1:"));
        assert!(!root.settings.connection_enabled());
    });
    cx.simulate_click(scope, modifiers);
    cx.simulate_click(autostart, modifiers);
    view.read_with(cx, |root, _| {
        assert!(root.settings.lan && root.settings.connection_enabled());
    });
}

#[gpui::test]
fn phone_click_during_listener_restart_shows_qr_after_start(cx: &mut gpui::TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.live = crate::live::LivePanel::fake(hisyocode_core::agent::FakeScript::new("connection-test"));
        root.settings = Settings::with_pairing_file(temp.path().join("pairing"));
        root.settings.open = true;
        root.settings.select_page(Page::Connection);
        root.settings.start_on("127.0.0.1:0", Supervisor::new(vec![])).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(760.)));
    cx.update(|window, cx| window.draw(cx).clear());
    let scope = cx.debug_bounds("settings-lan").unwrap().center();
    let modifiers = gpui::Modifiers::default();
    cx.simulate_click(scope, modifiers);
    cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_click(scope, modifiers);
    cx.update(|window, cx| window.draw(cx).clear());
    let phone = cx.debug_bounds("settings-phone-connect").unwrap().center();
    cx.simulate_click(phone, modifiers);
    view.read_with(cx, |root, _| {
        assert!(root.settings.lan);
        assert!(matches!(root.settings.server_transition, Some(ServerTransition::Stopping(_))));
        assert!(root.settings.phone_requested, "phone click was dropped during restart");
        assert!(root.settings.phone_url().is_none());
    });

    let deadline = Instant::now() + LISTEN_WAIT;
    while !view.update(cx, |root, cx| {
        root.settings.poll_server();
        root.settings.poll_phone(Instant::now());
        cx.notify();
        root.settings.phone_url().is_some()
    }) {
        assert!(Instant::now() < deadline, "restart did not produce a phone invite");
        std::thread::sleep(Duration::from_millis(5));
    }
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("pairing-qr").is_some());
}

#[gpui::test]
fn phone_bind_failure_clears_preparing_and_shows_port_error(cx: &mut gpui::TestAppContext) {
    let ips = hisyocode_core::sys::listen_ips().unwrap_or_default();
    let host = server_host(true, &ips, select_address(&ips, None)).unwrap();
    let occupied = std::net::TcpListener::bind((host, 0)).unwrap();
    let port = occupied.local_addr().unwrap().port();
    let temp = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.settings = Settings::with_pairing_file(temp.path().join("pairing"));
        root.settings.open = true;
        root.settings.select_page(Page::Connection);
        root.settings.lan = true;
        root.settings.connection.address = Some(host.into());
        root.settings.phone_requested = true;
        root.settings.start_with_port(Supervisor::new(vec![]), port, Duration::ZERO).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(760.)));
    let deadline = Instant::now() + LISTEN_WAIT;
    while !view.update(cx, |root, cx| {
        root.settings.poll_server();
        cx.notify();
        root.settings.server_transition.is_none()
    }) {
        assert!(Instant::now() < deadline, "bind failure did not reach settings");
        std::thread::sleep(Duration::from_millis(5));
    }
    cx.update(|window, cx| window.draw(cx).clear());
    view.read_with(cx, |root, _| {
        assert!(!root.settings.phone_requested, "error={:?} status={}", root.settings.error, root.settings.status);
        assert_eq!(root.settings.listen_error.as_deref(), Some(format!("ポート {port} は使用中です").as_str()));
    });
    assert!(cx.debug_bounds("settings-phone-error").is_some());
    assert!(cx.debug_bounds("settings-phone-invite").is_none());
    assert!(cx.debug_bounds("settings-phone-connect").is_some());
    drop(occupied);
}

#[test]
fn retries_listen_after_port_becomes_available_and_stop_clears_retry() {
    let temp = tempfile::tempdir().unwrap();
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port();
    let mut settings = Settings::with_pairing_file(temp.path().join("pairing"));
    settings.lan = false;
    settings.start_with_port(Supervisor::new(vec![]), port, STARTUP_ADDRESS_WAIT).unwrap();

    let deadline = Instant::now() + LISTEN_WAIT;
    while settings.server_transition.is_some() {
        settings.poll_server();
        assert!(Instant::now() < deadline, "bind failure did not reach settings");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(settings.listen_error.as_deref(), Some(port_in_use_message(port).as_str()));
    assert!(settings.listen_retry.is_some());

    // ふさがったままの再試行では、表示を行き来させない。
    settings.listen_retry.as_mut().unwrap().0 = Instant::now() - Duration::from_millis(1);
    settings.poll_server();
    assert!(settings.server_transition.is_some());
    assert_eq!(settings.listen_error.as_deref(), Some(port_in_use_message(port).as_str()));
    assert_eq!(settings.status, "停止中");
    assert!(!settings.switching() && !settings.server_toggle_on());
    let deadline = Instant::now() + LISTEN_WAIT;
    while settings.listen_retry.is_none() {
        settings.poll_server();
        assert!(Instant::now() < deadline, "bind failure did not schedule another retry");
        std::thread::sleep(Duration::from_millis(1));
    }

    drop(occupied);
    settings.listen_retry.as_mut().unwrap().0 = Instant::now() - Duration::from_millis(1);
    settings.poll_server();
    assert!(matches!(settings.server_transition,
        Some(ServerTransition::Starting { address_wait: STARTUP_ADDRESS_WAIT, .. })));
    let deadline = Instant::now() + LISTEN_WAIT;
    while !settings.is_running() {
        settings.poll_server();
        assert!(Instant::now() < deadline, "available port was not retried");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(settings.listen_port(), Some(port));
    assert!(settings.listen_retry.is_none());
    assert_eq!(settings.listen_error, None);

    settings.stop().unwrap();
    assert!(settings.listen_retry.is_none());
    settings.poll_server();
    assert!(!settings.is_running());
    assert!(settings.server_transition.is_none());
}

#[gpui::test]
fn settings_qr_drops_a_finished_load_for_a_replaced_url(cx: &mut gpui::TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::new();
        root.settings = Settings::with_pairing_file(temp.path().join("pairing"));
        root.settings.open = true;
        root.settings.select_page(Page::Connection);
        root.settings.start_on("127.0.0.1:0", Supervisor::new(vec![])).unwrap();
        root.settings.lan = true;
        root.settings.lan_ips = vec!["100.64.0.1".into()];
        root.settings.selected_lan = 0;
        root.settings.phone_requested = true;
        root.settings.poll_phone(Instant::now());
        root
    });
    let new = view.update(cx, |root, cx| {
        root.refresh_frame(cx);
        let old = root.settings.phone_url().unwrap();
        root.settings.server.as_mut().unwrap().https_origin = Some("https://new.example.ts.net".into());
        let new = root.settings.phone_url().unwrap();
        assert_ne!(old, new);
        new
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert!(root.frame_data().settings.qr.is_none());
        root.refresh_frame(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, _| {
        let data = &root.frame_data().settings;
        assert_eq!(data.request.as_ref().unwrap().share_url.as_deref(), Some(new.as_str()));
        let expected = qr::encode(&new).unwrap();
        let actual = data.qr.as_ref().unwrap();
        assert_eq!(actual.size, expected.size);
        assert!((0..actual.size).all(|row| (0..actual.size).all(|col| actual.module(row, col) == expected.module(row, col))));
    });
}

#[gpui::test]
fn phone_button_starts_lan_shows_and_renews_qr_then_lists_device(cx: &mut gpui::TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.live = crate::live::LivePanel::fake(hisyocode_core::agent::FakeScript::new("connection-test"));
        root.settings = Settings::with_pairing_file(temp.path().join("pairing"));
        root.settings.open = true;
        root.settings.select_page(Page::Connection);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(760.)));
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("settings-row-phone-devices").is_none());
    assert!(cx.debug_bounds("settings-row-phone-apns").is_none());
    assert!(cx.debug_bounds("pairing-qr").is_none());
    let button = cx.debug_bounds("settings-phone-connect").unwrap().center();
    cx.simulate_click(button, gpui::Modifiers::default());
    let deadline = Instant::now() + LISTEN_WAIT;
    while !view.update(cx, |root, cx| {
        root.settings.poll_server();
        root.settings.poll_phone(Instant::now());
        root.refresh_frame(cx);
        root.settings.is_running()
    }) {
        assert!(Instant::now() < deadline, "LAN server did not start");
        std::thread::sleep(Duration::from_millis(5));
    }
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("pairing-qr").is_some());
    assert!(cx.debug_bounds("settings-share-copy").is_some());
    let url = view.update(cx, |root, _| {
        let settings = &mut root.settings;
        assert!(settings.lan);
        let old = settings.phone_url().unwrap();
        assert!(settings.poll_phone(Instant::now() + Duration::from_secs(121)));
        let url = settings.phone_url().unwrap();
        assert!(url != old && !url.contains("?k="));
        assert!(url.starts_with(&format!("http://{}:", settings.share_host().unwrap())));
        url
    });
    let (origin, code) = url.split_once("/#k=").unwrap();
    let response = reqwest::blocking::Client::builder().no_proxy().build().unwrap()
        .post(format!("{origin}/pair"))
        .header("Origin", origin)
        .header("X-Hisyocode-Pairing-Code", code)
        .header("X-Hisyocode-Token-Scope", "phone")
        .header("X-Hisyocode-Device-Name", "SettingsTest")
        .send().unwrap();
    assert!(response.status().is_success());
    let device_id = serde_json::from_str::<serde_json::Value>(&response.text().unwrap()).unwrap()
        ["deviceId"].as_str().unwrap().to_owned();
    view.update(cx, |root, cx| {
        assert!(root.settings.poll_phone(Instant::now()));
        assert!(root.settings.phone_url().is_none());
        root.refresh_frame(cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("settings-row-phone-devices").is_some());
    assert!(cx.debug_bounds("settings-phone-connect").is_some());
    assert!(view.read_with(cx, |root, _| root.frame_data().settings.qr.is_none()));
    phone_auth::revoke(&hisyocode_core::sys::home_dir(), &device_id).unwrap();
}

#[gpui::test]
fn phone_pair_button_closes_an_open_invite(cx: &mut gpui::TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.settings = Settings::with_pairing_file(temp.path().join("pairing"));
        root.settings.open = true;
        root.settings.select_page(Page::Connection);
        root.settings.start_on("127.0.0.1:0", Supervisor::new(vec![])).unwrap();
        root.settings.lan = true;
        root.settings.connect_phone(Supervisor::new(vec![])).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(760.)));
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("pairing-qr").is_some());
    let button = cx.debug_bounds("settings-phone-connect").unwrap().center();
    cx.simulate_click(button, gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    view.read_with(cx, |root, _| {
        assert!(!root.settings.phone_requested);
        assert!(root.settings.phone_url().is_none());
    });
    assert!(cx.debug_bounds("settings-phone-connect").is_some());
}

#[gpui::test]
fn compaction_rows_show_directly_and_reset_restores_recommended_values(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::ui_prefs::CacheCompactPrefs;
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.fill.prefs.cache_compact = CacheCompactPrefs::default();
        root.fill.prefs.claude_auto_compact = true;
        root.settings.open = true;
        root.settings.select_page(Page::General);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(3400.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    };
    draw(cx);
    let mut row_bottom = px(0.);
    for selector in [
        "settings-row-composer.toggleAutoCompact",
        "settings-row-features.toggleCacheCompact",
        "settings-row-cache-compact-claude-ttl",
        "settings-row-features.toggleCodexCacheCompact",
        "settings-row-features.toggleOpenCodeCacheCompact",
        "settings-row-features.toggleAntigravityCacheCompact",
        "settings-row-cache-compact-tokens",
        "settings-row-features.toggleAutoCompact",
    ] {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}"));
        assert!(bounds.top() >= row_bottom, "{selector}");
        row_bottom = bounds.bottom();
    }
    for selector in [
        "settings-row-cache-compact-codex-ttl",
        "settings-row-cache-compact-opencode-ttl",
        "settings-row-cache-compact-antigravity-ttl",
        "settings-row-compact-threshold",
        "settings-compaction-details",
        "settings-compaction-reset",
    ] {
        assert!(cx.debug_bounds(selector).is_none(), "{selector}");
    }

    click(cx, "features.toggleAntigravityCacheCompact");
    draw(cx);
    let reset = cx.debug_bounds("settings-compaction-reset").unwrap();
    let claude = cx.debug_bounds("settings-row-composer.toggleAutoCompact").unwrap();
    assert!(reset.bottom() <= claude.top());
    assert!(cx.debug_bounds("settings-row-cache-compact-antigravity-ttl").is_some());
    click(cx, "cache-compact-antigravity-ttl-＋");
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.fill.prefs.cache_compact.antigravity_enabled);
        assert_eq!(root.fill.prefs.cache_compact.antigravity_minutes, 61);
    });

    for (toggle, ttl, selector) in [
        ("features.toggleCacheCompact", "cache-compact-claude-ttl", "settings-row-cache-compact-claude-ttl"),
        ("features.toggleCodexCacheCompact", "cache-compact-codex-ttl", "settings-row-cache-compact-codex-ttl"),
        ("features.toggleOpenCodeCacheCompact", "cache-compact-opencode-ttl", "settings-row-cache-compact-opencode-ttl"),
        ("features.toggleAntigravityCacheCompact", "cache-compact-antigravity-ttl", "settings-row-cache-compact-antigravity-ttl"),
    ] {
        let row = Page::General.groups().iter().flat_map(group_rows)
            .find(|row| row.id() == ttl).unwrap();
        if !view.read_with(cx, |root, _| row_available(root, row, false)) {
            click(cx, toggle);
            draw(cx);
        }
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
        click(cx, toggle);
        draw(cx);
        // debug_bounds keeps entries from earlier frames.
        view.read_with(cx, |root, _| assert!(!row_available(root, row, false), "{ttl}"));
        assert!(cx.debug_bounds("settings-row-cache-compact-tokens").is_some());
    }

    click(cx, "features.toggleCacheCompact");
    draw(cx);
    click(cx, "settings-cache-compact-claude-ttl-5");
    click(cx, "settings-cache-compact-tokens-100000");
    click(cx, "features.toggleAntigravityCacheCompact");
    cx.run_until_parked();
    click(cx, "features.toggleAutoCompact");
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("settings-row-compact-threshold").is_some());
    view.read_with(cx, |root, _| {
        assert_eq!(root.fill.prefs.cache_compact.min_tokens, 100_000);
        assert_eq!(root.fill.prefs.cache_compact.claude_minutes, 5);
    });
    click(cx, "composer.toggleAutoCompact");
    draw(cx);
    view.read_with(cx, |root, _| assert!(!root.fill.prefs.claude_auto_compact));
    assert!(cx.debug_bounds("settings-compaction-reset").is_some());

    click(cx, "settings-compaction-reset");
    draw(cx);
    view.read_with(cx, |root, _| {
        assert!(root.fill.prefs.claude_auto_compact);
        assert_eq!(root.fill.prefs.cache_compact, CacheCompactPrefs::default());
    });
    // debug_bounds keeps entries from earlier frames, so check the rule itself.
    view.read_with(cx, |root, _| assert!(!compaction_customized(root)));
}

#[test]
fn reset_compaction_clears_user_and_project_layers_without_writing_project_override() {
    use hisyocode_core::settings::settings_layers::{self, Layer};
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let dirs = vec![project.path().to_path_buf()];
    let user_on = || {
        let mut features = hisyocode_core::secretary::extra::get_in(home.path());
        features.auto_compact = true;
        features.auto_compact_threshold = 90;
        hisyocode_core::secretary::extra::save_in(home.path(), features).unwrap();
    };
    let settings_file = settings_layers::project_path(project.path());

    user_on();
    reset_compaction_features_in(home.path(), &dirs).unwrap();
    let features = hisyocode_core::secretary::extra::get_in(home.path());
    assert!(!features.auto_compact);
    assert_eq!(features.auto_compact_threshold, 80);
    assert!(!settings_file.exists());
    assert!(!settings_layers::resolve_in(home.path(), Some(project.path())).auto_compact.value);

    user_on();
    settings_layers::write_layer(home.path(), Some(project.path()), Layer::Project, "compact", Some(true)).unwrap();
    assert!(settings_layers::resolve_in(home.path(), Some(project.path())).auto_compact.value);
    reset_compaction_features_in(home.path(), &dirs).unwrap();
    assert!(!settings_layers::resolve_in(home.path(), Some(project.path())).auto_compact.value);
    assert!(settings_layers::load_patch(&settings_file).auto_compact.is_none());
    assert!(!hisyocode_core::secretary::extra::get_in(home.path()).auto_compact);
}

#[gpui::test]
fn dependent_child_rows_hide_when_parent_toggle_is_off(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.settings.open = true;
        root.settings.select_page(Page::General);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(2400.)));
    let settle = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..2 {
            view.update(cx, |root, cx| root.refresh_frame(cx));
            cx.run_until_parked();
        }
        cx.update(|window, cx| window.draw(cx).clear());
    };
    settle(cx);
    assert!(cx.debug_bounds("settings-row-features.toggleAutoArchive").is_some());
    assert!(cx.debug_bounds("settings-row-auto-archive-after").is_none());
    view.update(cx, |root, _| root.dispatch("features.toggleAutoArchive").unwrap());
    settle(cx);
    assert!(cx.debug_bounds("settings-row-auto-archive-after").is_some());
    view.update(cx, |root, _| root.dispatch("features.toggleAutoArchive").unwrap());
    settle(cx);
    // debug_bounds keeps entries from earlier frames, so check the rule itself.
    let row = Page::General.groups().iter().flat_map(group_rows)
        .find(|row| row.id() == "auto-archive-after").unwrap();
    view.read_with(cx, |root, _| assert!(!row_available(root, row, false)));
}

#[gpui::test]
fn project_page_shows_empty_message_when_no_project_selected(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.settings.open = true;
        root.settings.select_page(Page::Project);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(900.)));
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("settings-project-empty").is_some());
    assert!(cx.debug_bounds("settings-row-project-actions").is_none());
}

#[test]
fn nav_groups_are_contiguous() {
    let mut seen = Vec::new();
    for page in Page::ALL {
        let group = page.nav_group();
        if seen.last() != Some(&group) {
            assert!(!seen.contains(&group), "{group}");
            seen.push(group);
        }
    }
    assert_eq!(seen, ["基本", "AI と拡張", "端末と外部連携", "管理"]);
}

#[gpui::test]
fn settings_closed_pr_action_switches_persists_and_applies(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::ui_prefs::ClosedPrAction;
    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.set_worktree_test_home(home.path());
        root.fill.prefs.closed_pr_action = ClosedPrAction::Keep;
        root.settings.open = true;
        root.settings.select_page(Page::General);
        root
    });
    cx.simulate_resize(gpui::size(px(1280.), px(2400.)));
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        cx.update(|window, cx| window.draw(cx).clear());
        let target = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(target, gpui::Modifiers::default());
    };
    click(cx, "closed-pr-action-Settle");
    view.update(cx, |root, _| {
        assert_eq!(root.fill.prefs.closed_pr_action, ClosedPrAction::Settle);
        assert_eq!(hisyocode_core::ui_prefs::load(home.path()).closed_pr_action, ClosedPrAction::Settle);
    });
    click(cx, "closed-pr-action-Archive");
    view.update(cx, |root, _| {
        assert_eq!(root.fill.prefs.closed_pr_action, ClosedPrAction::Archive);
        assert_eq!(hisyocode_core::ui_prefs::load(home.path()).closed_pr_action, ClosedPrAction::Archive);
    });
}

#[gpui::test]
fn settings_worktree_cleanup_controls_cycle_and_save(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.set_worktree_test_home(home.path());
        root.fill.prefs.worktree_cleanup = Default::default();
        root.settings.open = true;
        root.settings.select_page(Page::Data);
        root
    });
    cx.simulate_resize(gpui::size(px(1100.), px(1200.)));
    for selector in ["worktree-cleanup-toggle", "worktree.cleanup.count", "worktree.cleanup.age"] {
        cx.update(|window, cx| window.draw(cx).clear());
        let target = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(target, gpui::Modifiers::default());
    }
    view.update(cx, |root, _| {
        let prefs = root.fill.prefs.worktree_cleanup;
        assert!(!prefs.archive_on_thread_archive);
        assert_eq!(prefs.max_kept, 20);
        assert_eq!(prefs.max_age_days, 14);
        assert_eq!(hisyocode_core::ui_prefs::load(home.path()).worktree_cleanup, prefs);
        root.dispatch("worktree.cleanup.count").unwrap();
        root.dispatch("worktree.cleanup.age").unwrap();
        root.dispatch("worktree.cleanup.age").unwrap();
        assert_eq!(root.fill.prefs.worktree_cleanup.max_kept, 0);
        assert_eq!(root.fill.prefs.worktree_cleanup.max_age_days, 0);
    });
}

#[test]
fn settings_ids_belong_to_exactly_one_page() {
    let expected: &[(Page, &[&str])] = &[
        (
            Page::General,
            &[
                "language",
                "theme",
                "color-theme",
                "custom-theme",
                "text-size",
                "chat-width",
                "transcript-detail",
                "body-font",
                "code-font",
                "reduced-motion",
                "editor",
                "settings.toggleResources",
                "os-notify",
                "notify-sound",
                "notify-completed",
                "notify.toggleApproval",
                "notify.toggleQuestion",
                "notify.toggleFailed",
                "workspace.toggleGrouping",
                "notify.toggleScreenReader",
                "default-permission",
                "features.toggleAutoWorktree",
                "features.toggleSendKey",
                "side.toggleCarryOver",
                "voice-input",
                "features.toggleSuggest",
                "features.toggleAutoTitle",
                "titles.setInstructions",
                "features.toggleWorking",
                "features.toggleAutoPrLink",
                "closed-pr-action",
                "features.toggleAutoSettle",
                "git.toggleKeepDefaultFresh",
                "git.toggleStripAiCoauthor",
                "git.setBranchPrefix",
                "git.setBranchInstructions",
                "settings.toggleKeepAwake",
                "settings.toggleKeepRunning",
                "settings.toggleResumeWork",
                "settings.toggleHibernate",
                "hibernate-after",
                "features.toggleFinishArchive",
                "finish-archive-judge",
                "finish-archive-key",
                "features.toggleAutoArchive",
                "auto-archive-after",
                "composer.toggleAutoCompact",
                "features.toggleCacheCompact",
                "cache-compact-claude-ttl",
                "features.toggleCodexCacheCompact",
                "cache-compact-codex-ttl",
                "features.toggleOpenCodeCacheCompact",
                "cache-compact-opencode-ttl",
                "features.toggleAntigravityCacheCompact",
                "cache-compact-antigravity-ttl",
                "cache-compact-tokens",
                "features.toggleAutoCompact",
                "compact-threshold",
            ],
        ),
        (Page::Project, &["project.identity", "project-providers", "project-default-permission", "repository", "diff-comments", "project-actions", "worktree-include", "running-servers", "schedule", "automation", "provider-config", "issues", "settings.resetProject"]),
        (Page::Keys, &["keys.list", "keys.reset"]),
        (
            Page::Providers,
            &[
                "provider-status",
                "provider-versions",
                "provider-defaults",
                "model-visibility",
                "model-prices",
                "deepseek-harness",
            ],
        ),
        (Page::Mcp, &["agent-mcp"]),
        (
            Page::Plugins,
            &["plugins-visibility", "plugins-position", "plugins-custom", crate::settings::bundle_settings::ROW],
        ),
        (Page::Lsp, &["lsp"]),
        (Page::Connection, &[
            "listen-scope", "connection-autostart", "connection-details", "server", "listen-address",
            "login-startup", "phone-apns", "phone-pair", "phone-devices", "link-url", "linked-pcs",
        ]),
        (Page::Sharing, &["mcp"]),
        (Page::Data, &["history", "thread.export", "usage", "storage.organize", "worktree-cleanup"]),
        (Page::Resources, &["resources"]),
        (Page::About, &["version", "update-channel", "update-apply", "log-path", "diagnostics.export"]),
    ];
    assert_eq!(expected.iter().map(|(page, _)| *page).collect::<Vec<_>>(), Page::ALL);
    let mut all_ids = std::collections::BTreeSet::new();
    for (page, expected_ids) in expected {
        let mut expected_ids = expected_ids.to_vec();
        if *page == Page::Plugins {
            expected_ids.splice(
                2..2,
                plugin_host::builtins().iter().map(|desc| desc.id.as_str()),
            );
        }
        let ids: Vec<_> = page.groups().iter().flat_map(|group| group_rows(group).map(SettingsRow::id)).collect();
        assert_eq!(ids, expected_ids, "{}", page.title());
        assert!(ids.into_iter().all(|id| all_ids.insert(id)));
    }
    assert_eq!(expected.len(), Page::ALL.len());
    let builtin_order: Vec<_> = plugin_host::builtins().iter().map(|desc| desc.id.as_str()).collect();
    assert_eq!(builtin_order, ["chatgpt", "claude", "gemini", "grok-bot", "dot", "muse", "hermes", "notion"]);
    let general_groups: Vec<_> = Page::General.groups().iter()
        .map(|group| (group.title(), group_rows(group).map(SettingsRow::id).collect::<Vec<_>>()))
        .collect();
    assert_eq!(general_groups[0].0, "表示");
    assert_eq!(general_groups[1].0, "新規スレッドと入力");
    assert!(general_groups[1].1.contains(&"default-permission"));
    let groups: Vec<_> = Page::Connection.groups().iter()
        .map(|group| (group.title(), group_rows(group).map(SettingsRow::id).collect::<Vec<_>>()))
        .collect();
    assert_eq!(groups[0].0, "この PC");
    assert_eq!(groups[0].1, ["listen-scope", "connection-autostart", "connection-details", "server", "listen-address", "login-startup", "phone-apns"]);
    assert_eq!(groups[1].0, "ほかの端末");
    assert_eq!(
        groups[1].1,
        ["phone-pair", "phone-devices", "link-url", "linked-pcs"]
    );
}

#[test]
fn search_finds_a_setting_by_its_label_across_pages() {
    let matches: Vec<_> = search_rows(" 他の PC ")
        .map(|(page, row)| (page, row.id()))
        .collect();
    assert_eq!(matches, [(Page::Connection, "link-url")]);
    let matches: Vec<_> = search_rows("使うプロバイダー")
        .map(|(page, row)| (page, row.id())).collect();
    assert_eq!(matches, [(Page::Project, "project-providers")]);
    assert_eq!(search_rows("該当しない語").count(), 0);
    for desc in plugin_host::builtins() {
        let (page, row) = search_rows(&desc.name).find(|(_, row)| row.id() == desc.id).unwrap();
        assert_eq!(page, Page::Plugins);
        assert_eq!(row.label(UiLanguage::Ja).as_ref(), desc.name);
    }
}

#[test]
fn compaction_settings_are_searchable_in_japanese_and_english() {
    let group = Page::General.groups().iter().find(|group| group.title() == "会話の圧縮").unwrap();
    for row in group_rows(group) {
        let ja = row.label(UiLanguage::Ja);
        let en = row.label(UiLanguage::En);
        assert_ne!(ja, en, "{}", row.id());
        for label in [ja, en] {
            assert!(search_rows(&label).any(|(page, result)| page == Page::General && result.id() == row.id()), "{label}");
        }
    }
}

#[test]
fn saved_page_id_resolves_to_the_same_category() {
    let home = std::env::temp_dir();
    let mut settings = Settings::with_pairing_file(home.join("unused-settings-page-pairing"));
    for page in Page::ALL {
        settings.restore_page(page.id());
        assert_eq!(settings.page(), page);
    }
    settings.restore_page("");
    assert_eq!(settings.page(), Page::General);
}

#[test]
fn provider_rows_render_status_and_login_button_for_unknown_state() {
    let status = hisyocode_core::providers::provider_status::ProviderStatus {
        provider: "Grok".into(),
        location: hisyocode_core::agent::location::Location::Native,
        installed: Some(true),
        version: Some("grok 1.2.3".into()),
        auth: hisyocode_core::providers::provider_status::AuthState::Unknown,
        message: "ログイン状態を確認する公式コマンドがありません".into(),
    };
    let (label, show_login, show_logout) = provider_status_view(&status);
    assert!(label.is_empty());
    assert!(show_login);
    assert!(show_logout);
    let authenticated = hisyocode_core::providers::provider_status::ProviderStatus { auth: hisyocode_core::providers::provider_status::AuthState::Authenticated, ..status.clone() };
    let (label, show_login, show_logout) = provider_status_view(&authenticated);
    assert_eq!(label, "ログイン中");
    assert!(!show_login);
    assert!(show_logout);
    let unauthenticated = hisyocode_core::providers::provider_status::ProviderStatus { auth: hisyocode_core::providers::provider_status::AuthState::Unauthenticated, ..status.clone() };
    let (label, show_login, show_logout) = provider_status_view(&unauthenticated);
    assert_eq!(label, "未ログイン");
    assert!(show_login);
    assert!(!show_logout);
    let installed = hisyocode_core::providers::provider_status::ProviderStatus { installed: Some(false), ..status };
    let (label, show_login, show_logout) = provider_status_view(&installed);
    assert!(label.is_empty());
    assert!(!show_login);
    assert!(!show_logout);
    let unknown_install = hisyocode_core::providers::provider_status::ProviderStatus { installed: None, auth: hisyocode_core::providers::provider_status::AuthState::Unknown, ..installed };
    let (_, show_login, show_logout) = provider_status_view(&unknown_install);
    assert!(show_login);
    assert!(!show_logout);
}

#[test]
fn theme_pref_round_trips_legacy_and_presets() {
    assert_eq!(
        parse_theme_pref("dark"),
        (ThemeMode::Dark, ThemePreset::Default)
    );
    assert_eq!(
        parse_theme_pref("light"),
        (ThemeMode::Light, ThemePreset::Default)
    );
    assert_eq!(
        parse_theme_pref("dark:claude"),
        (ThemeMode::Dark, ThemePreset::Claude)
    );
    assert_eq!(
        parse_theme_pref("light:codex"),
        (ThemeMode::Light, ThemePreset::Codex)
    );
    assert_eq!(
        parse_theme_pref("dark:agy"),
        (ThemeMode::Dark, ThemePreset::Antigravity)
    );
    assert_eq!(
        parse_theme_pref("grok"),
        (ThemeMode::Dark, ThemePreset::Grok)
    );
    assert_eq!(
        parse_theme_pref("system:codex"),
        (ThemeMode::System, ThemePreset::Codex)
    );
    assert_eq!(
        format_theme_pref(ThemeMode::System, ThemePreset::Codex),
        "system:codex"
    );

    assert_eq!(
        format_theme_pref(ThemeMode::Dark, ThemePreset::Default),
        "dark"
    );
    assert_eq!(
        format_theme_pref(ThemeMode::Light, ThemePreset::Default),
        "light"
    );
    assert_eq!(
        format_theme_pref(ThemeMode::Dark, ThemePreset::Claude),
        "dark:claude"
    );
    assert_eq!(
        format_theme_pref(ThemeMode::Light, ThemePreset::Antigravity),
        "light:antigravity"
    );

    let dir = std::env::temp_dir().join(format!(
        "hisyocode-theme-pref-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ui-theme");
    save_theme_pref(&path, ThemeMode::Light, ThemePreset::Codex).unwrap();
    assert_eq!(
        load_theme_pref(&path),
        (ThemeMode::Light, ThemePreset::Codex)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[gpui::test]
fn settings_lsp_page_persists_execution_prefs_and_disabled_servers(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::lsp::{ServerDetection, ServerSourceKind};
    use hisyocode_core::ui_prefs::LspStartMode;

    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.set_worktree_test_home(home.path());
        root.start_state_writer(home.path().to_owned());
        root.settings.open = true;
        root.settings.select_page(Page::Lsp);
        root.settings.lsp.loaded_location = Some(Location::Native);
        root.settings.lsp.detected = vec![ServerDetection {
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
            provenance: None,
            skip_reason: None,
            update_available: None,
        }];
        root
    });
    cx.simulate_resize(gpui::size(px(1280.), px(1600.)));
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        cx.update(|window, cx| window.draw(cx).clear());
        let target = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}")).center();
        cx.simulate_click(target, gpui::Modifiers::default());
    };
    click(cx, "settings-lsp-auto-install");
    click(cx, "settings-lsp-prefer-managed");
    click(cx, "settings-lsp-start-OnOpen");
    click(cx, "settings-lsp-idle-30");
    click(cx, "settings-lsp-max-5");
    click(cx, "settings-lsp-toggle-rust-analyzer");
    view.read_with(cx, |root, _| {
        root.save_ui_preferences_before_launch().unwrap();
        assert!(!root.fill.prefs.lsp.auto_install);
        assert!(root.fill.prefs.lsp.prefer_managed);
        assert_eq!(root.fill.prefs.lsp.start_mode, LspStartMode::OnOpen);
        assert_eq!(root.fill.prefs.lsp.idle_timeout_minutes, 30);
        assert_eq!(root.fill.prefs.lsp.max_running, 5);
        assert_eq!(root.fill.prefs.lsp.disabled_servers, vec!["rust-analyzer".to_string()]);
        let saved = hisyocode_core::ui_prefs::load(home.path());
        assert_eq!(saved.lsp, root.fill.prefs.lsp);
    });
    assert!(cx.debug_bounds("settings-lsp-check-updates").is_some());
    assert!(cx.debug_bounds("settings-lsp-open-toml").is_some());
    assert!(cx.debug_bounds("settings-lsp-custom-add").is_some());

    // Search terms resolve to Page::Lsp.
    for term in [
        "自動導入",
        "LSP",
        "起動のタイミング",
        "自動停止",
        "同時",
        "言語サーバー",
        "カスタム",
    ] {
        assert!(
            search_rows(term).any(|(page, row)| page == Page::Lsp && row.id() == "lsp"),
            "search term `{term}` did not match Page::Lsp"
        );
    }

    // Custom server form appends to ~/.hisyocode/lsp/servers.toml.
    view.update(cx, |root, cx| {
        root.settings
            .group_filters
            .insert("lsp-custom-name".into(), "zls".into());
        root.settings
            .group_filters
            .insert("lsp-custom-extensions".into(), "zig, zon".into());
        root.settings
            .group_filters
            .insert("lsp-custom-command".into(), "zls".into());
        root.settings
            .group_filters
            .insert("lsp-custom-args".into(), "--stdio".into());
        root.settings
            .group_filters
            .insert("lsp-custom-markers".into(), "build.zig".into());
        root.settings.scroll().scroll_to_bottom();
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    click(cx, "settings-lsp-custom-add");
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.settings.lsp.error, None, "note={:?}", root.settings.lsp.note);
        assert_eq!(root.settings.lsp.note.as_deref(), Some("zls を追加しました"));
    });
    let toml_text = std::fs::read_to_string(hisyocode_core::lsp::manager::servers_toml_path(home.path())).unwrap();
    assert!(toml_text.contains("[servers.zls]"), "{toml_text}");
    assert!(toml_text.contains("command = \"zls\""), "{toml_text}");
}

#[gpui::test]
fn settings_lsp_changes_invalidate_the_panel_cache_without_polling(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let toml_path = hisyocode_core::lsp::manager::servers_toml_path(home.path());
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.set_worktree_test_home(home.path());
        root.start_state_writer(home.path().to_owned());
        root.settings.open = true;
        root.settings.select_page(Page::Lsp);
        root.settings.lsp.loaded_location = Some(Location::Native);
        root.seed_lsp_detection_for_test(home.path().to_owned());
        root
    });
    cx.simulate_resize(gpui::size(px(1280.), px(1600.)));
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        cx.update(|window, cx| window.draw(cx).clear());
        let target = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}")).center();
        cx.simulate_click(target, gpui::Modifiers::default());
    };
    cx.update(|window, cx| window.draw(cx).clear());
    view.read_with(cx, |root, _| assert_eq!(root.lsp_cache_state_for_test(), (true, false, false)));

    // Prefs changes drop the panel's cached detection and catalog; the panel stays idle.
    click(cx, "settings-lsp-prefer-managed");
    cx.update(|window, cx| window.draw(cx).clear());
    view.read_with(cx, |root, _| assert_eq!(root.lsp_cache_state_for_test(), (false, true, false)));

    // Adding a custom server refreshes an open preview off the UI thread and invalidates again.
    view.update(cx, |root, cx| {
        root.seed_lsp_detection_for_test(home.path().to_owned());
        root.settings.lsp.preview_path = Some(toml_path.clone());
        root.settings.lsp.preview_text = Some(String::new());
        for (key, value) in [
            ("lsp-custom-name", "zls"),
            ("lsp-custom-extensions", "zig"),
            ("lsp-custom-command", "zls"),
        ] {
            root.settings.group_filters.insert(key.into(), value.into());
        }
        root.settings.scroll().scroll_to_bottom();
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    click(cx, "settings-lsp-custom-add");
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.settings.lsp.note.as_deref(), Some("zls を追加しました"));
        let preview = root.settings.lsp.preview_text.as_deref().unwrap_or_default();
        assert!(preview.contains("[servers.zls]"), "{preview}");
        assert_eq!(root.lsp_cache_state_for_test(), (false, true, false));
    });
}
