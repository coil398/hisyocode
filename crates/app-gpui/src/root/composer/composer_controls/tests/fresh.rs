use super::*;

#[test]
fn remote_fresh_thread_still_requires_a_folder() {
    let mut root = RootView::with_sessions(Vec::new());
    root.live = fake_live();
    root.open_new_thread().unwrap();
    root.new_thread.remote = Some("pc".into());
    assert_eq!(root.fresh_start_params().unwrap_err(), "フォルダを選んでください");
}

#[test]
fn prepare_fresh_context_ignores_a_saved_scratch_folder() {
    let mut root = RootView::with_sessions(Vec::new());
    root.live = fake_live();
    root.fill.prefs.last_folder = Some(hisyocode_core::ui_prefs::FolderChoice {
        cwd: "/home/user/.hisyocode/scratch/h-thread".into(),
        location: Location::Native,
        remote: None,
    });
    root.open_new_thread().unwrap();
    assert!(root.new_thread.cwd.is_empty());
}

#[test]
fn quoted_scratch_message_opens_with_no_folder() {
    let mut session = super::super::super::test_session("scratch-source", "Source", hisyocode_core::session::TurnStatus::Completed);
    session.cwd = Some(PathBuf::from("/home/user/.hisyocode/scratch/h-thread"));
    let mut root = RootView::with_sessions(vec![session]);
    root.list.select(0);
    root.open_new_thread_from_message("引用").unwrap();
    assert!(root.new_thread.cwd.is_empty());
    assert_eq!(root.fill.prefs.last_folder, None);
}

