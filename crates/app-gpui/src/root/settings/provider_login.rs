use super::*;

impl RootView {
    pub(crate) fn refresh_provider_status(&mut self, cx: &mut Context<Self>) {
        if self.settings.provider_status_loading > 0 || self.settings.provider_updates.values().any(provider_updates::UpdateRow::pending) { return; }
        self.settings.provider_checked = Some(std::time::Instant::now());
        let locations = self.provider_locations();
        self.settings.provider_status.retain(|(_, place, _)| locations.contains(place));
        self.settings.provider_logout_errors.clear();
        model_catalog::request_refresh(true);
        for remote in self.remotes.iter_mut().filter(|remote| remote.connected()) {
            remote.refresh_models();
        }
        self.extend_provider_status_inner(true, cx);
    }

    pub(in crate::root) fn extend_provider_status(&mut self, cx: &mut Context<Self>) {
        self.extend_provider_status_inner(false, cx);
    }

    fn provider_locations(&self) -> Vec<Location> {
        if self.live.locations.is_empty() { vec![Location::Native] } else { self.live.locations.clone() }
    }

    /// `fresh` は、すでに状態が分かっている行も調べ直す。
    fn extend_provider_status_inner(&mut self, fresh: bool, cx: &mut Context<Self>) {
        use hisyocode_core::providers::provider_status;
        for location in self.provider_locations() {
            for (name, kind) in provider_status::providers() {
                let known = self.settings.provider_status.iter()
                    .any(|(existing, place, _)| *existing == name && *place == location);
                if known && !fresh {
                    continue;
                }
                self.settings.provider_status_loading += 1;
                if !known {
                    self.settings.provider_status.push((name, location.clone(), None));
                }
                self.settings.provider_checking.insert(provider_updates::terminal_key(name, &location));
                let seq = self.settings.next_provider_status_seq();
                self.settings.request_accounts(name, &location);
                let location = location.clone();
                let result = cx.background_executor().spawn(async move {
                    provider_status::probe(kind, &location)
                });
                cx.spawn(async move |this, cx| {
                    let status = result.await;
                    let key = provider_updates::terminal_key(name, &status.location);
                    let place = status.location.clone();
                    let installed = status.version.clone();
                    let _ = this.update(cx, |root, cx| {
                        root.settings.provider_checking.remove(&key);
                        root.apply_provider_status_seq(status, seq);
                        cx.notify();
                    });
                    let latest = match installed {
                        Some(installed) => cx.background_executor().spawn(async move {
                            provider_updates::latest_version_fresh(kind, &place, &installed, fresh)
                        }).await,
                        None => None,
                    };
                    let _ = this.update(cx, |root, cx| {
                        root.settings.provider_updates.entry(key).or_default().latest = latest;
                        root.settings.provider_status_loading -= 1;
                        root.settings.provider_status_loaded = root.settings.provider_status_loading == 0;
                        cx.notify();
                    });
                }).detach();
            }
        }
    }

    pub(crate) fn login_provider_at(&mut self, name: &str, location: hisyocode_core::agent::location::Location, cx: &mut Context<Self>) -> Result<(), String> {
        let kind = hisyocode_core::providers::provider_login::from_name(name).ok_or("プロバイダーが分かりません")?;
        self.start_provider_login(name, location.clone(), false)?;
        self.poll_provider_auth(kind, location, 40, cx);
        Ok(())
    }

    /// 未導入の AI をこの場所へ入れ、そのままログインまで進める。
    pub(crate) fn install_provider_at(&mut self, name: &str, location: hisyocode_core::agent::location::Location, cx: &mut Context<Self>) -> Result<(), String> {
        let kind = hisyocode_core::providers::provider_login::from_name(name).ok_or("プロバイダーが分かりません")?;
        let label = hisyocode_core::providers::provider_login::login_cmd(kind).label.replace("のログイン", "のインストール");
        let cwd = self.active_cwd().unwrap_or_else(hisyocode_core::sys::home_dir);
        let place = location.clone();
        let key = format!("install:{}:{}", name.to_ascii_lowercase(), match &location {
            Location::Native => "native",
            Location::Wsl { distro } => distro,
        });
        self.start_login_worker(move || {
            let launch = hisyocode_core::providers::provider_install::launch(kind, &place, &cwd)?;
            Self::open_login_terminal(key, &label, launch, &[], false)
        })?;
        self.poll_provider_auth(kind, location, 120, cx);
        Ok(())
    }

    /// ログイン端末の裏で、導入とログインの状態を見に行く。
    fn poll_provider_auth(&mut self, kind: hisyocode_core::providers::provider_login::ProviderLogin, probe_location: Location, attempts: usize, cx: &mut Context<Self>) {
        self.poll_provider_auth_target(kind, probe_location, hisyocode_core::providers::provider_status::AuthState::Authenticated, attempts, cx);
    }

