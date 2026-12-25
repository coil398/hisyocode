use super::*;

#[test]
fn provider_logout_finished_queues_reprobe() {
    let mut settings = Settings::new();
    let location = hisyocode_core::agent::location::Location::Native;
    settings.provider_logout_terminals.insert(7, (hisyocode_core::providers::provider_login::ProviderLogin::OpenCode, location.clone()));
    assert!(settings.provider_logout_finished(7));
    assert_eq!(settings.provider_logout_reprobes, vec![(hisyocode_core::providers::provider_login::ProviderLogin::OpenCode, location)]);
    assert!(!settings.provider_logout_finished(7));
}

#[test]
fn debug_redacts_share_url() {
    let temp = tempfile::tempdir().unwrap();
    let mut s = Settings::with_pairing_file(temp.path().join("pairing"));
    s.link_url = Some("http://127.0.0.1:17475/#link=secret-ticket".into());
    let text = format!("{s:?}");
    assert!(text.contains("[redacted]"));
    assert!(!text.contains("secret-ticket"));
}

#[test]
fn first_run_enables_network_connection_at_startup() {
    let temp = tempfile::tempdir().unwrap();
    let s = Settings::with_pairing_file(temp.path().join("pairing"));
    assert!(s.lan && s.connection_enabled());
    assert_eq!(select_address(&["100.100.0.1".into(), "192.168.0.10".into()], None), 0);
}

#[test]
fn select_lan_saves_address_across_interface_reordering() {
    let temp = tempfile::tempdir().unwrap();
    let pairing = temp.path().join("pairing");
    let mut s = Settings::with_pairing_file(pairing.clone());
    s.lan = true;
    s.connection.lan = true;
    s.lan_ips = vec!["192.168.0.10".into(), "192.168.0.11".into()];
    s.selected_lan = 0;
    s.select_lan(1, Supervisor::new(vec![]));
    let (theme, _, connection) = Settings::startup_preferences(&pairing);
    let restored = Settings::from_startup(pairing, theme, vec![
        "100.100.0.1".into(), "192.168.0.11".into(), "192.168.0.10".into(),
    ], connection);
    assert!(restored.lan);
    assert_eq!(restored.share_host().as_deref(), Some("192.168.0.11"));
}

#[test]
fn select_lan_ignored_when_this_computer_only() {
    let temp = tempfile::tempdir().unwrap();
    let mut s = Settings::with_pairing_file(temp.path().join("pairing"));
    s.lan = false;
    s.lan_ips = vec!["192.0.2.10".into(), "192.0.2.11".into()];
    s.selected_lan = 0;
    s.select_lan(1, Supervisor::new(vec![]));
    assert_eq!(s.selected_lan, 0);
    assert!(s.connection.address.is_none());
}

#[test]
fn toggle_lan_changes_bind_when_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let mut s = Settings::with_pairing_file(temp.path().join("pairing"));
    assert!(s.lan);
    s.toggle_lan(Supervisor::new(vec![]));
    assert!(!s.lan);
    assert_eq!(s.share_host().as_deref(), Some("127.0.0.1"));
    s.toggle_lan(Supervisor::new(vec![]));
    assert!(s.lan);
    assert_eq!(s.share_host(), s.lan_ips.get(s.selected_lan).cloned());
}

#[test]
fn disabling_startup_connection_persists_and_prevents_restore() {
    let temp = tempfile::tempdir().unwrap();
    let pairing = temp.path().join("pairing");
    let mut settings = Settings::with_pairing_file(pairing.clone());
    assert!(settings.connection_enabled());
    settings.set_autostart(false);
    let restored = Settings::with_pairing_file(pairing);
    assert!(!restored.connection_enabled());
    let mut restored = restored;
    restored.restore_connection(Supervisor::new(vec![]));
    assert!(restored.server_transition.is_none());
}