#[test]
fn new_thread_restores_the_last_folder_and_distro_after_reload() {
    let scratch = hisyocode_core::sys::home_dir();
    let home = scratch.join(format!("folder-choice-{}", std::process::id()));
    let location = Location::Wsl { distro: "Ubuntu".into() };
    let mut root = RootView::with_sessions(Vec::new());
    root.live.locations = vec![Location::Native, location.clone()];
    root.open_new_thread().unwrap();
    root.set_fresh_location(None, location.clone());
    root.set_fresh_folder("/home/user/project".into());
    root.new_thread.provider = Some(ProviderId("codex".into()));
    root.composer.set_model(Some("saved-model".into()));
    root.composer.effort = Some(parse_reasoning_effort("high".into()));
    root.set_composer_permission(PermissionMode::AutoEdits);
    hisyocode_core::ui_prefs::save(&home, &root.fill.prefs).unwrap();

    let mut reopened = RootView::with_sessions(Vec::new());
    reopened.fill.prefs = hisyocode_core::ui_prefs::load(&home);
    // Location indexes may change between launches.
    reopened.live.locations = vec![location.clone(), Location::Native];
    reopened.sync_empty_composer();
    assert_eq!(reopened.current_model_id().as_deref(), Some("saved-model"));
    assert_eq!(reopened.chosen_effort().as_deref(), Some("high"));
    assert_eq!(reopened.current_permission(), PermissionMode::AutoEdits);
    reopened.open_new_thread().unwrap();
    assert_eq!(reopened.new_thread.cwd, "/home/user/project");
    assert_eq!(reopened.composer_location(), location);
    assert_eq!(reopened.new_thread.provider, Some(ProviderId("codex".into())));
    assert_eq!(reopened.current_model_id().as_deref(), Some("saved-model"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn new_thread_starts_with_the_last_picked_permission_after_restart() {
    let home = hisyocode_core::sys::home_dir().join(format!("last-permission-{}", std::process::id()));
    let thread = super::super::super::tests::session("picked", "既存", hisyocode_core::session::TurnStatus::Completed);
    let mut root = RootView::with_sessions(vec![thread.clone()]);
    root.list.select(0);
    assert_eq!(root.current_permission(), PermissionMode::Supervised);
    assert!(root.composer_permissions().contains(&PermissionMode::AutoReview));
    // 既存スレッドで選んでも、新規スレッドの初期値として覚える。
    root.set_composer_permission(PermissionMode::AutoReview);
    assert_eq!(root.fill.prefs.last_permission("codex"), Some(PermissionMode::AutoReview));
    root.open_new_thread().unwrap();
    assert_eq!(root.current_permission(), PermissionMode::AutoReview);
    root.set_composer_permission(PermissionMode::FullAccess);
    root.close_new_thread();
    // 既存スレッドは自分の権限のまま。
    assert_eq!(root.current_permission(), PermissionMode::AutoReview);
    hisyocode_core::ui_prefs::save(&home, &root.fill.prefs).unwrap();

    let mut reopened = RootView::with_sessions(vec![thread]);
    reopened.fill.prefs = hisyocode_core::ui_prefs::load(&home);
    reopened.list.select(0);
    reopened.open_new_thread().unwrap();
    assert_eq!(reopened.current_permission(), PermissionMode::FullAccess);
    reopened.close_new_thread();

    // プロバイダーの前回値が設定の既定より優先される。
    reopened.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoEdits);
    reopened.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
    reopened.open_new_thread().unwrap();
    assert_eq!(reopened.current_permission(), PermissionMode::FullAccess);
    let mut claude_default = RootView::with_sessions(Vec::new());
    claude_default.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoEdits);
    claude_default.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
    claude_default.new_thread.provider = Some(ProviderId("claude".into()));
    catalog(&mut claude_default, "claude", Location::Native, vec![model("claude-model", "Claude", true)]);
    claude_default.composer.set_model(Some("claude-model".into()));
    claude_default.apply_fresh_defaults();
    assert_eq!(claude_default.current_permission(), PermissionMode::AutoEdits);

    let mut agy = RootView::with_sessions(Vec::new());
    agy.fill.prefs.remember_permission("agy", PermissionMode::Auto);
    agy.open_new_thread().unwrap();
    agy.new_thread.provider = Some(ProviderId("codex".into()));
    catalog(&mut agy, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
    agy.composer.set_model(Some("codex-model".into()));
    catalog(&mut agy, "agy", Location::Native, vec![model("agy-model", "Agy", true)]);
    let row = PickerRow::Model(ModelRow {
        provider: ProviderId("agy".into()),
        model: model("agy-model", "Agy", true),
        favorite: false,
        recent_rank: None,
        recent_order_rank: None,
    });
    assert!(agy.activate_model_row(0, row));
    assert_eq!(agy.current_permission(), PermissionMode::Auto);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn unpicked_new_thread_permission_does_not_override_configured_default() {
    let mut root = RootView::with_sessions(Vec::new());
    root.fill.prefs.last_permissions.clear();
    root.fill.prefs.new_thread = Some(hisyocode_core::ui_prefs::NewThreadChoice {
        account_profile: None,
        location: Location::Native,
        remote: None,
        provider: Some(ProviderId("codex".into())),
        model: None,
        effort: None,
        permission: PermissionMode::Supervised,
        service_tier: None,
        ultracode: Default::default(),
    });
    root.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoEdits);
    root.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
    root.new_thread.provider = Some(ProviderId("codex".into()));
    catalog(&mut root, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
    root.open_new_thread().unwrap();
    assert_eq!(root.current_permission(), PermissionMode::AutoEdits);
}

#[test]
fn fresh_provider_switch_restores_picked_permission_and_applies_default() {
    let mut root = RootView::with_sessions(Vec::new());
    root.fill.prefs.last_permissions.clear();
    root.fill.prefs.new_thread = None;
    root.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoEdits);
    root.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
    root.new_thread.provider = Some(ProviderId("codex".into()));
    catalog(&mut root, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
    catalog(&mut root, "claude", Location::Native, vec![
        model("claude-model", "Claude", true), model("claude-model-2", "Claude 2", true),
    ]);
    root.open_new_thread().unwrap();
    root.composer.set_model(Some("codex-model".into()));
    let claude = |id: &str| PickerRow::Model(ModelRow {
        provider: ProviderId("claude".into()), model: model(id, "Claude", true), favorite: false,
        recent_rank: None, recent_order_rank: None,
    });
    assert!(root.activate_model_row(0, claude("claude-model")));
    assert_eq!(root.current_permission(), PermissionMode::AutoEdits);
    root.composer.permission = PermissionMode::Auto;
    assert!(root.activate_model_row(0, claude("claude-model-2")));
    assert_eq!(root.current_permission(), PermissionMode::Auto);

    let mut remote = RootView::with_sessions(Vec::new());
    remote.fill.prefs.last_permissions.clear();
    remote.fill.prefs.new_thread = None;
    remote.new_thread.remote = Some("remote-pc".into());
    remote.new_thread.provider = Some(ProviderId("codex".into()));
    catalog(&mut remote, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
    catalog(&mut remote, "claude", Location::Native, vec![model("claude-model", "Claude", true)]);
    remote.composer.permission = PermissionMode::AutoEdits;
    let claude = PickerRow::Model(ModelRow {
        provider: ProviderId("claude".into()), model: model("claude-model", "Claude", true), favorite: false,
        recent_rank: None, recent_order_rank: None,
    });
    assert!(remote.activate_model_row(0, claude.clone()));
    assert_eq!(remote.current_permission(), PermissionMode::AutoEdits);

    let mut unsupported = RootView::with_sessions(Vec::new());
    unsupported.fill.prefs.last_permissions.clear();
    unsupported.fill.prefs.new_thread = None;
    unsupported.new_thread.remote = Some("remote-pc".into());
    unsupported.new_thread.provider = Some(ProviderId("codex".into()));
    catalog(&mut unsupported, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
    catalog(&mut unsupported, "claude", Location::Native, vec![model("claude-model", "Claude", true)]);
    unsupported.composer.permission = PermissionMode::AutoReview;
    assert!(unsupported.activate_model_row(0, claude.clone()));
    assert_eq!(unsupported.current_permission(), PermissionMode::Supervised);

    let mut unsupported_default = RootView::with_sessions(Vec::new());
    unsupported_default.fill.prefs.last_permissions.clear();
    unsupported_default.fill.prefs.new_thread = None;
    unsupported_default.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoReview);
    unsupported_default.refresh.frame.default_permission = Some(PermissionMode::AutoReview);
    unsupported_default.new_thread.provider = Some(ProviderId("codex".into()));
    catalog(&mut unsupported_default, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
    catalog(&mut unsupported_default, "claude", Location::Native, vec![model("claude-model", "Claude", true)]);
    unsupported_default.composer.permission = PermissionMode::AutoReview;
    assert!(unsupported_default.activate_model_row(0, claude));
    assert_eq!(unsupported_default.current_permission(), PermissionMode::Supervised);
}

#[test]
fn empty_composer_applies_default_permission_after_frame_load() {
    let mut root = RootView::with_sessions(Vec::new());
    root.fill.prefs.last_permissions.clear();
    root.fill.prefs.new_thread = Some(hisyocode_core::ui_prefs::NewThreadChoice {
        account_profile: None,
        location: Location::Native,
        remote: None,
        provider: Some(ProviderId("codex".into())),
        model: None,
        effort: None,
        permission: PermissionMode::Supervised,
        service_tier: None,
        ultracode: Default::default(),
    });
    root.new_thread.provider = Some(ProviderId("codex".into()));
    catalog(&mut root, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
    root.composer.set_model(Some("codex-model".into()));
    root.composer.permission = PermissionMode::Supervised;
    root.refresh.frame.default_permission = None;
    root.sync_empty_composer();
    assert_eq!(root.current_permission(), PermissionMode::Supervised);
    assert!(root.new_thread.waiting_default_permission);

    root.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
    root.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoEdits);
    assert_eq!(root.composer_provider(), Some(ProviderId("codex".into())));
    assert!(root.composer_permissions().contains(&PermissionMode::AutoEdits));
    root.sync_empty_composer();
    assert!(!root.new_thread.waiting_default_permission);
    assert_eq!(root.current_permission(), PermissionMode::AutoEdits);
}

#[test]
fn cancelling_a_fresh_thread_restores_the_selected_chat_and_its_draft() {
    let session = super::super::super::tests::session("previous", "前のスレッド", hisyocode_core::session::TurnStatus::Completed);
    let mut root = RootView::with_sessions(vec![session]);
    root.list.select(0);
    let previous = root.selected_key();
    root.composer.set_draft("前の下書き");
    root.handle_key("ctrl-n").unwrap();
    assert!(root.displayed_key().is_none());
    assert!(root.composer.draft.is_empty());
    root.composer.set_draft("新規の退避");
    root.dispatch("composer.stash").unwrap();
    root.type_text("新規の下書き");
    root.handle_key("escape").unwrap();
    assert_eq!(root.displayed_key(), previous);
    assert_eq!(root.composer.draft, "前の下書き");
    assert_eq!(root.composer.prompt_stashes()[0].draft, "新規の退避");
}

#[test]
fn composer_draft_stays_with_each_thread() {
    use hisyocode_core::session::TurnStatus;
    let mut root = RootView::with_sessions(vec![
        super::super::super::tests::session("a", "A", TurnStatus::Completed),
        super::super::super::tests::session("b", "B", TurnStatus::Completed),
    ]);
    let a = ThreadKey::of(&root.list.sessions[0]);
    let b = ThreadKey::of(&root.list.sessions[1]);
    let image = Attachment { path: PathBuf::from("/tmp/a.png"), bytes: 1, is_dir: false };
    root.select_key(&a);
    root.type_text("Aの下書き");
    root.composer.attachments.push(image.clone());

    root.select_key(&b);
    assert_eq!(root.displayed_key(), Some(b.clone()));
    assert!(root.composer.draft.is_empty());
    assert!(root.composer.attachments.is_empty());
    root.type_text("Bの下書き");

    root.select_key(&a);
    assert_eq!(root.composer.draft, "Aの下書き");
    assert_eq!(root.composer.attachments, vec![image]);

    root.handle_key("ctrl-n").unwrap();
    assert!(root.composer.draft.is_empty());
    assert!(root.composer.attachments.is_empty());
    root.type_text("新規の下書き");
    root.select_key(&b);
    assert_eq!(root.composer.draft, "Bの下書き");
    root.composer.take_sent().unwrap();

    root.handle_key("ctrl-n").unwrap();
    assert_eq!(root.composer.draft, "新規の下書き");
    root.select_key(&b);
    assert!(root.composer.draft.is_empty());
    root.select_key(&a);
    assert_eq!(root.composer.draft, "Aの下書き");
}

#[test]
fn fresh_remote_send_starts_once_then_sends_the_same_draft() {
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let exchange = |response: Value| {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut bytes = vec![0; length];
            reader.read_exact(&mut bytes).unwrap();
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            let body = json!({"id":"1","body":response,"error":null}).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            request
        };
        [
            exchange(json!({"threadId": "remote-id"})),
            exchange(json!({"ok": true})),
        ]
    });
    let mut root = RootView::with_sessions(vec![]);
    let id = "pc";
    let mut remote = RemotePanel::new(Remote {
        id: id.into(),
        name: "PC".into(),
        origin,
        token: "test-token".into(),
        routes: Vec::new(),
    });
    remote.state = crate::remote::RemoteState::Connected;
    let launch_route = remote.connected_route().unwrap().clone();
    remote.panel = fake_live();
    root.remotes.push(remote);
    root.live = fake_live();
    root.open_new_thread().unwrap();
    let cwd = "/remote/project";
    root.set_fresh_location(Some(id.to_owned()), Location::Native);
    root.set_fresh_folder(cwd.into());
    assert!(!root.has_pending_remote_job());
    root.type_text("接続先へ送る");
    root.dispatch("composer.send").unwrap();
    assert!(root.fresh_starting);
    // 開始中にもう一度送っても二重には始めず、エラーも出さない。
    root.dispatch("composer.send").unwrap();
    assert!(root.last_error.is_none());
    let job = root.take_remote_job().unwrap();
    job().unwrap()(&mut root).unwrap();
    let [start, send] = server.join().unwrap();
    assert_eq!(start["method"], "agent.start");
    assert_eq!(start["body"]["cwd"], cwd);
    assert_eq!(start["body"]["provider"], "codex");
    assert_eq!(send["method"], "agent.sendPrompt");
    assert_eq!(send["body"]["threadId"], "remote-id");
    assert_eq!(send["body"]["parts"][0]["text"], "接続先へ送る");
    assert_eq!(
        root.remote_selected,
        Some((id.into(), ThreadId("remote-id".into())))
    );
    let key = ThreadKey(format!("@{id}:remote-id"));
    let next_route = hisyocode_core::text::links::Route::direct("http://100.64.0.5:17475".into());
    root.remotes[0].switch_route(next_route.clone());
    root.remotes[0].state = crate::remote::RemoteState::Connected;
    assert_eq!(root.remotes[0].connected_route(), Some(&next_route));
    assert_eq!(root.remote_launch_route(&key), Some(&launch_route));
    let saved = serde_json::to_value(root.sidebar.store.threads.get(&key).unwrap()).unwrap();
    let restored: hisyocode_core::threads::ThreadMeta = serde_json::from_value(saved).unwrap();
    assert_eq!(restored.launch_route, Some(launch_route));
    assert!(!root.new_thread.open);
    assert!(root.composer.draft.is_empty());
}

#[gpui::test]
fn workspace_plus_presets_the_fresh_view_and_launch_without_starting_it(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
            name: "Work".into(),
            folder: std::env::temp_dir().join("work").to_string_lossy().into_owned(),
            additional_folders: vec!["/shared data".into()],
            ..Default::default()
        });
        root
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let header = cx.debug_bounds("section-workspace:1").unwrap();
    cx.simulate_mouse_move(header.center(), None, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let plus = cx.debug_bounds("workspace-new-1").unwrap();
    cx.simulate_click(plus.center(), gpui::Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear());
    let main_path = std::env::temp_dir().join("work");
    let main = cx.debug_bounds("fresh-workspace-folder-0").unwrap();
    let extra = cx.debug_bounds("fresh-workspace-folder-1").unwrap();
    let heading = cx.debug_bounds("fresh-heading").unwrap();
    assert!(heading.bottom() <= main.top());
    assert!(main.bottom() <= extra.top());
    view.read_with(cx, |root, _| {
        assert!(root.new_thread.open);
        assert!(root.live.threads.is_empty());
        assert_eq!(root.new_thread.workspace, Some(1));
        let (_, params) = root.fresh_start_params().unwrap();
        assert_eq!(params.cwd, main_path);
        assert_eq!(params.location, Location::Native);
        assert_eq!(params.additional_folders, ["/shared data"]);
    });
}

#[gpui::test]
fn workspace_folder_notice_tracks_the_selected_provider_before_send(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        for id in ["grok", "devin", "opencode"] {
            root.live.providers.push(hisyocode_core::agent::ProviderInfo {
                id: ProviderId(id.into()), ..root.live.providers[0].clone()
            });
        }
        root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
            name: "Work".into(),
            folder: std::env::temp_dir().join("work").to_string_lossy().into_owned(),
            additional_folders: vec!["/shared data".into()],
            ..Default::default()
        });
        root.open_workspace_thread(1).unwrap();
        root
    });
    // GPUI は描画済みの debug selector を保持するため、表示されるケースを最後に確認する。
    for (id, notice_visible) in [("opencode", false), ("devin", false), ("grok", true)] {
        view.update(cx, |root, cx| {
            root.new_thread.provider = Some(ProviderId(id.into()));
            let (provider, params) = root.fresh_start_params().unwrap();
            assert_eq!(provider.as_str(), id);
            if notice_visible {
                assert!(params.additional_folders.is_empty());
            } else {
                assert_eq!(params.additional_folders, ["/shared data"]);
            }
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(cx.debug_bounds("workspace-folder-notice").is_some(), notice_visible, "{id}");
    }
}

#[gpui::test]
fn workspace_folder_picker_keeps_registered_folders_and_detaches_for_an_outside_folder(cx: &mut gpui::TestAppContext) {
    let temp = std::env::temp_dir().join(format!("hisyocode-workspace-picker-{}", std::process::id()));
    let main = temp.join("project");
    let extra = temp.join("shared");
    let outside = temp.join("outside");
    for folder in [&main, &extra, &outside] {
        std::fs::create_dir_all(folder).unwrap();
    }
    let main_path = main.to_string_lossy().into_owned();
    let extra_path = extra.to_string_lossy().into_owned();
    let outside_path = outside.to_string_lossy().into_owned();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
            name: "Work".into(),
            folder: main_path.clone(),
            additional_folders: vec![extra_path.clone()],
            ..Default::default()
        });
        root.open_workspace_thread(1).unwrap();
        root
    });

    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        cx.update(|window, cx| window.draw(cx).clear());
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    };
    click(cx, "fresh-folder");
    click(cx, "workspace-folder-option-1");
    view.update(cx, |root, _| {
        assert_eq!(root.new_thread.workspace, Some(1));
        assert_eq!(root.new_thread.cwd, extra_path);
        assert_eq!(root.composer_menu, None);
        let (_, params) = root.fresh_start_params().unwrap();
        assert_eq!(params.cwd, extra);
        assert_eq!(params.additional_folders, [main_path.as_str()]);
        root.record_recent_folder(&Location::Native, None, &outside_path);
    });

    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("fresh-folder-label-shared").is_some());
    assert!(cx.debug_bounds("fresh-folder-label-outside").is_none());
    for selector in ["fresh-folder", "workspace-folder-other", "recent-folder-0"] {
        click(cx, selector);
    }
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("fresh-folder-label-outside").is_some());
    view.read_with(cx, |root, _| {
        assert_eq!(root.new_thread.workspace, None);
        assert_eq!(root.new_thread.cwd, outside_path);
        assert_eq!(root.composer_menu, None);
        let (_, params) = root.fresh_start_params().unwrap();
        assert_eq!(params.cwd, outside);
        assert!(params.additional_folders.is_empty());
    });
    click(cx, "fresh-folder");
    click(cx, "fresh-folder-scratch");
    view.update(cx, |root, _| {
        assert!(root.new_thread.cwd.is_empty());
        assert_eq!(root.new_thread.workspace, None);
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("fresh-folder-label-フォルダなし").is_some());
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn acp_picker_keeps_the_model_and_effort_wire_values() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    let provider = ProviderId("devin".into());
    root.live.providers.push(hisyocode_core::agent::ProviderInfo {
        id: provider.clone(), ..root.live.providers[0].clone()
    });
    let model = Model {
        efforts: vec!["budget:3000".into()],
        effort_labels: [("budget:3000".into(), "Deep thinking".into())].into(),
        ..model("wire/model", "Example", false)
    };
    catalog(&mut root, "devin", Location::Native, vec![model.clone()]);
    root.open_new_thread().unwrap();
    root.set_fresh_folder(std::env::temp_dir().display().to_string());
    let row = ModelRow { provider: provider.clone(), model, favorite: false, recent_rank: None, recent_order_rank: None };
    root.pick_model_effort(0, &row, 0);
    let (selected_provider, params) = root.fresh_start_params().unwrap();
    assert_eq!(selected_provider, provider);
    assert_eq!(params.model.as_deref(), Some("wire/model"));
    assert_eq!(params.effort.as_deref(), Some("budget:3000"));
    assert_eq!(row.model.effort_label("budget:3000"), "Deep thinking");
}

