use super::*;

pub(crate) const DEFAULT_PORT: u16 = 17_475;

pub(super) const LISTEN_WAIT: Duration = Duration::from_secs(5);

const LISTEN_RETRY_DELAY: Duration = if cfg!(test) { Duration::ZERO } else { Duration::from_secs(5) };

pub(super) const STARTUP_ADDRESS_WAIT: Duration = Duration::from_secs(30);

const ADDRESS_RETRY_INTERVAL: Duration = Duration::from_millis(250);

const NETWORK_PROBE_INTERVAL: Duration = Duration::from_secs(5);

const LISTEN_ADDRESS_UNAVAILABLE: &str = "選んだ IP が使えません";

pub(super) struct Server {
    pub(super) stop: Arc<AtomicBool>,
    pub(super) thread: Option<JoinHandle<()>>,
    pub(super) share_codes: Option<hisyocode_server::ws::RelayClaimer<OsIssuer, CoreBackend>>,
    pub(super) serve: Arc<ServeProcess>,
    pub(super) https_origin: Option<String>,
    pub(super) supervisor: Option<Supervisor>,
    pub(super) has_loopback: bool,
    pub(super) late_serve_attempt: Option<(String, String)>,
    pub(super) late_serve_starting: bool,
}

impl Server {
    pub(super) fn shutdown(mut self) -> Result<(), String> {
        let _span = hisyocode_core::dlog::slow("server.stop");
        self.stop.store(true, Ordering::SeqCst);
        self.serve.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // 接続先を出したのはループバックで待ち受けたときだけ。別のアプリが出した分は消さない。
        if let Some(supervisor) = self.supervisor.as_ref().filter(|_| self.has_loopback) {
            Self::clear_own_mcp(supervisor)?;
        }
        Ok(())
    }

    fn clear_own_mcp(supervisor: &Supervisor) -> Result<(), String> {
        if let Err(error) = hisyocode_core::mcp_selection::write_cli_endpoint(&hisyocode_core::sys::home_dir(), None) {
            hisyocode_core::dlog::err("mcp.cli_endpoint", &error.to_string());
        }
        supervisor.set_mcp_endpoint(None).map_err(|error| error.to_string())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.serve.stop();
    }
}

pub(super) struct StartedServer {
    pub(super) server: Server,
    pub(super) addr: String,
    pub(super) port: u16,
    pub(super) ips: Vec<String>,
    pub(super) selected_lan: usize,
    pub(super) https_auth_origin: Option<String>,
    pub(super) mcp_endpoint_error: Option<String>,
}

pub(super) enum ServerTransition {
    Starting {
        address_wait: Duration,
        stop: Arc<AtomicBool>,
        serve: Arc<ServeProcess>,
        retry_supervisor: Supervisor,
        port: u16,
        result: mpsc::Receiver<Result<StartedServer, String>>,
    },
    Stopping(mpsc::Receiver<Result<(), String>>),
}

impl Settings {
    pub fn is_running(&self) -> bool {
        self.server.is_some()
    }

    pub(crate) fn supports_mcp_https(&self) -> bool {
        self.lan && self.server.as_ref().is_some_and(|server| server.has_loopback)
    }

    pub(crate) fn managed_https_origin(&self) -> Option<&str> {
        self.server.as_ref()?.https_origin.as_deref()
    }

    pub(crate) fn connection_enabled(&self) -> bool { self.connection.enabled }

    pub fn issue_link_url(&mut self) -> Result<(), String> {
        if !self.is_running() || !self.lan { return Err("他の PC とつなぐには接続サーバーを起動してください".into()); }
        let host = self.share_host().ok_or("接続先が見つかりません")?;
        if host == "127.0.0.1" { return Err("接続先が見つかりません".into()); }
        let codes = self.server.as_ref().and_then(|server| server.share_codes.as_ref())
            .ok_or("接続情報を作れません")?;
        let code = codes.issue_share_ticket();
        let origin = self.share_origin().ok_or("接続先が見つかりません")?;
        self.link_url = Some(format!("{origin}/#link={code}"));
        Ok(())
    }

    pub(crate) fn issue_ssh_link_url(&mut self) -> Result<(), String> {
        let port = self.port.filter(|_| self.is_running())
            .ok_or("接続サーバーを起動できませんでした")?;
        let codes = self.server.as_ref().filter(|server| server.has_loopback)
            .and_then(|server| server.share_codes.as_ref())
            .ok_or("SSH 用の接続 URL を作れませんでした")?;
        let code = codes.issue_share_ticket();
        self.link_url = Some(format!("http://127.0.0.1:{port}/#link={code}"));
        Ok(())
    }

    pub fn revoke_link(&mut self, id: &str) -> Result<(), String> { hisyocode_core::text::links::revoke(id) }

    pub fn refresh_ips(&mut self) {
        if self.is_running() || self.server_transition.is_some() {
            return;
        }
        let Ok(ips) = hisyocode_core::sys::listen_ips() else { return };
        self.lan_ips = ips;
        self.selected_lan = select_address(&self.lan_ips, self.connection.address.as_deref());
    }