#[test]
fn default_address_prefers_tailnet_unless_an_address_is_selected() {
    let ips = vec!["100.100.0.1".into(), "192.168.0.11".into()];
    assert_eq!(select_address(&ips, None), 0);
    assert_eq!(select_address(&ips, Some("100.100.0.1")), 0);
    assert_eq!(select_address(&ips, Some("192.168.0.11")), 1);
    assert_eq!(select_address(&["192.168.0.11".into(), "192.168.0.12".into()], None), 0);
}

#[test]
fn adding_tailnet_keeps_healthy_lan_listener() {
    let ips = vec!["100.100.0.1".into(), "192.168.0.11".into()];
    assert_eq!(
        network_selection(&ips, None, Some("192.168.0.11"), true, false),
        (1, NetworkAction::Keep),
    );
}

#[test]
fn late_tailnet_https_preserves_the_lan_share_origin() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::with_pairing_file(temp.path().join("pairing"));
    settings.lan = true;
    settings.lan_ips = vec!["192.168.0.11".into(), "100.100.0.1".into()];
    settings.selected_lan = 0;
    settings.port = Some(DEFAULT_PORT);
    settings.server = Some(Server {
        stop: Arc::default(), thread: None, share_codes: None, serve: Arc::default(),
        https_origin: Some("https://host.test.ts.net".into()), supervisor: None,
        has_loopback: true, late_serve_attempt: None, late_serve_starting: false,
    });
    assert!(settings.supports_mcp_https());
    assert_eq!(settings.share_origin().as_deref(), Some("http://192.168.0.11:17475"));
    settings.selected_lan = 1;
    assert_eq!(settings.share_origin().as_deref(), Some("https://host.test.ts.net"));
    settings.lan = false;
    assert!(!settings.supports_mcp_https());
}

#[test]
fn automatic_listener_rebinds_only_when_it_loses_its_address_and_has_a_replacement() {
    let ips = vec!["192.168.0.12".into()];
    assert_eq!(
        network_selection(&ips, None, Some("192.168.0.11"), true, false),
        (ips.len(), NetworkAction::Rebind),
    );
    assert_eq!(
        network_selection(&[], None, Some("192.168.0.11"), true, false),
        (0, NetworkAction::Keep),
    );
    assert_eq!(
        network_selection(&ips, None, Some("192.168.0.11"), false, false),
        (ips.len(), NetworkAction::Keep),
    );
}

#[test]
fn pinned_tailnet_does_not_move_to_lan_when_it_disappears() {
    let ips = vec!["192.168.0.11".into()];
    let preferred = Some("100.100.0.1");
    assert_eq!(
        network_selection(&ips, preferred, preferred, true, false),
        (ips.len(), NetworkAction::Keep),
    );
    assert_eq!(
        network_selection(&ips, preferred, None, true, true),
        (ips.len(), NetworkAction::Keep),
    );
    let ips = vec!["192.168.0.11".into(), "100.100.0.1".into()];
    assert_eq!(network_selection(&ips, preferred, None, true, true), (1, NetworkAction::Resume));
}

#[test]
fn late_address_only_resumes_an_armed_autostart() {
    let ips = vec!["192.168.0.11".into()];
    assert_eq!(network_selection(&[], None, None, true, true), (0, NetworkAction::Keep));
    assert_eq!(network_selection(&ips, None, None, true, true), (0, NetworkAction::Resume));
    assert_eq!(network_selection(&ips, None, None, true, false), (0, NetworkAction::Keep));
    assert_eq!(network_selection(&ips, None, None, false, true), (0, NetworkAction::Keep));
}

#[test]
fn manual_stop_clears_late_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::with_pairing_file(temp.path().join("pairing"));
    settings.resume_when_address_ready = true;
    settings.stop_background();
    assert!(!settings.resume_when_address_ready);
    settings.resume_when_address_ready = true;
    settings.set_autostart(false);
    assert!(!settings.resume_when_address_ready);
}