#[test]
fn fresh_first_send_creates_one_thread_with_the_selected_model_effort_and_prompt() {
    let mut root = RootView::with_sessions(vec![]);
    root.live = fake_live();
    catalog(
        &mut root,
        "Codex",
        Location::Native,
        vec![model("gpt-6", "GPT 6", true)],
    );
    root.handle_key("ctrl-n").unwrap();
    // 空の入力欄で Enter を押しても、エラーを出さずに何もしない。
    assert_eq!(root.handle_key("enter"), Ok(()));
    assert_eq!(root.handle_key("ctrl-shift-enter"), Ok(()));
    assert!(root.last_error.is_none());
    assert!(root.new_thread.open);
    let folder = std::env::temp_dir();
    root.open_folder_picker();
    root.select_browser_folder(folder.to_str().unwrap().to_owned());
    assert!(root.live.threads.is_empty());
    root.toggle_composer_menu(ComposerMenu::Model);
    complete_model_picker_fixture(&mut root, ModelPrefs::default());
    root.composer.set_draft("選択中は送らない");
    root.handle_key("ctrl-enter").unwrap();
    assert!(root.live.threads.is_empty());
    root.composer.set_draft("");
    root.handle_key("enter").unwrap();
    assert_eq!(root.composer_menu, Some(ComposerMenu::Model));
    assert_eq!(root.focus, Focus::Composer);
    root.handle_key("tab").unwrap();
    root.handle_key("down").unwrap();
    root.handle_key("enter").unwrap();
    root.handle_key("escape").unwrap();
    assert!(root.new_thread.open);
    root.type_text("最初の質問");
    root.handle_key("enter").unwrap();

    let thread = &root.live.threads[0];
    let (_, params, _) = root
        .live
        .supervisor_handle()
        .unwrap()
        .start_meta(&thread.thread_id)
        .unwrap();
    assert_eq!(root.live.threads.len(), 1);
    assert_eq!(
        root.list.selected_session().unwrap().id.0,
        thread.thread_id.0
    );
    assert_eq!(params.cwd, folder);
    assert_eq!(params.model.as_deref(), Some("gpt-6"));
    assert_eq!(params.effort.as_deref(), Some("high"));
    assert_eq!(thread.prompt_title.as_deref(), Some("最初の質問"));
    assert!(root.composer.draft.is_empty());
    assert!(!root.new_thread.open);
}