    fn begin_network_probe(&mut self, now: Instant) -> bool {
        if !self.lan || self.server_transition.is_some() || self.network_probe_running
            || self.network_probe_after.is_some_and(|after| now < after)
        {
            return false;
        }
        self.network_probe_running = true;
        true
    }

    pub(super) fn finish_network_probe(
        &mut self, ips: Result<Vec<String>, String>, supervisor: Option<Supervisor>,
    ) -> bool {
        self.network_probe_running = false;
        self.network_probe_after = Some(Instant::now() + NETWORK_PROBE_INTERVAL);
        if !self.lan || self.server_transition.is_some() {
            return false;
        }
        let ips = match ips {
            Ok(ips) => ips,
            Err(error) => {
                hisyocode_core::dlog::err("connection.addresses", &error);
                return false;
            }
        };
        let active_ip = self.addr.as_deref()
            .and_then(|addr| addr.parse::<std::net::SocketAddr>().ok())
            .map(|addr| addr.ip().to_string());
        let (selected, action) = network_selection(
            &ips, self.connection.address.as_deref(), active_ip.as_deref(),
            self.connection.enabled, self.resume_when_address_ready,
        );
        let changed = self.lan_ips != ips || self.selected_lan != selected;
        self.lan_ips = ips;
        self.selected_lan = selected;
        let Some(supervisor) = supervisor else { return changed };
        match action {
            NetworkAction::Keep => changed,
            NetworkAction::Resume => {
                self.restore_connection(supervisor);
                true
            }
            NetworkAction::Rebind => {
                self.restart_with(supervisor, true);
                true
            }
        }
    }

    pub fn share_host(&self) -> Option<String> {
        if !self.lan {
            return Some("127.0.0.1".into());
        }
        self.lan_ips.get(self.selected_lan).cloned()
    }

    pub fn listen_port(&self) -> Option<u16> {
        self.port
    }

    pub(crate) fn select_lan_address(&mut self, ip: &str, supervisor: Supervisor) {
        if let Some(index) = self.lan_ips.iter().position(|candidate| candidate == ip) {
            self.select_lan(index, supervisor);
        }
    }

    pub fn select_lan(&mut self, index: usize, supervisor: Supervisor) {
        if !self.lan {
            return;
        }
        if index >= self.lan_ips.len() {
            return;
        }
        let changed = index != self.selected_lan;
        self.selected_lan = index;
        self.connection.address = self.lan_ips.get(index).cloned();
        self.error = None;
        self.save_connection();
        if changed { self.restart_with(supervisor, false); }
    }

    pub fn toggle_lan(&mut self, supervisor: Supervisor) {
        self.lan = !self.lan;
        self.resume_when_address_ready = false;
        if !self.lan {
            self.phone_requested = false;
        }
        self.connection.lan = self.lan;
        self.refresh_ips();
        if self.lan && self.lan_ips.is_empty() {
            self.error = Some("ネットワークに接続できるアドレスが見つかりません".into());
        } else {
            self.error = None;
        }
        self.save_connection();
        self.restart_with(supervisor, false);
    }

    pub(crate) fn set_autostart(&mut self, enabled: bool) {
        self.connection.enabled = enabled;
        self.save_connection();
        if !enabled {
            self.resume_when_address_ready = false;
            if matches!(&self.server_transition, Some(ServerTransition::Starting { address_wait, .. }) if !address_wait.is_zero())
                || self.listen_retry.as_ref().is_some_and(|(_, _, _, wait)| !wait.is_zero())
                || self.restart_after_stop.as_ref().is_some_and(|(_, automatic)| *automatic)
            {
                self.stop_background();
            }
        }
    }

    fn restart_with(&mut self, supervisor: Supervisor, automatic: bool) {
        if self.is_running() || self.server_transition.is_some() {
            self.restart_after_stop = Some((supervisor, automatic));
            self.stop_listener();
        }
    }

    fn save_connection(&mut self) {
        let path = self.pairing_file.with_file_name("connection.json");
        let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let saved = serde_json::to_vec(&self.connection).map_err(|_| "serialize")
            .and_then(|bytes| {
                fs::create_dir_all(dir).map_err(|_| "mkdir")?;
                hisyocode_core::events::save_atomic(dir, &path, &bytes)
            });
        if let Err(error) = saved {
            hisyocode_core::dlog::err("connection.save", error);
            self.error = Some("接続設定を保存できません".into());
        }
    }

    pub(crate) fn restore_connection(&mut self, supervisor: Supervisor) {
        if self.connection.enabled {
            let port = if cfg!(test) { 0 } else { DEFAULT_PORT };
            if let Err(error) = self.start_with_port(supervisor, port, STARTUP_ADDRESS_WAIT) {
                self.listen_error = Some(error);
            }
        }
    }

    pub(crate) fn connect_phone(&mut self, supervisor: Supervisor) -> Result<(), String> {
        if !self.lan {
            return Err("「ほかの端末からの接続を受け付ける」をオンにしてください".into());
        }
        self.start(supervisor)?;
        self.phone_requested = true;
        self.poll_phone(Instant::now());
        Ok(())
    }