    fn poll_provider_auth_target(&mut self, kind: hisyocode_core::providers::provider_login::ProviderLogin, probe_location: Location, target: hisyocode_core::providers::provider_status::AuthState, attempts: usize, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for _ in 0..attempts {
                cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
                let Some(seq) = this.update(cx, |root, _| root.settings.next_provider_status_seq()).ok() else { break; };
                let probe_location = probe_location.clone();
                let status = cx.background_executor().spawn(async move {
                    hisyocode_core::providers::provider_status::probe(kind, &probe_location)
                }).await;
                let reached = status.auth == target;
                let _ = this.update(cx, |root, cx| {
                    root.apply_provider_status_seq(status, seq);
                    cx.notify();
                });
                if reached {
                    model_catalog::request_refresh(true);
                    break;
                }
            }
        }).detach();
    }

    pub(in crate::root) fn apply_provider_status_seq(&mut self, status: hisyocode_core::providers::provider_status::ProviderStatus, seq: u64) {
        let key = provider_updates::terminal_key(&status.provider, &status.location);
        if self.settings.provider_status_applied_seq.get(&key).is_some_and(|applied| seq < *applied) { return; }
        self.settings.provider_status_applied_seq.insert(key, seq);
        if let Some((_, _, current)) = self.settings.provider_status.iter_mut().find(|(name, location, _)| *name == status.provider && *location == status.location) {
            match current {
                Some(current) if status.installed == Some(false) => *current = status,
                Some(current) if current.installed == Some(true)
                    && status.auth == hisyocode_core::providers::provider_status::AuthState::Unknown => {
                    if status.version.is_some() { current.version = status.version; }
                }
                Some(current) if status.installed.is_none() => current.auth = status.auth,
                Some(current) if status.installed == Some(true) && current.installed == Some(true) => {
                    current.auth = status.auth;
                    current.message = status.message;
                    if status.version.is_some() { current.version = status.version; }
                }
                current => *current = Some(status),
            }
        }
    }

    pub(crate) fn start_provider_login(&mut self, name: &str, location: Location, announce: bool) -> Result<(), String> {
        use hisyocode_core::providers::provider_login;
        let kind = provider_login::from_name(name).ok_or("プロバイダーが分かりません")?;
        let name = name.to_ascii_lowercase();
        self.start_provider_terminal("login", &name, location, provider_login::login_cmd(kind), announce)
    }

    fn start_provider_terminal(&mut self, prefix: &str, name: &str, location: Location, cmd: hisyocode_core::providers::provider_login::LoginCmd, announce: bool) -> Result<(), String> {
        let name = name.to_ascii_lowercase();
        let prefix = prefix.to_owned();
        let cwd = self.active_cwd();
        self.start_login_worker(move || {
            let (launch, loc) = match &location {
                Location::Native => {
                    let cwd = cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
                    (hisyocode_core::providers::provider_login::native_launch(&cmd, cwd)?, "native".to_string())
                }
                Location::Wsl { distro } => {
                    let cwd = cwd.as_ref().map_or_else(|| hisyocode_core::agent::location::wsl_home(distro).unwrap_or_else(|_| "/".into()), |path| path.to_string_lossy().into_owned());
                    (hisyocode_core::providers::provider_login::wsl_launch(distro, &cwd, &cmd)?, distro.clone())
                }
            };
            Self::open_login_terminal(format!("{prefix}:{name}:{loc}"), cmd.label, launch, &[], announce)
        })
    }

    pub(crate) fn logout_provider_at(&mut self, name: &str, location: Location, cx: &mut Context<Self>) -> Result<(), String> {
        let kind = hisyocode_core::providers::provider_login::from_name(name).ok_or("プロバイダーが分かりません")?;
        if hisyocode_core::providers::provider_login::logout_interactive(kind) {
            let display_name = hisyocode_core::providers::provider_status::providers().find(|(_, provider)| *provider == kind).map(|(display, _)| display).ok_or("プロバイダーが分かりません")?;
            let key = provider_updates::terminal_key(display_name, &location);
            self.settings.provider_logout_errors.remove(&key);
            let cmd = hisyocode_core::providers::provider_login::logout_cmd(kind);
            self.start_provider_terminal("logout", name, location.clone(), cmd, false)?;
            if let Some(pending) = &self.pending_login {
                self.settings.provider_logout_terminals.insert(pending.terminal.id, (kind, location.clone()));
            }
            self.poll_provider_auth_target(kind, location, hisyocode_core::providers::provider_status::AuthState::Unauthenticated, 40, cx);
            return Ok(());
        }
        let display_name = hisyocode_core::providers::provider_status::providers().find(|(_, provider)| *provider == kind).map(|(display, _)| display).ok_or("プロバイダーが分かりません")?;
        let key = provider_updates::terminal_key(display_name, &location);
        self.settings.provider_logout_errors.remove(&key);
        *self.settings.provider_logging_out.entry(key.clone()).or_default() += 1;
        let place = location.clone();
        cx.spawn(async move |this, cx| {
            let logout_place = place.clone();
            let result = cx.background_executor().spawn(async move {
                hisyocode_core::providers::provider_status::logout(kind, &logout_place)
            }).await;
            let seq = this.update(cx, |root, _| root.settings.next_provider_status_seq()).ok();
            let status = cx.background_executor().spawn(async move {
                hisyocode_core::providers::provider_status::probe(kind, &place)
            }).await;
            let _ = this.update(cx, |root, cx| {
                if let Some(count) = root.settings.provider_logging_out.get_mut(&key) {
                    *count -= 1;
                    if *count == 0 { root.settings.provider_logging_out.remove(&key); }
                }
                if let Some(seq) = seq { root.apply_provider_status_seq(status, seq); }
                match result {
                    Ok(()) => { root.settings.provider_logout_errors.remove(&key); model_catalog::request_refresh(true); }
                    Err(err) => { root.settings.provider_logout_errors.insert(key, err); }
                }
                cx.notify();
            });
        }).detach();
        Ok(())
    }

    pub(in crate::root) fn drain_provider_logout_reprobes(&mut self, cx: &mut Context<Self>) {
        let reprobes = std::mem::take(&mut self.settings.provider_logout_reprobes);
        for (kind, location) in reprobes {
            let seq = self.settings.next_provider_status_seq();
            cx.spawn(async move |this, cx| {
                let status = cx.background_executor().spawn(async move { hisyocode_core::providers::provider_status::probe(kind, &location) }).await;
                let _ = this.update(cx, |root, cx| {
                    root.apply_provider_status_seq(status, seq);
                    model_catalog::request_refresh(true);
                    cx.notify();
                });
            }).detach();
        }
    }

    pub(in crate::root) fn open_login_terminal(
        key: String,
        label: &str,
        launch: hisyocode_core::agent::location::LaunchSpec,
        remove_env: &[&str],
        announce: bool,
    ) -> Result<(ProjectTerminal, Option<TerminalStarted>), String> {
        let io = hisyocode_core::terminal::spawn_command_with_env(&launch, remove_env)?;
        let note = announce.then(|| format!("{label} を起動しました"));
        Ok((ProjectTerminal::new(io), Some(TerminalStarted::Login { key, title: label.to_owned(), note })))
    }
}

