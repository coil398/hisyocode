use super::*;

#[test]
fn inconclusive_probe_keeps_last_login_until_confirmed_logout() {
    use hisyocode_core::providers::provider_status::{AuthState, ProviderStatus};
    let mut root = RootView::with_sessions(Vec::new());
    let location = Location::Wsl { distro: "Ubuntu".into() };
    root.settings.provider_status = vec![("Codex", location.clone(), None)];
    for (seq, installed, auth) in [(1, Some(true), AuthState::Authenticated),
        (2, None, AuthState::Unknown), (3, Some(true), AuthState::Unknown),
        (4, Some(true), AuthState::Unauthenticated)] {
        root.apply_provider_status_seq(ProviderStatus {
            provider: "Codex".into(), location: location.clone(), installed, version: None, auth, message: String::new(),
        }, seq);
        assert_eq!(root.settings.provider_status[0].2.as_ref().unwrap().auth,
            if seq == 4 { AuthState::Unauthenticated } else { AuthState::Authenticated });
    }
}

#[cfg(unix)]
#[test]
fn provider_login_runs_in_the_owned_terminal() {
    use std::os::unix::fs::PermissionsExt;
    if std::env::var_os("HISYOCODE_LOGIN_SPY_LOG").is_none() {
        // PATH と HOME を変えるので、このテストだけを別プロセスで動かす。
        let dir = std::env::temp_dir().join(format!("hisyocode-login-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let log = dir.join("external-launches");
        std::fs::write(&log, "").unwrap();
        let script = dir.join("claude");
        let write_script = |path: &std::path::Path, body| {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_script(&script, "#!/bin/sh\n[ \"$*\" = 'auth login' ] || exit 2\nprintf 'login-output\\n'\nread -r answer\n[ \"$answer\" = done ]\n");
        for name in ["wt.exe", "powershell.exe", "cmd.exe"] {
            write_script(&dir.join(name), "#!/bin/sh\nprintf '%s\\n' \"$0\" >> \"$HISYOCODE_LOGIN_SPY_LOG\"\nexit 1\n");
        }
        let path = std::env::join_paths(std::iter::once(dir.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()))).unwrap();
        let output = hisyocode_core::sys::cmd(std::env::current_exe().unwrap())
            .args(["--exact", concat!(module_path!(), "::provider_login_runs_in_the_owned_terminal")
                .trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::"))])
            .env("PATH", path)
            .env("HISYOCODE_CLAUDE", &script)
            .env("HISYOCODE_LOGIN_SPY_LOG", &log)
            .output().unwrap();
        let attempts = std::fs::read_to_string(&log).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
        assert!(attempts.is_empty(), "外部端末を呼んだ: {attempts}");
        return;
    }
    let mut root = RootView::new();
    root.dispatch("palette.open").unwrap();
    root.palette.argument = crate::palette::argument_prompt("provider.login");
    root.palette.edit_query("claude".into());
    root.submit_palette().unwrap();
    let key = "login:claude:native";
    root.wait_for_terminal_test(|root| root.login_terminals.contains_key(key));
    assert!(root.settings.open);
    assert_eq!(root.settings.page(), crate::settings::Page::Providers);
    assert_eq!(root.focus, Focus::LoginTerminal);
    root.write_terminal_input(b"done\n");
    root.wait_for_terminal_test(|root| !root.login_terminals.contains_key(key));
    assert_eq!(root.active_login_terminal, None);
    assert!(root.last_error.is_none());
}

#[test]
fn apply_provider_status_updates_authentication_state() {
    let mut root = RootView::new();
    let location = Location::Native;
    root.settings.provider_status.push(("Claude", location.clone(), Some(hisyocode_core::providers::provider_status::ProviderStatus {
        provider: "Claude".into(), location: location.clone(), installed: Some(true), version: Some("1".into()),
        auth: hisyocode_core::providers::provider_status::AuthState::Authenticated, message: "ログイン中".into(),
    })));
    root.apply_provider_status_seq(hisyocode_core::providers::provider_status::ProviderStatus {
        provider: "Claude".into(), location, installed: Some(true), version: Some("1".into()),
        auth: hisyocode_core::providers::provider_status::AuthState::Unauthenticated, message: "未ログイン".into(),
    }, 2);
    assert_eq!(root.settings.provider_status[0].2.as_ref().unwrap().auth, hisyocode_core::providers::provider_status::AuthState::Unauthenticated);
}

#[test]
fn apply_provider_status_rejects_older_result() {
    let mut root = RootView::new();
    let location = Location::Native;
    root.settings.provider_status.push(("Claude", location.clone(), Some(hisyocode_core::providers::provider_status::ProviderStatus {
        provider: "Claude".into(), location: location.clone(), installed: Some(true), version: Some("1".into()),
        auth: hisyocode_core::providers::provider_status::AuthState::Authenticated, message: "ログイン中".into(),
    })));
    let status = |auth| hisyocode_core::providers::provider_status::ProviderStatus {
        provider: "Claude".into(), location: location.clone(), installed: Some(true), version: Some("1".into()),
        auth, message: "状態".into(),
    };
    root.apply_provider_status_seq(status(hisyocode_core::providers::provider_status::AuthState::Unauthenticated), 5);
    root.apply_provider_status_seq(status(hisyocode_core::providers::provider_status::AuthState::Authenticated), 4);
    assert_eq!(root.settings.provider_status[0].2.as_ref().unwrap().auth, hisyocode_core::providers::provider_status::AuthState::Unauthenticated);
}

#[test]
fn apply_provider_status_replaces_confirmed_missing_provider() {
    let mut root = RootView::new();
    let location = Location::Native;
    root.settings.provider_status.push(("Claude", location.clone(), Some(hisyocode_core::providers::provider_status::ProviderStatus {
        provider: "Claude".into(), location: location.clone(), installed: Some(true), version: Some("1".into()),
        auth: hisyocode_core::providers::provider_status::AuthState::Authenticated, message: "ログイン中".into(),
    })));
    root.apply_provider_status_seq(hisyocode_core::providers::provider_status::ProviderStatus {
        provider: "Claude".into(), location, installed: Some(false), version: None,
        auth: hisyocode_core::providers::provider_status::AuthState::Unknown, message: "未導入".into(),
    }, 1);
    let status = root.settings.provider_status[0].2.as_ref().unwrap();
    assert_eq!(status.installed, Some(false));
    assert_eq!(status.version, None);
}

#[test]
fn logout_probe_sequence_is_allocated_after_intervening_refresh() {
    let mut root = RootView::new();
    let location = Location::Native;
    root.settings.provider_status.push(("Claude", location.clone(), Some(hisyocode_core::providers::provider_status::ProviderStatus {
        provider: "Claude".into(), location: location.clone(), installed: Some(true), version: Some("1".into()),
        auth: hisyocode_core::providers::provider_status::AuthState::Authenticated, message: "ログイン中".into(),
    })));
    let refresh_seq = root.settings.next_provider_status_seq();
    root.apply_provider_status_seq(hisyocode_core::providers::provider_status::ProviderStatus {
        provider: "Claude".into(), location: location.clone(), installed: Some(true), version: Some("1".into()),
        auth: hisyocode_core::providers::provider_status::AuthState::Authenticated, message: "ログイン中".into(),
    }, refresh_seq);
    let logout_probe_seq = root.settings.next_provider_status_seq();
    root.apply_provider_status_seq(hisyocode_core::providers::provider_status::ProviderStatus {
        provider: "Claude".into(), location, installed: Some(true), version: Some("1".into()),
        auth: hisyocode_core::providers::provider_status::AuthState::Unauthenticated, message: "未ログイン".into(),
    }, logout_probe_seq);
    assert!(logout_probe_seq > refresh_seq);
    assert_eq!(root.settings.provider_status[0].2.as_ref().unwrap().auth, hisyocode_core::providers::provider_status::AuthState::Unauthenticated);
}

#[cfg(unix)]
#[gpui::test]
fn opencode_logout_runs_in_the_owned_terminal(cx: &mut gpui::TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "HISYOCODE_OPENCODE_LOGOUT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let dir = std::env::temp_dir().join(format!("hisyocode-opencode-logout-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let cli = dir.join("opencode");
        std::fs::write(&cli, "#!/bin/sh\n[ \"$*\" = 'auth logout' ] || exit 9\nexit 0\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = hisyocode_core::sys::cmd(std::env::current_exe().unwrap())
            .args(["--exact", concat!(module_path!(), "::opencode_logout_runs_in_the_owned_terminal").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::"))])
            .env(CHILD, "1")
            .env("HISYOCODE_OPENCODE", &cli)
            .env("PATH", &dir)
            .output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    let (view, cx) = cx.add_window_view(|_, _| RootView::new());
    view.update(cx, |root, cx| root.logout_provider_at("opencode", Location::Native, cx).unwrap());
    let key = "logout:opencode:native";
    view.update(cx, |root, _| root.wait_for_terminal_test(|root| root.pending_login.is_none() && !root.login_terminals.contains_key(key)));
    view.read_with(cx, |root, _| assert!(root.last_error.is_none()));
}

#[test]
fn probing_providers_returns_to_the_ui_before_the_commands_run() {
    let mut root = RootView::new();
    root.desktop_services = true;
    root.probe_providers().unwrap();
    assert!(root.last_probes.is_none());
    assert_eq!(root.manual_jobs.front().unwrap().0, "providers.probe");
}