#[test]
fn a_failed_address_read_keeps_the_previous_addresses() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::with_pairing_file(temp.path().join("pairing"));
    settings.lan = true;
    assert!(settings.finish_network_probe(Ok(vec!["192.0.2.7".into()]), None));
    assert!(!settings.finish_network_probe(Err("失敗".into()), None));
    assert_eq!(settings.lan_ips, ["192.0.2.7"]);
    assert!(settings.finish_network_probe(Ok(Vec::new()), None));
    assert!(settings.lan_ips.is_empty());
}

#[gpui::test]
fn checking_providers_again_keeps_the_known_status(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::{agent::location::Location, providers::provider_status::{AuthState, ProviderStatus}};
    // 実在しない場所を調べさせ、手元の CLI を動かさない。
    let location = Location::Wsl { distro: "hisyocode-test".into() };
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(Vec::new());
        root.live.locations = vec![location.clone()];
        root.settings.provider_status = [location.clone(), Location::Native].into_iter()
            .map(|location| ("Claude", location.clone(), Some(ProviderStatus {
                provider: "Claude".into(), location, installed: Some(true), version: Some("1.2.3".into()),
                auth: AuthState::Authenticated, message: String::new(),
            }))).collect();
        root
    });
    let known = |root: &RootView| root.settings.provider_status.iter()
        .find(|(name, place, _)| *name == "Claude" && *place == location)
        .and_then(|(_, _, status)| status.as_ref()).and_then(|status| status.version.clone());
    view.update(cx, |root, cx| {
        root.refresh_provider_status(cx);
        assert_eq!(known(root).as_deref(), Some("1.2.3"));
        assert!(root.settings.provider_status.iter().all(|(_, place, _)| *place == location), "無くなった場所は消す");
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.settings.provider_status_loading, 0);
        // wsl.exe がある環境（Windows と WSL）では、無い場所を「未導入」と答える。ほかでは確認できず、前の値が残る。
        if !cfg!(windows) && std::env::var_os("WSL_DISTRO_NAME").is_none() {
            assert_eq!(known(root).as_deref(), Some("1.2.3"));
        }
    });
}

#[test]
fn startup_waits_for_tailnet_instead_of_using_available_lan() {
    let mut snapshots = [
        vec!["192.168.0.11".into()],
        vec!["192.168.0.11".into(), "100.100.0.1".into()],
    ].into_iter();
    let stop = AtomicBool::new(false);
    let (ips, selected) = wait_for_listen_ips(
        true, Some("100.100.0.1"), STARTUP_ADDRESS_WAIT, &stop,
        || snapshots.next().expect("read beyond the first available tailnet address"),
    ).unwrap();
    assert_eq!(ips[selected], "100.100.0.1");
    assert_eq!(snapshots.next(), None);
}

#[test]
fn startup_recovers_when_any_address_appears_without_a_preference() {
    let mut snapshots = [vec![], vec!["192.168.0.11".into()]].into_iter();
    let stop = AtomicBool::new(false);
    let (ips, selected) = wait_for_listen_ips(
        true, None, STARTUP_ADDRESS_WAIT, &stop,
        || snapshots.next().expect("read beyond the first available address"),
    ).unwrap();
    assert_eq!(ips[selected], "192.168.0.11");
    assert_eq!(snapshots.next(), None);
}

#[test]
fn no_available_address_times_out_without_falling_back_from_tailnet() {
    let mut reads = 0;
    let stop = AtomicBool::new(false);
    let result = wait_for_listen_ips(
        true, Some("100.100.0.1"), Duration::ZERO, &stop,
        || { reads += 1; vec!["192.168.0.11".into()] },
    );
    assert_eq!(result, Err("選んだ IP が使えません"));
    assert_eq!(reads, 1, "manual start does not retry");
}

#[test]
fn startup_wait_stops_without_reading_again() {
    let mut reads = 0;
    let stop = AtomicBool::new(false);
    let result = wait_for_listen_ips(true, None, STARTUP_ADDRESS_WAIT, &stop, || {
        reads += 1;
        stop.store(true, Ordering::SeqCst);
        vec![]
    });
    assert_eq!(result, Err("接続サーバーを停止しました"));
    assert_eq!(reads, 1);
}