fn complete_fresh_reservation(root: &mut RootView) {
    assert!(root.fresh_reservations.contains_key(&root.selection_revision));
    assert!(root.new_thread.open);
    assert!(root.fresh_launches.values().all(FreshLaunch::sent));
    let (name, reserve) = root.local_jobs.pop().expect("reservation should be queued");
    assert_eq!(name, "supervisor.reserve");
    std::thread::spawn(reserve).join().unwrap().unwrap()(root).unwrap();
    assert!(root.fresh_reservations.is_empty());
}

#[gpui::test]
fn fresh_launch_keeps_the_selected_permission_while_starting(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    use std::sync::Arc;

    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        let mut script = FakeScript::new("fresh-launch-permission");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![
            Arc::new(FakeAdapter::new(script)),
        ])));
        root.term_base = Some(home.path().to_owned());
        root.refresh.home = Some(home.path().to_owned());
        root.open_new_thread().unwrap();
        root.set_fresh_folder(home.path().display().to_string());
        root.set_composer_permission(PermissionMode::FullAccess);
        root.composer.set_draft("承認方法を維持");
        root.desktop_services = true;
        root
    });
    view.update(cx, |root, _| {
        root.dispatch("composer.send").unwrap();
        complete_fresh_reservation(root);
        let key = root.displayed_key().unwrap();
        assert!(matches!(&root.fresh_launches[&key].state, FreshLaunchState::Starting));
        assert_eq!(root.local_jobs.len(), 1);
        assert_eq!(root.current_permission(), PermissionMode::FullAccess);
        root.set_composer_permission(PermissionMode::AutoReview);
        assert_eq!(root.current_permission(), PermissionMode::AutoReview);
        let job = root.local_jobs.pop().unwrap().1;
        let finish = job().unwrap();
        finish(root).unwrap();
        assert_eq!(root.current_permission(), PermissionMode::AutoReview);
        assert_eq!(root.saved_thread_permission(&key), Some(PermissionMode::AutoReview));
    });

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        let mut script = FakeScript::new("fresh-launch-agy-permission");
        script.provider_id = Some("agy".into());
        root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![
            Arc::new(FakeAdapter::new(script)),
        ])));
        root.term_base = Some(home.path().to_owned());
        root.refresh.home = Some(home.path().to_owned());
        root.open_new_thread().unwrap();
        root.set_fresh_folder(home.path().display().to_string());
        root.set_composer_permission(PermissionMode::Auto);
        root.composer.set_draft("自動判定を維持");
        root.desktop_services = true;
        root
    });
    view.update(cx, |root, _| {
        root.dispatch("composer.send").unwrap();
        complete_fresh_reservation(root);
        let key = root.displayed_key().unwrap();
        assert!(matches!(&root.fresh_launches[&key].state, FreshLaunchState::Starting));
        assert_eq!(root.current_permission(), PermissionMode::Auto);
    });
}