impl RootView {
    pub(in crate::root) fn probe_providers(&mut self) -> Result<(), String> {
        self.manual_command("providers.probe", || Ok(hisyocode_core::providers::provider_probe::probe_all()), |root, probes| {
            let summary = hisyocode_core::providers::provider_probe::summary(&probes);
            root.fill.note(format!("プロバイダーのバージョン: {summary}"));
            root.last_probes = Some(summary);
            root.palette.close();
            Ok(())
        })
    }

    pub(in crate::root) fn load_thread_account_profile(&mut self, key: &ThreadKey) {
        let Some(session) = self.sidebar_session(key) else { return };
        if !hisyocode_core::providers::account_profiles::supported(session_list::runtime_name(&session.agent))
            || self.live.thread_info(&session.id.0).is_some()
        {
            return;
        }
        let account = self.saved_account_profile(&session.id.0);
        self.thread_accounts.insert(key.clone(), account);
    }

    /// 保存済みのメタに残るアカウント。選んでいない会話でも読める。
    pub(in crate::root) fn saved_account_profile(&self, session_id: &str) -> Option<String> {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        hisyocode_core::event_replay::load_meta(&home, session_id)
            .or_else(|| hisyocode_core::event_replay::thread_id_for(&home, session_id)
                .and_then(|id| hisyocode_core::event_replay::load_meta(&home, &id)))
            .and_then(|meta| meta.account_profile)
    }

    pub(in crate::root) fn thread_account_profile(&self, session: &Session) -> Option<&str> {
        self.live.thread_info(&session.id.0).map_or_else(
            || self.thread_accounts.get(&ThreadKey::of(session)).and_then(|account| account.as_deref()),
            |info| info.account_profile.as_deref(),
        )
    }

    pub(in crate::root) fn close_provider_terminal(&mut self) {
        let pending = self.pending_login.take();
        if let Some(key) = self.active_login_terminal.take() {
            if pending.is_none() && !key.starts_with("update:") {
                self.login_terminals.remove(&key);
            }
        }
        self.focus = if self.settings.open { Focus::Settings } else { Focus::Composer };
        self.settings.focus_nav = self.settings.open;
    }
}