    pub fn start(&mut self, supervisor: Supervisor) -> Result<(), String> {
        self.start_with_port(supervisor, if cfg!(test) { 0 } else { DEFAULT_PORT }, Duration::ZERO)
    }

    pub(super) fn start_with_port(&mut self, supervisor: Supervisor, port: u16, address_wait: Duration) -> Result<(), String> {
        if self.server_transition.is_some() {
            if !self.starting() && self.restart_after_stop.is_none() {
                self.restart_after_stop = Some((supervisor, !address_wait.is_zero()));
            }
            return Ok(());
        }
        if self.is_running() {
            return Ok(());
        }
        self.resume_when_address_ready = false;
        let pairing_file = self.pairing_file.clone();
        let worker_supervisor = supervisor.handle();
        let auth = self.mcp.auth.clone();
        let phone_sidebar = self.phone_sidebar.clone();
        let lan = self.lan;
        let address = self.connection.address.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let serve = Arc::new(ServeProcess::default());
        let worker_serve = serve.clone();
        let (tx, result) = mpsc::channel();
        let previous_error = self.listen_error.clone();
        std::thread::Builder::new().name("share-start".into()).spawn(move || {
            let _span = hisyocode_core::dlog::slow("server.start");
            let started = (|| {
                let (ips, selected) = wait_for_listen_ips(
                    lan, address.as_deref(), address_wait, &worker_stop,
                    || hisyocode_core::sys::listen_ips().unwrap_or_default(),
                )?;
                let host = server_host(lan, &ips, selected).ok_or(LISTEN_ADDRESS_UNAVAILABLE)?;
                let bind = format!("{host}:{port}");
                let mut started = start_server(bind, pairing_file, worker_supervisor, auth, worker_stop.clone(),
                    worker_serve.clone(), lan, ips, selected, phone_sidebar)?;
                if !cfg!(test) && lan && is_tailscale_ip(&started.ips[selected]) {
                    let outcome = if started.server.has_loopback {
                        worker_serve.start(&started.ips[selected], None, started.port, &worker_stop)
                    } else {
                        Err("ループバックで接続サーバーを起動できませんでした".into())
                    };
                    hisyocode_core::dlog::ok_err("phone.serve.start", &outcome);
                    started.server.https_origin = outcome.ok();
                }
                if !cfg!(test) && lan && started.server.has_loopback {
                    started.https_auth_origin = started.server.https_origin.clone()
                        .or_else(|| crate::settings::mcp_settings::detect_tailnet().map(|(_, tailnet)| tailnet.origin));
                }
                Ok(started)
            })();
            // 同じ失敗の再試行は書かない。
            if previous_error.is_none() || started.as_ref().err() != previous_error.as_ref() {
                hisyocode_core::dlog::ok_err("connection.start", &started);
            }
            if let Err(mpsc::SendError(Ok(started))) = tx.send(started) {
                let result = started.server.shutdown();
                hisyocode_core::dlog::ok_err("mcp.own_endpoint.clear", &result);
            }
        }).map_err(|error| error.to_string())?;
        self.error = None;
        self.listen_error = None;
        self.phone_error = None;
        self.status = "起動中…".into();
        self.server_transition = Some(ServerTransition::Starting {
            address_wait, stop, serve, retry_supervisor: supervisor, port, result,
        });
        Ok(())
    }

    pub fn start_on(&mut self, bind: &str, supervisor: Supervisor) -> Result<(), String> {
        if self.is_running() || self.server_transition.is_some() {
            return Ok(());
        }
        let started = start_server(
            bind.into(), self.pairing_file.clone(), supervisor, self.mcp.auth.clone(),
            Arc::new(AtomicBool::new(false)), Arc::new(ServeProcess::default()),
            self.lan, self.lan_ips.clone(), self.selected_lan, self.phone_sidebar.clone(),
        )?;
        self.apply_started(started);
        Ok(())
    }