#[gpui::test]
fn codex_queue_send_now_is_available_while_fresh_launch_is_starting(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    use std::sync::Arc;

    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut script = FakeScript::new("fresh-launch-queue-send-now");
        script.provider_id = Some("codex".into());
        let mut root = RootView::with_sessions(Vec::new());
        root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![
            Arc::new(FakeAdapter::new(script)),
        ])));
        root.term_base = Some(home.path().to_owned());
        root.refresh.home = Some(home.path().to_owned());
        root.open_new_thread().unwrap();
        root.set_fresh_folder(home.path().display().to_string());
        root.composer.set_draft("最初の質問");
        root.desktop_services = true;
        root
    });
    view.update(cx, |root, _| {
        root.dispatch("composer.send").unwrap();
        let claude = ProviderId("claude".into());
        let provider_info = root.live.providers[0].clone();
        root.live.providers.push(hisyocode_core::agent::ProviderInfo {
            id: claude.clone(),
            ..provider_info
        });
        root.new_thread.provider = Some(claude.clone());
        root.composer.set_model(None);
        assert_eq!(root.composer_provider(), Some(claude));
        root.composer.send_mode = "now".into();
        root.composer.set_draft("続きの質問");
        root.dispatch("composer.send").unwrap();
        assert!(root.fresh_reservations[&root.selection_revision][0].send_now);
        complete_fresh_reservation(root);
        let key = root.displayed_key().unwrap();
        assert!(root.codex_turn_starting(&key));
        let item = root.queue.threads[&key].items[0].clone();
        assert_eq!(item.text, "続きの質問");
        assert!(item.front);
        root.queue_selected = Some(item.id.clone());
        let (action, _) = root.queue_send_plan(&item).unwrap();
        assert_eq!(action.label(), "今すぐ送る");
        root.dispatch_with_queue_action("queue.sendNow", Some(action)).unwrap();
        assert_eq!(root.queue.threads[&key].items[0].id, item.id);
        assert!(root.queue.threads[&key].items[0].front);
        assert_eq!(root.queue_skip_reason(&key), Some("starting"));
    });
}

#[gpui::test]
fn fresh_launch_send_now_survives_completion_and_steers_once(cx: &mut gpui::TestAppContext) {
    check_fresh_send_now(cx, false);
}

#[gpui::test]
fn fresh_launch_send_now_wakes_when_turn_starts_after_launch_returns(cx: &mut gpui::TestAppContext) {
    check_fresh_send_now(cx, true);
}