#[test]
fn loopback_autostart_does_not_wait_for_the_preferred_address() {
    let stop = AtomicBool::new(false);
    let (ips, selected) = wait_for_listen_ips(
        false, Some("100.100.0.1"), STARTUP_ADDRESS_WAIT, &stop, Vec::new,
    ).unwrap();
    assert_eq!(server_host(false, &ips, selected), Some("127.0.0.1"));
}

#[test]
fn disabling_autostart_cancels_only_the_pending_automatic_start() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::with_pairing_file(temp.path().join("pairing"));
    for automatic in [true, false] {
        let stop = Arc::new(AtomicBool::new(false));
        let (_worker, result) = mpsc::channel();
        settings.server_transition = Some(ServerTransition::Starting {
            address_wait: if automatic { STARTUP_ADDRESS_WAIT } else { Duration::ZERO },
            stop: stop.clone(), serve: Arc::default(), retry_supervisor: Supervisor::new(vec![]),
            port: DEFAULT_PORT, result,
        });
        settings.set_autostart(false);
        assert_eq!(stop.load(Ordering::SeqCst), automatic);
    }
}

#[test]
fn select_lan_restarts_server_with_the_new_address() {
    let temp = tempfile::tempdir().unwrap();
    let mut s = Settings::with_pairing_file(temp.path().join("pairing"));
    s.lan = true;
    s.lan_ips = vec!["192.0.2.10".into(), "192.0.2.11".into()];
    s.selected_lan = 0;
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread = std::thread::spawn(move || while !thread_stop.load(Ordering::SeqCst) { std::thread::yield_now(); });
    s.server = Some(Server {
        stop, thread: Some(thread), share_codes: None, serve: Arc::default(), https_origin: None,
        supervisor: None, has_loopback: false, late_serve_attempt: None, late_serve_starting: false,
    });
    s.select_lan(1, Supervisor::new(vec![]));
    assert_eq!(s.selected_lan, 1);
    assert!(matches!(s.server_transition, Some(ServerTransition::Stopping(_))));
    let deadline = Instant::now() + LISTEN_WAIT;
    while matches!(s.server_transition, Some(ServerTransition::Stopping(_))) {
        s.poll_server();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(matches!(s.server_transition, Some(ServerTransition::Starting { .. })));
    s.stop_background();
    while s.server_transition.is_some() {
        s.poll_server();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!s.is_running());
}

#[test]
fn own_mcp_tokens_survive_a_restart_until_they_are_revoked() {
    use hisyocode_server::mcp::mcp_auth::{Authorization, Scope};

    let home = tempfile::tempdir().unwrap();
    let now = std::time::SystemTime::now();
    let tokens = |auth: &Authorization, in_use| Settings::own_mcp_tokens(home.path(), auth, in_use, now).unwrap();
    let first = tokens(&Authorization::persisted(home.path()), false);
    // アプリを開き直しても、動いているエージェントが持つトークンを使い続ける。
    let auth = Authorization::persisted(home.path());
    for in_use in [true, false] {
        assert_eq!(tokens(&auth, in_use), first);
    }
    assert!(auth.renew_bearer(&first.0, Scope::Supervised, now).unwrap());
    assert!(auth.renew_bearer(&first.1, Scope::Full, now).unwrap());

    // トークンを控えていない前の版から更新しても、動作中のものは消さない。
    std::fs::remove_file(home.path().join(".hisyocode/mcp-agent-tokens.json")).unwrap();
    let updated = tokens(&auth, true);
    assert_ne!(updated, first);
    assert!(auth.renew_bearer(&first.1, Scope::Full, now).unwrap());
    assert_eq!(auth.grants(now).unwrap().len(), 4);
    assert_eq!(tokens(&auth, true), updated);
    let idle = tokens(&auth, false);
    assert_eq!(auth.grants(now).unwrap().len(), 2, "tokens go away once nothing runs with them");

    let revoked = auth.grants(now).unwrap().into_iter().find(|grant| grant.scope == Scope::Full).unwrap();
    auth.revoke(&revoked.id).unwrap();
    let next = tokens(&auth, false);
    assert_ne!(next.1, idle.1);
    assert!(auth.renew_bearer(&next.1, Scope::Full, now).unwrap());
    assert_eq!(auth.grants(now).unwrap().len(), 2);
}

#[test]
fn stopping_a_listener_without_loopback_keeps_the_mcp_endpoint_of_another_app() {
    use hisyocode_core::agent::supervisor_rpc::SupervisorCall;

    for has_loopback in [false, true] {
        let cleared = Arc::new(AtomicBool::new(false));
        let seen = cleared.clone();
        let supervisor = Supervisor::resident(move |call, _| {
            if matches!(call, SupervisorCall::SetMcpEndpoint { endpoint: None }) { seen.store(true, Ordering::SeqCst); }
            Ok(serde_json::json!({"Ok": null}))
        }).unwrap();
        Server {
            stop: Arc::default(), thread: None, share_codes: None, serve: Arc::default(), https_origin: None,
            supervisor: Some(supervisor), has_loopback, late_serve_attempt: None, late_serve_starting: false,
        }.shutdown().unwrap();
        assert_eq!(cleared.load(Ordering::SeqCst), has_loopback);
    }
}

#[test]
fn stopping_drops_a_late_successful_start_and_waits_before_restarting() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::with_pairing_file(temp.path().join("pairing"));
    let stop = Arc::new(AtomicBool::new(false));
    let (started, result) = mpsc::channel();
    settings.server_transition = Some(ServerTransition::Starting {
        address_wait: Duration::ZERO, stop: stop.clone(), serve: Arc::default(),
        retry_supervisor: Supervisor::new(vec![]), port: 17475, result,
    });
    settings.stop_background();
    assert!(stop.load(Ordering::SeqCst));
    started.send(Ok(StartedServer {
        server: Server {
            stop, thread: None, share_codes: None, serve: Arc::default(), https_origin: None,
            supervisor: None, has_loopback: true, late_serve_attempt: None, late_serve_starting: false,
        },
        addr: "127.0.0.1:17475".into(),
        port: 17475,
        ips: Vec::new(),
        selected_lan: 0,
        https_auth_origin: None, mcp_endpoint_error: None,
    })).ok().unwrap();
    assert!(settings.poll_server());
    assert!(!settings.is_running());
    assert!(settings.phone_url().is_none());
    assert!(matches!(settings.server_transition, Some(ServerTransition::Stopping(_))));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !settings.poll_server() {
        assert!(std::time::Instant::now() < deadline, "shutdown did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(settings.status, "停止中");
}

#[test]
fn saved_startup_preference_is_independent_of_manual_start_and_stop() {
    let temp = tempfile::tempdir().unwrap();
    let pairing = temp.path().join("pairing");
    let mut settings = Settings::with_pairing_file(pairing.clone());
    let selected = settings.selected_lan;
    settings.select_lan(selected, Supervisor::new(vec![]));
    settings.start(Supervisor::new(vec![])).unwrap();
    let deadline = Instant::now() + LISTEN_WAIT;
    while !settings.poll_server() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let address = settings.share_host().unwrap();
    assert!(settings.is_running());
    settings.stop().unwrap();

    let mut restored = Settings::with_pairing_file(pairing.clone());
    assert!(restored.lan);
    assert_eq!(restored.connection.address.as_deref(), Some(address.as_str()));
    restored.restore_connection(Supervisor::new(vec![]));
    assert!(matches!(restored.server_transition, Some(ServerTransition::Starting { .. })));
    let deadline = Instant::now() + LISTEN_WAIT;
    while !restored.poll_server() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(restored.is_running());
    assert_eq!(restored.share_host().as_deref(), Some(address.as_str()));
    assert!(restored.phone_url().is_none());
    restored.stop_background();

    restored.set_autostart(false);
    let mut disabled = Settings::with_pairing_file(pairing);
    disabled.restore_connection(Supervisor::new(vec![]));
    assert!(disabled.server_transition.is_none());
    assert!(disabled.lan);
    assert_eq!(disabled.connection.address.as_deref(), Some(address.as_str()));
}

#[test]
fn running_agents_keep_their_mcp_tokens_when_the_app_restarts() {
    use hisyocode_core::agent::{location::Location, FakeAdapter, FakeScript, ProviderId, StartParams};
    use hisyocode_core::session::PermissionMode;
    let home = tempfile::tempdir().unwrap();
    let auth = hisyocode_server::mcp::mcp_auth::Authorization::persisted(home.path());
    let ids = || auth.grants(std::time::SystemTime::now()).unwrap().into_iter().map(|grant| grant.id).collect::<Vec<_>>();
    let idle = Supervisor::new(vec![]);
    Settings::offer_own_mcp(&auth, &idle, 1).unwrap();
    let first = ids();
    assert_eq!(first.len(), 2);

    let running = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("own-mcp")))]);
    running.start(&ProviderId("fake".into()), StartParams {
        project: None, cwd: home.path().into(), additional_folders: Vec::new(), model: None,
        permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
        fork_from_native_id: None, effort: None, location: Location::Native, side_session: false,
        account_profile: None, service_tier: None,
    }).unwrap();
    Settings::offer_own_mcp(&auth, &running, 1).unwrap();
    let kept = ids();
    assert!(first.iter().all(|id| kept.contains(id)));
}