    pub(crate) fn maybe_start_late_tailnet(&mut self, cx: &mut Context<RootView>) {
        if !self.lan || self.connection.address.is_some() || self.server_transition.is_some() {
            return;
        }
        let Some((addr, port)) = self.addr.as_ref().zip(self.port) else { return };
        let Ok(addr) = addr.parse::<std::net::SocketAddr>() else { return };
        let active_ip = addr.ip().to_string();
        if addr.ip().is_loopback() || addr.ip().is_unspecified() || is_tailscale_ip(&active_ip)
            || !self.lan_ips.contains(&active_ip)
        {
            return; // Tailscale で始まった待ち受けは、通常の起動処理で Serve を起動する。
        }
        let Some(server) = self.server.as_mut() else { return };
        if !server.has_loopback || server.late_serve_starting || server.https_origin.is_some() {
            return;
        }
        let Some(tailnet) = self.mcp.tailnet.as_ref() else {
            server.late_serve_attempt = None;
            return;
        };
        let Some(ip) = tailnet.ip.as_ref().filter(|ip| tailnet.https_enabled && is_tailscale_ip(ip)) else { return };
        let attempt = (ip.clone(), tailnet.origin.clone());
        if server.late_serve_attempt.as_ref() == Some(&attempt) {
            return;
        }
        server.late_serve_attempt = Some(attempt.clone());
        server.late_serve_starting = true;
        let serve = server.serve.clone();
        let stop = server.stop.clone();
        cx.spawn(async move |this, cx| {
            let (serve, outcome) = cx.background_executor().spawn(async move {
                // 通常の起動と同じ 443/Funnel の確認を通す。既存ルートは変更しない。
                let outcome = serve.start(&attempt.0, Some(&attempt.1), port, &stop);
                hisyocode_core::dlog::ok_err("phone.serve.start", &outcome);
                (serve, outcome)
            }).await;
            let _ = this.update(cx, |root, cx| {
                if let Some(server) = &mut root.settings.server {
                    if Arc::ptr_eq(&server.serve, &serve) && !server.stop.load(Ordering::SeqCst) {
                        server.late_serve_starting = false;
                        server.https_origin = outcome.ok();
                        root.settings.publish_https_origin();
                        cx.notify();
                    }
                }
            });
        }).detach();
    }

    /// Phones opened over HTTP move to this address.
    fn publish_https_origin(&self) {
        self.phone_sidebar.set_https_origin(self.server.as_ref().and_then(|server| server.https_origin.clone()));
    }

    fn apply_started(&mut self, started: StartedServer) {
        self.listen_retry = None;
        self.mcp.auth.set_https_origin(started.https_auth_origin);
        self.error = started.mcp_endpoint_error;
        self.listen_error = None;
        self.phone_error = None;
        self.port = Some(started.port);
        self.lan_ips = started.ips;
        self.selected_lan = started.selected_lan;
        self.addr = Some(started.addr);
        self.status = "起動中".into();
        self.server = Some(started.server);
        self.publish_https_origin();
    }

    pub(crate) fn connection_revision(&self) -> (u64, u64) {
        self.connection_revision
    }

    pub(crate) fn poll_phone(&mut self, now: Instant) -> bool {
        let revision = (phone_auth::revision(), hisyocode_core::text::links::revision());
        let visible = self.open && self.page == Page::Connection;
        let devices_changed = std::mem::replace(&mut self.connection_revision, revision) != revision;
        if self.phone_invite.as_ref().is_some_and(PhoneInvite::paired) {
            self.phone_invite = None;
            self.phone_requested = false;
            return visible;
        }
        if visible && self.phone_requested
            && self.phone_invite.as_ref().is_none_or(|invite| invite.expired(now))
        {
            if let Some(codes) = self.server.as_ref().and_then(|server| server.share_codes.as_ref()) {
                let previous = self.phone_invite.replace(codes.issue_phone_invite());
                if previous.as_ref().is_some_and(PhoneInvite::paired) {
                    self.phone_invite = None;
                    self.phone_requested = false;
                }
                return true;
            }
        }
        devices_changed && visible
    }

    pub(crate) fn share_origin(&self) -> Option<String> {
        let server = self.server.as_ref()?;
        let host = self.share_host()?;
        if is_tailscale_ip(&host) {
            if let Some(origin) = &server.https_origin {
                return Some(origin.clone());
            }
        }
        Some(format!("http://{host}:{}", self.port?))
    }

    pub(crate) fn guest_share_origin(&self) -> Option<String> {
        if !self.lan {
            return None;
        }
        self.share_origin()
    }

    pub(crate) fn phone_url(&self) -> Option<String> {
        Some(self.phone_invite.as_ref()?.url(&self.share_origin()?))
    }