fn check_fresh_send_now(cx: &mut gpui::TestAppContext, late_turn: bool) {
    use hisyocode_core::agent::{AgentEvent, ApprovalKind, ApprovalRequest, FakeAdapter, FakeRule, FakeScript, SessionStatus, TurnOutcome};
    use hisyocode_core::session::TurnStatus;
    use std::sync::{Arc, mpsc};

    let home = tempfile::tempdir().unwrap();
    let other = super::super::super::test_session("h-other", "別の会話", TurnStatus::Completed);
    let other_key = ThreadKey::of(&other);
    let (view, cx) = cx.add_window_view(|_, cx| {
        let mut script = FakeScript::new("fresh-launch-send-now-race");
        script.provider_id = Some("codex".into());
        script.rules.push(FakeRule {
            text: "最初の質問".into(),
            events: vec![
                AgentEvent::TurnStarted { turn_id: "initial".into() },
                AgentEvent::Approval { request: ApprovalRequest {
                    id: "hold-initial".into(), turn_id: "initial".into(), item_id: None,
                    kind: ApprovalKind::Other { summary: "keep first turn open".into() },
                    detail: None, reason: None, diff: None,
                } },
            ],
        });
        let mut root = RootView::with_sessions(vec![other]);
        root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![
            Arc::new(FakeAdapter::new(script)),
        ])));
        crate::root::startup::start_agent_job_wakeup(&mut root, cx);
        root.term_base = Some(home.path().to_owned());
        root.refresh.home = Some(home.path().to_owned());
        root.open_new_thread().unwrap();
        root.set_fresh_folder(home.path().display().to_string());
        root.composer.set_draft("最初の質問");
        root.desktop_services = true;
        root
    });
    let (key, initial_id, other_key) = view.update(cx, |root, _| {
        root.dispatch("composer.send").unwrap();
        root.composer.send_mode = "queue".into();
        root.composer.set_draft("今すぐ送る指示");
        root.dispatch("composer.send").unwrap();
        complete_fresh_reservation(root);
        let key = root.displayed_key().unwrap();
        let urgent = root.queue.threads[&key].items[0].clone();
        assert!(!urgent.front);
        let ordinary = root.queue.enqueue(key.clone(), "通常キュー", 2).unwrap();
        root.queue_selected = Some(urgent.id.clone());
        let (action, _) = root.queue_send_plan(&urgent).unwrap();
        assert_eq!(action.label(), "今すぐ送る");
        root.dispatch_with_queue_action("queue.sendNow", Some(action)).unwrap();
        assert!(root.queue.threads[&key].items[0].front);
        assert_eq!(root.queue_skip_reason(&key), Some("starting"));
        let initial_id = ThreadId(root.fresh_launches[&key].preview.id.0.clone());
        root.select_key(&other_key);
        assert_eq!(root.displayed_key().as_ref(), Some(&other_key));
        root.composer.set_draft("移動後の下書き");
        assert_eq!(root.queue.threads[&key].items[1].id, ordinary.id);
        (key, initial_id, other_key.clone())
    });

    let (event_tx, event_rx) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = std::sync::Mutex::new(wait);
    let (start, supervisor) = view.update(cx, |root, _| {
        let supervisor = root.live.supervisor_handle().unwrap();
        supervisor.subscribe(Arc::new(move |record| {
            // The adapter can return before the pump has applied TurnStarted.
            if late_turn && matches!(record.event, AgentEvent::Item { .. }) {
                let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
            }
            if matches!(record.event, AgentEvent::Approval { .. } | AgentEvent::Item { .. } | AgentEvent::Warning { .. } | AgentEvent::TurnCompleted { .. }) {
                let _ = event_tx.send(record.event.clone());
            }
        }));
        let job = root.local_jobs.pop().unwrap().1;
        (job, supervisor)
    });
    let mut finish = Some(start().unwrap());
    if late_turn {
        view.update(cx, |root, _| finish.take().unwrap()(root).unwrap());
        assert_eq!(supervisor.status(&initial_id), Some(SessionStatus::Idle));
        view.update(cx, |root, cx| {
            // A regular queue tick can run between turn/start and turn/started.
            root.flush_queue_background(cx);
            assert!(!root.refresh.queue_sending.contains_key(&key), "sent a second turn/start");
            assert!(root.codex_turn_starting(&key));
            assert_eq!(root.queue.list(&key).len(), 2);
        });
        release.send(()).unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        assert!(std::time::Instant::now() < deadline, "initial turn did not reach its approval");
        if matches!(event_rx.recv_timeout(Duration::from_millis(50)), Ok(AgentEvent::Approval { .. })) { break; }
    }
    view.update(cx, |root, cx| {
        if let Some(finish) = finish { finish(root).unwrap(); }
        assert!(root.fresh_launches[&key].sent());
        root.live.refresh();
        assert_eq!(root.displayed_key().as_ref(), Some(&other_key));
        assert_eq!(root.composer.draft, "移動後の下書き");
        cx.notify();
    });
    cx.run_until_parked();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut steered = 0;
    while steered == 0 {
        assert!(std::time::Instant::now() < deadline, "send-now prompt was not steered");
        match event_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(AgentEvent::Warning { message }) if message == "今すぐ送る指示" => steered += 1,
            Ok(AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }) => panic!("send now interrupted the first turn"),
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(error) => panic!("fake event stream closed: {error}"),
        }
    }
    assert!(supervisor.status(&initial_id).is_some_and(|status| matches!(status, SessionStatus::WaitingApproval | SessionStatus::Running)));
    view.update(cx, |root, _| super::super::refresh::wait_agent_jobs(root));
    for event in event_rx.try_iter() {
        match event {
            AgentEvent::Warning { message } if message == "今すぐ送る指示" => steered += 1,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. } => panic!("send now interrupted the first turn"),
            _ => {}
        }
    }
    assert_eq!(steered, 1, "send-now prompt must be steered exactly once");
    view.update(cx, |root, _| {
        assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["通常キュー"]);
        assert!(root.fresh_launches[&key].sent());
    });
}

#[gpui::test]
fn codex_send_now_during_reconnect_keeps_the_queue_item_first(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::TurnStatus;
    use std::sync::mpsc;

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut session = super::super::super::test_session("h-codex-reconnect", "再開中", TurnStatus::Completed);
        session.agent = hisyocode_core::session::AgentKind::Codex;
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.live = fake_live();
        root.desktop_services = true;
        let (_done, reconnecting) = mpsc::channel();
        root.refresh.reconnecting.insert(key, crate::root::refresh::ThreadJob(reconnecting));
        root
    });
    view.update(cx, |root, _| {
        let key = root.selected_key().unwrap();
        root.composer.send_mode = "now".into();
        root.composer.set_draft("再開後に先に送る");
        root.dispatch("composer.send").unwrap();
        let items = &root.queue.threads[&key].items;
        assert_eq!(items.len(), 1);
        assert!(items[0].front);
        assert_eq!(root.queue_send_plan(&items[0]).unwrap().0.label(), "今すぐ送る");
    });
}