#[test]
fn https_reuses_a_serve_left_by_the_previous_app() {
    let host = "pc.example.ts.net:443";
    let web = |proxy: &str| serde_json::json!({
        "TCP": {"443": {"HTTPS": true}}, "Web": {(host): {"Handlers": {"/": {"Proxy": proxy}}}},
    });
    let left = |proxy: &str| serde_json::json!({"Foreground": {"session": web(proxy)}});
    assert!(serve_forwards_to(&left("http://127.0.0.1:17475"), host, 17475));
    assert!(serve_forwards_to(&web("http://127.0.0.1:17475"), host, 17475));
    assert!(!serve_forwards_to(&left("http://127.0.0.1:3000"), host, 17475));
    assert!(!serve_forwards_to(&left("http://127.0.0.1:17475"), "other.example.ts.net:443", 17475));
    assert!(!serve_forwards_to(&serde_json::json!({}), host, 17475));
    let mut public = left("http://127.0.0.1:17475");
    public["AllowFunnel"] = serde_json::json!({(host): true});
    assert!(!serve_forwards_to(&public, host, 17475), "a public address is never offered to phones");

    let serve = ServeProcess::default();
    assert!(!serve.running());
    serve.existing.store(true, Ordering::SeqCst);
    assert!(serve.running());
    serve.stop();
    assert!(!serve.running());
}

#[test]
fn https_avoids_existing_serve_or_funnel_listeners() {
    let host = "pc.example.ts.net:443";
    assert!(serve_port_in_use(&serde_json::json!({"TCP":{"443":{"HTTPS":true}}}), host));
    assert!(serve_port_in_use(&serde_json::json!({"Foreground":{"session":{"TCP":{"443":{}}}}}), host));
    assert!(serve_port_in_use(&serde_json::json!({"AllowFunnel":{(host):true}}), host));
    assert!(!serve_port_in_use(&serde_json::json!({"TCP":{"17476":{"HTTPS":true}}}), host));
}

#[test]
fn phone_device_description_uses_available_metadata_without_repeating_web_kind() {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert_eq!(phone_device_description("iPhone", None, None), "");
    assert_eq!(phone_device_description("Safari", Some(DeviceKind::Web), None), "ウェブアプリ");
    assert_eq!(phone_device_description("iPhone · ウェブアプリ", Some(DeviceKind::Web), Some(now)), "最終接続 たった今");
}