    pub(crate) fn poll_server(&mut self) -> bool {
        match self.server_transition.take() {
            Some(ServerTransition::Starting { address_wait, stop, serve, retry_supervisor, port, result }) => {
                let outcome = match result.try_recv() {
                    Ok(outcome) => outcome,
                    Err(mpsc::TryRecvError::Empty) => {
                        self.server_transition = Some(ServerTransition::Starting { address_wait, stop, serve, retry_supervisor, port, result });
                        return false;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => Err("接続サーバーを起動できませんでした".into()),
                };
                if stop.load(Ordering::SeqCst) {
                    match outcome {
                        Ok(started) => self.stop_server(started.server),
                        Err(error) => {
                            self.mcp.auth.clear_pending();
                            if error != "接続サーバーを停止しました" {
                                self.fail_listen(error);
                            }
                            self.finish_stop();
                        }
                    }
                } else {
                    match outcome {
                        Ok(mut started) => {
                            started.server.supervisor = Some(retry_supervisor);
                            self.apply_started(started);
                        }
                        Err(error) => {
                            self.status = "停止中".into();
                            if error == port_in_use_message(port) {
                                self.listen_retry = Some((Instant::now() + LISTEN_RETRY_DELAY, retry_supervisor, port, address_wait));
                            }
                            self.resume_when_address_ready = !address_wait.is_zero() && self.connection.enabled
                                && error == LISTEN_ADDRESS_UNAVAILABLE;
                            self.fail_listen(error);
                        }
                    }
                }
                true
            }
            Some(ServerTransition::Stopping(result)) => {
                match result.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => {
                        self.server_transition = Some(ServerTransition::Stopping(result));
                        return false;
                    }
                    Ok(Err(error)) => self.error = Some(error),
                    _ => {}
                }
                self.finish_stop();
                true
            }
            None => {
                if self.server.is_none() {
                    if self.listen_retry.as_ref().is_some_and(|(at, _, _, _)| Instant::now() >= *at) {
                        let (_, supervisor, port, address_wait) = self.listen_retry.take().unwrap();
                        let shown = self.listen_error.clone();
                        if let Err(error) = self.start_with_port(supervisor, port, address_wait) {
                            self.fail_listen(error);
                            return true;
                        }
                        // つながるまでは、前の失敗を出したままにする。
                        self.listen_error = shown;
                        self.status = "停止中".into();
                        return false;
                    }
                }
                let Some(server) = &mut self.server else { return false };
                if server.https_origin.is_some() && !server.serve.running() {
                    server.https_origin = None;
                    server.late_serve_attempt = None;
                    self.phone_sidebar.set_https_origin(None);
                    if self.lan_ips.get(self.selected_lan).is_some_and(|ip| is_tailscale_ip(ip)) {
                        self.link_url = None;
                    }
                    return true;
                }
                false
            }
        }
    }

    fn fail_listen(&mut self, error: String) {
        self.phone_error = self.phone_requested.then(|| error.clone());
        self.phone_requested = false;
        self.listen_error = Some(error);
    }

    fn finish_stop(&mut self) {
        self.status = "停止中".into();
        if let Some((supervisor, automatic)) = self.restart_after_stop.take() {
            if automatic {
                self.restore_connection(supervisor);
            } else if let Err(error) = self.start(supervisor) {
                self.fail_listen(error);
            }
        }
    }

    fn stop_server(&mut self, server: Server) {
        let (tx, result) = mpsc::channel();
        let auth = self.mcp.auth.clone();
        server.stop.store(true, Ordering::SeqCst);
        std::thread::spawn(move || {
            let result = server.shutdown();
            auth.clear_pending();
            let _ = tx.send(result);
        });
        self.status = "停止中…".into();
        self.server_transition = Some(ServerTransition::Stopping(result));
    }

    pub(crate) fn stop_background(&mut self) {
        self.listen_retry = None;
        self.restart_after_stop = None;
        self.resume_when_address_ready = false;
        self.phone_requested = false;
        self.stop_listener();
    }

    pub(crate) fn shutdown_serve(&mut self) {
        if let Some(ServerTransition::Starting { stop, serve, .. }) = &self.server_transition {
            stop.store(true, Ordering::SeqCst);
            serve.stop();
        }
        if let Some(server) = &self.server {
            server.serve.stop();
        }
    }

    fn stop_listener(&mut self) {
        self.listen_retry = None;
        self.clear_share();
        if let Some(ServerTransition::Starting { stop, serve, .. }) = &self.server_transition {
            stop.store(true, Ordering::SeqCst);
            serve.stop();
            self.status = "停止中…".into();
        } else if let Some(server) = self.server.take() {
            self.stop_server(server);
        }
    }

    pub fn stop(&mut self) -> Result<(), String> {
        self.listen_retry = None;
        self.resume_when_address_ready = false;
        if self.server_transition.is_some() {
            self.stop_background();
            return Ok(());
        }
        let result = self.server.take().map_or(Ok(()), Server::shutdown);
        self.mcp.auth.clear_pending();
        self.clear_share();
        self.status = "停止中".into();
        result
    }

    /// Lets agents started from hisyocode manage hisyocode's threads through its MCP server.
    pub(super) fn offer_own_mcp(auth: &hisyocode_server::mcp::mcp_auth::Authorization, supervisor: &Supervisor, port: u16) -> Result<(), String> {
        use hisyocode_core::mcp_selection::Endpoint;

        let home = hisyocode_core::sys::home_dir();
        // 一覧を読めないときは、使っている側を止めないよう動作中とみなす。
        let in_use = supervisor.list_current().map_or(true, |threads| threads.iter().any(|thread| !thread.status.is_exited()));
        match Self::own_mcp_tokens(&home, auth, in_use, std::time::SystemTime::now()) {
            Ok((supervised_token, full_token)) => {
                let endpoint = Endpoint { url: format!("http://127.0.0.1:{port}/mcp"), supervised_token, full_token };
                if let Err(error) = hisyocode_core::mcp_selection::write_cli_endpoint(&home, Some(&endpoint)) {
                    hisyocode_core::dlog::err("mcp.cli_endpoint", &error.to_string());
                }
                supervisor.set_mcp_endpoint(Some(endpoint)).map_err(|error| error.to_string())
            }
            Err(error) => {
                hisyocode_core::dlog::err("mcp.own_endpoint", &format!("{error:?}"));
                supervisor.set_mcp_endpoint(None).map_err(|error| error.to_string())
            }
        }
    }