#[gpui::test]
fn fresh_launch_permission_changes_reach_start_and_live(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{Adapter, AgentError, AgentEvent, Availability, Capabilities, FakeAdapter, FakeScript, Live, PromptPart};
    use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}, mpsc};

    #[derive(Default)]
    struct Calls {
        starts: Vec<PermissionMode>,
        changes: Vec<PermissionMode>,
    }
    struct RecordingAdapter {
        inner: FakeAdapter,
        calls: Arc<Mutex<Calls>>,
        fail_first_start: bool,
        start_count: AtomicUsize,
    }
    struct RecordingLive {
        inner: Box<dyn Live>,
        calls: Arc<Mutex<Calls>>,
    }
    impl Adapter for RecordingAdapter {
        fn id(&self) -> ProviderId { self.inner.id() }
        fn capabilities(&self) -> Capabilities { self.inner.capabilities() }
        fn probe(&self) -> Availability { self.inner.probe() }
        fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            self.calls.lock().unwrap().starts.push(params.permission_mode.clone());
            if self.fail_first_start && self.start_count.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(AgentError::Rejected { message: "first start fails".into() });
            }
            Ok(Box::new(RecordingLive { inner: self.inner.start(params, events)?, calls: self.calls.clone() }))
        }
    }
    impl Live for RecordingLive {
        fn native_session_id(&self) -> Option<String> { self.inner.native_session_id() }
        fn supports_images(&self) -> bool { self.inner.supports_images() }
        fn send(&self, text: &str) -> Result<(), AgentError> { self.inner.send(text) }
        fn send_prompt_with_options(&self, parts: &[PromptPart], options: &TurnOptions) -> Result<(), AgentError> {
            self.inner.send_prompt_with_options(parts, options)
        }
        fn steer(&self, text: &str) -> Result<(), AgentError> { self.inner.steer(text) }
        fn interrupt(&self) -> Result<(), AgentError> { self.inner.interrupt() }
        fn respond(&self, id: &str, decision: ApprovalDecision) -> Result<(), AgentError> { self.inner.respond(id, decision) }
        fn stop(&self) -> Result<(), AgentError> { self.inner.stop() }
        fn set_permission_mode(&self, mode: &PermissionMode) -> Result<(), AgentError> {
            self.calls.lock().unwrap().changes.push(mode.clone());
            Ok(())
        }
    }

    let home = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Calls::default()));
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        let mut script = FakeScript::new("recording-fresh-launch");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(RecordingAdapter {
            inner: FakeAdapter::new(script), calls: calls.clone(), fail_first_start: false,
            start_count: AtomicUsize::new(0),
        })])));
        root.term_base = Some(home.path().to_owned());
        root.refresh.home = Some(home.path().to_owned());
        root.open_new_thread().unwrap();
        root.set_fresh_folder(home.path().display().to_string());
        root.set_composer_permission(PermissionMode::FullAccess);
        root.composer.set_draft("起動中に承認方法を変更");
        root.desktop_services = true;
        root
    });
    view.update(cx, |root, _| {
        root.dispatch("composer.send").unwrap();
        complete_fresh_reservation(root);
        let key = root.displayed_key().unwrap();
        assert!(matches!(&root.fresh_launches[&key].state, FreshLaunchState::Starting));
        root.set_composer_permission(PermissionMode::AutoReview);
        let job = root.local_jobs.pop().unwrap().1;
        job().unwrap()(root).unwrap();
        assert_eq!(calls.lock().unwrap().starts, [PermissionMode::FullAccess]);
        assert!(calls.lock().unwrap().changes.is_empty());
        let remote = root.take_remote_job().unwrap();
        remote().unwrap()(root).unwrap();
        assert_eq!(calls.lock().unwrap().changes, [PermissionMode::AutoReview]);
    });

    let calls_retry = Arc::new(Mutex::new(Calls::default()));
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        let mut script = FakeScript::new("failed-fresh-launch");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(RecordingAdapter {
            inner: FakeAdapter::new(script), calls: calls_retry.clone(), fail_first_start: true,
            start_count: AtomicUsize::new(0),
        })])));
        root.term_base = Some(home.path().to_owned());
        root.refresh.home = Some(home.path().to_owned());
        root.open_new_thread().unwrap();
        root.set_fresh_folder(home.path().display().to_string());
        root.set_composer_permission(PermissionMode::FullAccess);
        root.composer.set_draft("失敗後に承認方法を変更");
        root.desktop_services = true;
        root
    });
    view.update(cx, |root, _| {
        root.dispatch("composer.send").unwrap();
        complete_fresh_reservation(root);
        let key = root.displayed_key().unwrap();
        let job = root.local_jobs.pop().unwrap().1;
        job().unwrap()(root).unwrap();
        assert!(matches!(&root.fresh_launches[&key].state, FreshLaunchState::Failed { .. }));
        root.set_composer_permission(PermissionMode::AutoReview);
        root.retry_local_fresh(key.clone(), false).unwrap();
        let job = root.local_jobs.pop().unwrap().1;
        job().unwrap()(root).unwrap();
        assert_eq!(calls_retry.lock().unwrap().starts, [PermissionMode::FullAccess, PermissionMode::AutoReview]);
    });
}