    /// 動いているエージェントは起動時のトークンを持ち続けるので、アプリを開き直しても同じものを使う。
    /// 前の版が渡した別のトークンは、使うエージェントがいなくなってから消す。
    /// 「確認あり」用と「すべて許可」用の順に返す。
    pub(super) fn own_mcp_tokens(
        home: &Path, auth: &hisyocode_server::mcp::mcp_auth::Authorization, in_use: bool, now: std::time::SystemTime,
    ) -> Result<(String, String), &'static str> {
        use hisyocode_server::mcp::mcp_auth::Scope;

        const NAME: &str = "hisyocode 内のエージェント";
        let dir = home.join(".hisyocode");
        let path = dir.join("mcp-agent-tokens.json");
        let saved = fs::read(&path).ok()
            .and_then(|bytes| serde_json::from_slice::<(String, String)>(&bytes).ok());
        let issued: Vec<_> = auth.grants(now)?.into_iter().filter(|grant| grant.client_name == NAME && !grant.oauth).collect();
        if let Some(tokens) = saved.filter(|_| in_use || issued.len() <= 2) {
            if auth.renew_bearer(&tokens.0, Scope::Supervised, now)? && auth.renew_bearer(&tokens.1, Scope::Full, now)? {
                return Ok(tokens);
            }
        }
        if !in_use {
            for grant in &issued {
                auth.revoke(&grant.id)?;
            }
        }
        let tokens = (auth.issue_bearer(NAME, Scope::Supervised, now)?, auth.issue_bearer(NAME, Scope::Full, now)?);
        let bytes = serde_json::json!(tokens).to_string();
        if let Err(error) = hisyocode_core::events::save_atomic(&dir, &path, bytes.as_bytes()) {
            hisyocode_core::dlog::err("mcp.own_tokens", error);
        }
        Ok(tokens)
    }

    fn clear_share(&mut self) {
        self.mcp.auth.set_https_origin(None);
        self.phone_sidebar.set_https_origin(None);
        self.mcp.pending = None;
        self.mcp.issued = None;
        self.phone_invite = None;
        self.link_url = None;
        self.port = None;
        self.addr = None;
        self.error = None;
        self.listen_error = None;
        self.phone_error = None;
    }

    pub(crate) fn server_toggle_on(&self) -> bool {
        self.is_running() || self.restart_after_stop.is_some() || (self.starting() && !self.retrying())
    }

    pub(super) fn starting(&self) -> bool {
        matches!(&self.server_transition, Some(ServerTransition::Starting { stop, .. }) if !stop.load(Ordering::SeqCst))
    }

    /// 前の失敗を出したまま、もう一度待ち受けを試している。
    fn retrying(&self) -> bool {
        self.listen_error.is_some() && matches!(self.server_transition, Some(ServerTransition::Starting { .. }))
    }

    pub(super) fn switching(&self) -> bool {
        self.server_transition.is_some() && !self.retrying()
    }
}

pub(crate) fn poll_listen_ips(root: &mut RootView, cx: &mut Context<RootView>) {
    if !root.settings.begin_network_probe(Instant::now()) {
        return;
    }
    cx.spawn(async move |this, cx| {
        let ips = cx.background_executor().spawn(async {
            hisyocode_core::sys::listen_ips()
        }).await;
        let _ = this.update(cx, |root, cx| {
            if root.settings.finish_network_probe(ips, root.live.supervisor_handle()) {
                cx.notify();
            }
        });
    })
    .detach();
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum NetworkAction {
    Keep,
    Resume,
    Rebind,
}

pub(super) fn network_selection(
    ips: &[String], preferred: Option<&str>, active: Option<&str>,
    autostart: bool, resume_when_ready: bool,
) -> (usize, NetworkAction) {
    let candidate = select_address(ips, preferred);
    let eligible = ips.get(candidate).is_some_and(|ip| ip != "127.0.0.1");
    if let Some(active) = active {
        if let Some(index) = ips.iter().position(|ip| ip == active) {
            // 新しい IP が増えても、今つながっているアドレスはそのまま使う。
            return (index, NetworkAction::Keep);
        }
        if preferred.is_none() && autostart && eligible && active != "0.0.0.0" && active != "127.0.0.1" {
            return (ips.len(), NetworkAction::Rebind);
        }
        // 差し替え先がない間はループバックを維持し、未接続の IP を表示しない。
        return (ips.len(), NetworkAction::Keep);
    }
    let action = if autostart && resume_when_ready && eligible {
        NetworkAction::Resume
    } else {
        NetworkAction::Keep
    };
    (candidate, action)
}

pub(super) fn server_host(lan: bool, ips: &[String], selected: usize) -> Option<&str> {
    if lan { ips.get(selected).map(String::as_str) } else { Some("127.0.0.1") }
}

pub(super) fn select_address(ips: &[String], preferred: Option<&str>) -> usize {
    if let Some(preferred) = preferred.filter(|ip| is_tailscale_ip(ip)) {
        // A saved tailnet address must not silently switch to the local network at login.
        return ips.iter().position(|ip| ip == preferred).unwrap_or(ips.len());
    }
    ips.iter().position(|ip| Some(ip.as_str()) == preferred)
        .or_else(|| ips.iter().position(|ip| is_tailscale_ip(ip)))
        .or_else(|| ips.iter().position(|ip| !is_tailscale_ip(ip)))
        .unwrap_or(0)
}

pub(super) fn wait_for_listen_ips(
    lan: bool, preferred: Option<&str>, wait: Duration, stop: &AtomicBool,
    mut read_ips: impl FnMut() -> Vec<String>,
) -> Result<(Vec<String>, usize), &'static str> {
    let deadline = Instant::now() + wait;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err("接続サーバーを停止しました");
        }
        let ips = read_ips();
        let selected = select_address(&ips, preferred);
        if server_host(lan, &ips, selected).is_some_and(|host| !lan || host != "127.0.0.1") {
            return Ok((ips, selected));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(LISTEN_ADDRESS_UNAVAILABLE);
        }
        std::thread::sleep(ADDRESS_RETRY_INTERVAL.min(remaining));
    }
}

fn is_tailscale_ip(ip: &str) -> bool {
    ip.parse::<std::net::Ipv4Addr>().is_ok_and(|address| {
        let value = u32::from(address);
        (value & 0xffc0_0000) == 0x6440_0000
    })
}

#[derive(Default)]
pub(super) struct ServeProcess {
    pub(super) child: Mutex<Option<Child>>,
    // Serve が既にこの待ち受けへ転送している。終了時も止めない。
    pub(super) existing: AtomicBool,
}

impl ServeProcess {
    pub(super) fn start(&self, ip: &str, expected_origin: Option<&str>, port: u16, stop: &AtomicBool) -> Result<String, String> {
        let (cli, tailnet) = crate::settings::mcp_settings::detect_tailnet()
            .ok_or("Tailscale CLI または接続情報がありません")?;
        if !tailnet.https_enabled || tailnet.ip.as_deref() != Some(ip)
            || expected_origin.is_some_and(|expected| expected != tailnet.origin)
        {
            return Err("選択したアドレスで Tailscale の HTTPS を使えません".into());
        }
        let status = hisyocode_core::sys::cmd(&cli).args(["serve", "status", "--json"])
            .output().map_err(|error| error.to_string())?;
        let config: serde_json::Value = serde_json::from_slice(&status.stdout)
            .ok().filter(|_| status.status.success()).ok_or("Tailscale Serve の状態を確認できません")?;
        let host = tailnet.origin.trim_start_matches("https://");
        if serve_forwards_to(&config, &format!("{host}:443"), port) {
            self.existing.store(true, Ordering::SeqCst);
            return Ok(tailnet.origin);
        }
        if serve_port_in_use(&config, &format!("{host}:443")) {
            return Err("Tailscale Serve のポート 443 は使用中です".into());
        }

        let stdout = {
            let mut process = self.child.lock().unwrap();
            if stop.load(Ordering::SeqCst) {
                return Err("接続サーバーを停止しました".into());
            }
            // フォアグラウンドの Serve は CLI のセッションが閉じると解除される。
            let mut child = hisyocode_core::sys::cmd(&cli)
                .args(["serve", "--https=443", "--yes", &format!("http://127.0.0.1:{port}")])
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
                .spawn().map_err(|error| error.to_string())?;
            let stdout = child.stdout.take().unwrap();
            *process = Some(child);
            stdout
        };
        let (tx, ready) = mpsc::channel();
        let expected = format!("{}/", tailnet.origin);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.trim() == expected {
                    let _ = tx.send(());
                    break;
                }
            }
        });
        if ready.recv_timeout(LISTEN_WAIT).is_ok() && !stop.load(Ordering::SeqCst) {
            return Ok(tailnet.origin);
        }
        self.stop();
        Err("Tailscale Serve を開始できません".into())
    }

    pub(super) fn running(&self) -> bool {
        let mut process = self.child.lock().unwrap();
        let Some(child) = process.as_mut() else { return self.existing.load(Ordering::SeqCst) };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                hisyocode_core::dlog::err("phone.serve.exit", &status.to_string());
                process.take();
                false
            }
            Err(error) => {
                hisyocode_core::dlog::err("phone.serve.wait", &error.to_string());
                false
            }
        }
    }

    pub(super) fn stop(&self) {
        self.existing.store(false, Ordering::SeqCst);
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = child.kill();
            hisyocode_core::dlog::ok_err("phone.serve.stop", &child.wait().map_err(|error| error.to_string()));
        }
    }
}

/// アプリが強制終了すると Serve だけが残る。次の起動ではその転送をそのまま使う。
pub(super) fn serve_forwards_to(config: &serde_json::Value, host_port: &str, port: u16) -> bool {
    let sessions = || std::iter::once(config)
        .chain(config["Foreground"].as_object().into_iter().flat_map(|sessions| sessions.values()));
    sessions().all(|session| session["AllowFunnel"][host_port] != true)
        && sessions().any(|session| {
            session["Web"][host_port]["Handlers"]["/"]["Proxy"] == format!("http://127.0.0.1:{port}")
        })
}