#[gpui::test]
fn local_scratch_fresh_send_shows_preview_then_hands_off_the_same_selected_thread(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{Adapter, AgentError, AgentEvent, FakeAdapter, ItemKind, Live, PromptPart};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    struct QueueAdapter(FakeAdapter);
    struct QueueLive(Box<dyn Live>);

    impl Adapter for QueueAdapter {
        fn id(&self) -> ProviderId { self.0.id() }
        fn capabilities(&self) -> Capabilities { self.0.capabilities() }
        fn probe(&self) -> Availability { self.0.probe() }
        fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            Ok(Box::new(QueueLive(self.0.start(params, events)?)))
        }
    }

    impl Live for QueueLive {
        fn native_session_id(&self) -> Option<String> { self.0.native_session_id() }
        fn supports_images(&self) -> bool { self.0.supports_images() }
        fn send(&self, text: &str) -> Result<(), AgentError> { self.0.send(text) }
        fn send_prompt_with_options(&self, parts: &[PromptPart], _: &TurnOptions) -> Result<(), AgentError> {
            self.0.send_prompt(parts)
        }
        fn steer(&self, text: &str) -> Result<(), AgentError> { self.0.steer(text) }
        fn interrupt(&self) -> Result<(), AgentError> { self.0.interrupt() }
        fn respond(&self, id: &str, decision: ApprovalDecision) -> Result<(), AgentError> { self.0.respond(id, decision) }
        fn stop(&self) -> Result<(), AgentError> { self.0.stop() }
    }

    let image = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/logo-32.png");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        let mut script = FakeScript::new("fresh-launch");
        script.provider_id = Some("codex".into());
        script.capabilities.images = true;
        root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![
            Arc::new(QueueAdapter(FakeAdapter::new(script))),
        ])));
        root.open_new_thread().unwrap();
        root.new_thread.cwd.clear();
        root.fill.prefs.last_folder = None;
        root.composer.set_draft("最初の質問");
        root.composer.attach(&image).unwrap();
        root.remember_fresh_choice();
        root.desktop_services = true;
        root
    });
    let (key, supervisor, scratch_path) = view.update(cx, |root, cx| {
        root.dispatch("composer.send").unwrap();
        root.composer.set_draft("続きの質問です");
        root.dispatch("composer.send").unwrap();
        complete_fresh_reservation(root);
        let key = root.displayed_key().unwrap();
        assert!(!root.new_thread.open);
        assert!(root.visible_sidebar_keys().contains(&key));
        assert_eq!(root.local_jobs.len(), 1);
        assert!(root.composer.draft.is_empty());
        assert!(root.composer.attachments.is_empty());
        let session = root.transcript_session().unwrap();
        assert_eq!(session.title.as_deref(), Some("最初の質問"));
        let scratch_path = session.cwd.as_ref().unwrap().clone();
        assert!(hisyocode_core::git::worktrees::is_scratch_path_str(&scratch_path.display().to_string()));
        assert!(scratch_path.is_dir());
        assert_eq!(root.fill.prefs.last_folder, None);
        assert!(root.recent_folders().is_empty());
        assert_eq!(workspaces::folder_name(&scratch_path.display().to_string()), "一時作業");
        let (group, label) = super::super::super::sidebar_index::SidebarRequest::capture(root)
            .group(&key, Some(session), &Location::Native, None);
        assert_eq!(group, "folder:local:native:scratch");
        assert_eq!(label, "一時作業");
        let prompt = &root.pending_prompts[&key][0];
        assert!(matches!(&prompt.item, TurnItem::UserMessage { text } if text == "最初の質問"));
        assert_eq!(prompt.images, [image]);
        let supervisor = root.live.supervisor_handle().unwrap();
        assert!(supervisor.list().is_empty());
        cx.notify();
        (key, supervisor, scratch_path)
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("fresh-starting").is_some());
    assert!(cx.debug_bounds("user-message-bubble").is_some());
    assert!(cx.debug_bounds("pending-user-message").is_some());
    assert!(cx.debug_bounds("transcript-attachment-thumb").is_some());

    let (completed, events) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |record| {
        if matches!(&record.event, AgentEvent::Item { kind: ItemKind::UserMessage, .. } | AgentEvent::TurnCompleted { .. }) {
            let _ = completed.send(record.event.clone());
        }
    }));
    let start = view.update(cx, |root, cx| {
        assert_eq!(root.composer.send_mode, "now");
        assert_eq!(root.queue.list(&key)[0].text, "続きの質問です");
        assert!(root.composer.draft.is_empty());
        root.flush_queue_background(cx);
        assert!(root.refresh.queue_sending.is_empty());
        root.local_jobs.pop().unwrap().1
    });
    let finish = start().unwrap();
    assert!(matches!(events.recv_timeout(Duration::from_secs(2)).unwrap(),
        AgentEvent::Item { text, .. } if text == "最初の質問"));
    assert!(matches!(events.recv_timeout(Duration::from_secs(2)).unwrap(), AgentEvent::TurnCompleted { .. }));
    view.update(cx, |root, cx| {
        finish(root).unwrap();
        let info = supervisor.list().pop().unwrap();
        assert_eq!(root.displayed_key().as_ref(), Some(&key));
        assert_eq!(root.transcript_session().unwrap().id.0, info.thread_id.0);
        assert_eq!(PathBuf::from(&root.live.cwd), scratch_path);
        assert_eq!(root.list.sessions.len(), 1);
        assert!(root.fresh_launches[&key].sent());
        root.live.refresh();
        root.flush_queue_background(cx);
        assert!(root.refresh.queue_sending.contains_key(&key), "{info:?}");
        cx.notify();
    });
    cx.run_until_parked();
    assert!(matches!(events.recv_timeout(Duration::from_secs(2)).unwrap(),
        AgentEvent::Item { text, .. } if text == "続きの質問です"));
    view.update(cx, |root, _| {
        super::super::refresh::wait_agent_jobs(root);
        assert!(root.queue.list(&key).is_empty());
        assert_eq!(root.displayed_key().as_ref(), Some(&key));
        assert!(root.fresh_launches.get(&key).is_some_and(|launch| launch.sent()));
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("user-message-bubble").is_some());
    let second_scratch = view.update(cx, |root, _| {
        root.open_new_thread().unwrap();
        assert!(root.new_thread.cwd.is_empty());
        assert_eq!(root.fill.prefs.last_folder, None);
        root.composer.set_draft("別の相談");
        root.dispatch("composer.send").unwrap();
        complete_fresh_reservation(root);
        let path = root.transcript_session().unwrap().cwd.as_ref().unwrap().clone();
        assert!(hisyocode_core::git::worktrees::is_scratch_path_str(&path.display().to_string()));
        assert_ne!(path, scratch_path);
        assert!(path.is_dir());
        assert_eq!(root.fill.prefs.last_folder, None);
        path
    });
    std::fs::remove_dir_all(scratch_path).unwrap();
    std::fs::remove_dir_all(second_scratch).unwrap();
}

#[gpui::test]
fn failed_local_fresh_start_restores_the_first_draft_in_its_thread(cx: &mut gpui::TestAppContext) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.live = fake_live();
        root.open_new_thread().unwrap();
        root.set_fresh_folder(std::env::temp_dir().display().to_string());
        root.composer.set_draft("最初の質問");
        root.composer.attach(&path).unwrap();
        root.remember_fresh_choice();
        root.desktop_services = true;
        root
    });
    view.update(cx, |root, cx| {
        root.dispatch("composer.send").unwrap();
        complete_fresh_reservation(root);
        let key = root.displayed_key().unwrap();
        root.composer.set_draft("キューで待つ質問");
        root.dispatch("composer.send").unwrap();
        root.composer.set_draft("編集中");
        root.queue_edit().unwrap();
        root.composer.set_draft("キューの編集後");
        root.live.supervisor_handle().unwrap().shutdown();
        let job = root.local_jobs.pop().unwrap().1;
        job().unwrap()(root).unwrap();
        assert_eq!(root.displayed_key(), Some(key.clone()));
        assert_eq!(root.composer.draft, "キューの編集後");
        root.queue_apply_edit().unwrap();
        assert_eq!(root.composer.draft, "最初の質問\n\n編集中");
        assert_eq!(root.composer.attachments[0].path, path);
        assert!(root.fresh_launch_failed(&key));
        assert!(!root.new_thread.open);
        assert_eq!(root.queue.list(&key)[0].text, "キューの編集後");
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("fresh-start-error").is_some());
    assert!(cx.debug_bounds("fresh-starting").is_none());
    assert!(cx.debug_bounds("user-message-bubble").is_none());
}