pub(super) fn serve_port_in_use(config: &serde_json::Value, host_port: &str) -> bool {
    !config["TCP"]["443"].is_null() || config["AllowFunnel"][host_port] == true
        || config["Foreground"].as_object().is_some_and(|sessions| {
            sessions.values().any(|session| !session["TCP"]["443"].is_null())
        })
}

pub(super) fn port_in_use_message(port: impl std::fmt::Display) -> String {
    format!("ポート {port} は使用中です")
}

fn start_server(
    bind: String, pairing_file: PathBuf, supervisor: Supervisor,
    auth: hisyocode_server::mcp::mcp_auth::Authorization, stop: Arc<AtomicBool>,
    serve: Arc<ServeProcess>, lan: bool,
    ips: Vec<String>, selected_lan: usize,
    phone_sidebar: hisyocode_server::phone::phone_sidebar::PhoneSidebar,
) -> Result<StartedServer, String> {
    if stop.load(Ordering::SeqCst) {
        return Err("接続サーバーを停止しました".into());
    }
    if let Some(parent) = pairing_file.parent() {
        fs::create_dir_all(parent).map_err(|_| "ペアリングファイルを作れません".to_string())?;
    }
    let pairing_path = pairing_file.to_string_lossy().to_string();
    let launch = launch::parse(
        ["--bind", &bind, "--pairing-file", &pairing_path],
        &Env { bind: None, pairing_file: None, relay: None, relay_room: None, relay_token_file: None, relay_token: None, e2e_base: None },
    ).map_err(|_| "hisyocode-server を起動できません".to_string())?.with_loopback(lan);
    let thread_stop = stop.clone();
    let worker_supervisor = supervisor.handle();
    let (tx, listening) = mpsc::channel::<Result<(std::net::SocketAddr, _, bool), String>>();
    let server_auth = auth.clone();
    let thread = std::thread::spawn(move || {
        let outcome = launch::run_with_mcp(launch, OsIssuer, move || CoreBackend::with_supervisor(worker_supervisor.handle())
                .with_phone_sidebar(phone_sidebar.clone())
                .with_mcp_remotes(Arc::new(crate::remote::RemoteAgent::mcp_call)),
            &thread_stop, &mut std::io::sink(), |server| {
                let _ = tx.send(Ok((server.local_addr(), server.relay_claimer(), server.has_v4_loopback())));
            }, server_auth);
        if let Err(error) = outcome {
            // 呼び出し元が下の文を記録する。5秒ごとに再試行するので、ここでは重ねて書かない。
            if !matches!(error, "bind failed" | "refused address") {
                hisyocode_core::dlog::err("connection.listen", error);
            }
            let message = if error == "bind failed" {
                port_in_use_message(bind.rsplit(':').next().unwrap_or("?"))
            } else if error == "refused address" {
                LISTEN_ADDRESS_UNAVAILABLE.to_string()
            } else {
                "接続サーバーを起動できませんでした".to_string()
            };
            let _ = tx.send(Err(message));
        }
    });
    match listening.recv_timeout(LISTEN_WAIT) {
        Ok(Ok((addr, codes, loopback))) => {
            let mcp_endpoint_error = if loopback && !stop.load(Ordering::SeqCst) {
                let result = Settings::offer_own_mcp(&auth, &supervisor, addr.port());
                hisyocode_core::dlog::ok_err("mcp.own_endpoint", &result);
                result.err()
            } else {
                None
            };
            let server = Server {
                stop, thread: Some(thread), share_codes: Some(codes), serve, https_origin: None,
                supervisor: Some(supervisor), has_loopback: loopback, late_serve_attempt: None, late_serve_starting: false,
            };
            Ok(StartedServer {
                server, addr: addr.to_string(), port: addr.port(), ips, selected_lan,
                https_auth_origin: None, mcp_endpoint_error,
            })
        }
        Ok(Err(error)) => {
            let _ = thread.join();
            serve.stop();
            Err(error)
        }
        Err(_) => {
            let _ = Server {
                stop, thread: Some(thread), share_codes: None, serve, https_origin: None,
                supervisor: None, has_loopback: false, late_serve_attempt: None, late_serve_starting: false,
            }.shutdown();
            Err("接続サーバーを起動できませんでした".into())
        }
    }
}

pub fn default_pairing_file() -> PathBuf {
    hisyocode_core::sys::home_dir().join(".hisyocode").join("pairing")
}

pub fn find_server_bin() -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(Path::to_path_buf);
        for _ in 0..6 {
            let Some(current) = dir else {
                break;
            };
            dirs.push(current.clone());
            dir = current.parent().map(Path::to_path_buf);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.clone());
        dirs.push(cwd.join("target").join("debug"));
        dirs.push(cwd.join("target").join("release"));
    }
    for dir in dirs {
        for name in ["hisyocode-server", "hisyocode-server.exe"] {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}
