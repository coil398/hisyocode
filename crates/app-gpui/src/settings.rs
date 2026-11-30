//! 設定とペアリング。hisyocode-server の起動・停止と公式の共有 URL の QR。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

use hisyocode_core::{
    agent::Supervisor, model_prefs::ModelPrefs, session::PermissionMode,
    usage_history::ModelSummary,
};
use hisyocode_core::sidebar_plugins::{PluginDescriptor, PluginKind};
use hisyocode_server::backend::CoreBackend;
use hisyocode_server::launch::{self, Env};
use hisyocode_server::pairing::OsIssuer;

use gpui::prelude::*;
use gpui::{div, px, rgb, Context, SharedString};

use crate::qr;
use crate::root::{input_field, plugin_host, settings_filter_field, Focus, InputField, RootView};
use crate::theme::{Theme, ThemePreset};
pub(crate) use crate::ui::toggle_switch;

const DEFAULT_PORT: u16 = 17_475;
const PAIR_PATH: &str = "/pair";
const PAIR_HEADER: &str = "X-Hisyocode-Pairing-Code";
const SCOPE_HEADER: &str = "X-Hisyocode-Token-Scope";
const LISTEN_WAIT: Duration = Duration::from_secs(5);

struct ListenWriter { sender: mpsc::Sender<String>, pending: Vec<u8> }

impl Write for ListenWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.pending.extend_from_slice(bytes);
        if let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line = String::from_utf8_lossy(&self.pending[..end]).into_owned();
            self.pending.drain(..=end);
            let _ = self.sender.send(line);
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

struct Server {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    share_codes: Option<hisyocode_server::ws::RelayClaimer<OsIssuer, CoreBackend>>,
}

impl Server {
    fn shutdown(mut self) {
        let _span = hisyocode_core::dlog::slow("server.stop");
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct StartedServer {
    server: Server,
    bind: String,
    addr: String,
    port: u16,
    ticket: String,
    ips: Vec<String>,
    selected_lan: usize,
}

enum ServerTransition {
    Starting {
        stop: Arc<AtomicBool>,
        result: mpsc::Receiver<Result<StartedServer, String>>,
    },
    Stopping(mpsc::Receiver<()>),
}

/// 設定パネル。接続サーバーの実行スレッドを持つ。チケットはデバッグ表示しない。
pub struct Settings {
    pub open: bool,
    pub(crate) data_generation: u64,
    pub(crate) mcp: crate::mcp_settings::McpSettings,
    pub(crate) agent_mcp: crate::agent_mcp_settings::State,
    page: Page,
    pub(crate) return_focus: Focus,
    pub(crate) focus_nav: bool,
    page_scroll: [gpui::ScrollHandle; Page::ALL.len()],
    search_scroll: gpui::ScrollHandle,
    pub(crate) query: String,
    pub(crate) search_focused: bool,
    search_index: usize,
    expanded_groups: BTreeSet<String>,
    group_filters: BTreeMap<String, String>,
    pub(crate) focused_filter: Option<String>,
    jump_to: Option<&'static str>,
    pub lan: bool,
    pub lan_ips: Vec<String>,
    pub selected_lan: usize,
    pub status: String,
    pub addr: Option<String>,
    /// 公式形式 `http://host:port/#k=ticket`。ログに出さない。
    share_url: Option<String>,
    phone_revision: u64,
    link_url: Option<String>,
    ticket: Option<String>,
    port: Option<u16>,
    pub error: Option<String>,
    pub light: bool,
    pub theme_preset: ThemePreset,
    pub provider_status: Vec<(
        &'static str,
        hisyocode_core::agent::location::Location,
        Option<hisyocode_core::provider_status::ProviderStatus>,
    )>,
    pub provider_status_loading: usize,
    pub(crate) provider_updates: BTreeMap<String, crate::root::provider_updates::UpdateRow>,
    pub(crate) provider_update_batch: Option<crate::root::provider_updates::UpdateBatch>,
    pub(crate) provider_checked: Option<std::time::Instant>,
    pub provider_status_loaded: bool,
    server: Option<Server>,
    server_transition: Option<ServerTransition>,
    pairing_file: PathBuf,
    bind: String,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("open", &self.open)
            .field("lan", &self.lan)
            .field("lan_ips", &self.lan_ips)
            .field("selected_lan", &self.selected_lan)
            .field("status", &self.status)
            .field("addr", &self.addr)
            .field("share_url", &self.share_url.as_ref().map(|_| "[redacted]"))
            .field("link_url", &self.link_url.as_ref().map(|_| "[redacted]"))
            .field("ticket", &self.ticket.as_ref().map(|_| "[redacted]"))
            .field("error", &self.error)
            .field("light", &self.light)
            .field("theme_preset", &self.theme_preset)
            .field("running", &self.server.is_some())
            .finish()
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        if let Some(ServerTransition::Starting { stop, .. }) = &self.server_transition {
            stop.store(true, Ordering::SeqCst);
        }
    }
}

impl Settings {
    pub fn new() -> Self {
        Self::with_pairing_file(default_pairing_file())
    }

    pub fn with_pairing_file(pairing_file: PathBuf) -> Self {
        let (theme, lan_ips) = Self::startup_preferences(&pairing_file);
        Self::from_startup(pairing_file, theme, lan_ips)
    }

    pub(crate) fn startup_preferences(pairing_file: &Path) -> ((bool, ThemePreset), Vec<String>) {
        (load_theme_pref(&theme_file_for(pairing_file)), hisyocode_core::sys::listen_ips())
    }

    pub(crate) fn from_startup(pairing_file: PathBuf, (light, theme_preset): (bool, ThemePreset), lan_ips: Vec<String>) -> Self {
        Self {
            open: false,
            data_generation: 0,
            mcp: crate::mcp_settings::McpSettings::new(),
            agent_mcp: Default::default(),
            page: Page::General,
            return_focus: Focus::Composer,
            focus_nav: false,
            page_scroll: std::array::from_fn(|_| gpui::ScrollHandle::new()),
            search_scroll: gpui::ScrollHandle::new(),
            query: String::new(),
            search_focused: false,
            search_index: 0,
            expanded_groups: BTreeSet::new(),
            group_filters: BTreeMap::new(),
            focused_filter: None,
            jump_to: None,
            lan: false,
            lan_ips,
            selected_lan: 0,
            status: "停止中".into(),
            addr: None,
            share_url: None,
            phone_revision: hisyocode_server::phone_auth::revision(),
            link_url: None,
            ticket: None,
            port: None,
            error: None,
            light,
            theme_preset,
            provider_status: Vec::new(),
            provider_status_loading: 0,
            provider_updates: BTreeMap::new(),
            provider_update_batch: None,
            provider_checked: None,
            provider_status_loaded: false,
            server: None,
            server_transition: None,
            pairing_file,
            bind: format!("127.0.0.1:{DEFAULT_PORT}"),
        }
    }

    pub(crate) fn scroll_key(&self, key: &str) -> bool {
        let mut offset = self.scroll().offset();
        let page = (self.scroll().bounds().size.height - px(32.)).max(px(32.));
        let max = self.scroll().max_offset().height;
        offset.y = match key {
            "pageup" => offset.y + page,
            "pagedown" => offset.y - page,
            "up" => offset.y + px(32.),
            "down" => offset.y - px(32.),
            "home" => px(0.),
            "end" => -max,
            _ => return false,
        }.clamp(-max, px(0.));
        self.scroll().set_offset(offset);
        true
    }

    pub fn toggle_light(&mut self) {
        self.light = !self.light;
        Theme::set_light(self.light);
    }

    pub fn set_theme_preset(&mut self, preset: ThemePreset) {
        self.theme_preset = preset;
        Theme::set_preset(preset);
    }

    pub(crate) fn theme_save(&self) -> impl FnOnce() -> Result<(), String> + Send + 'static {
        let (path, light, preset) = (theme_file_for(&self.pairing_file), self.light, self.theme_preset);
        move || save_theme_pref(&path, light, preset)
    }

    pub fn is_running(&self) -> bool {
        self.server.is_some()
    }

    pub fn share_url(&self) -> Option<&str> {
        self.share_url.as_deref()
    }

    pub fn issue_link_url(&mut self) -> Result<(), String> {
        if !self.is_running() || !self.lan { return Err("「同じネットワーク」で起動が必要".into()); }
        let host = self.share_host().ok_or("接続先が見つからない")?;
        if host == "127.0.0.1" { return Err("接続先が見つからない".into()); }
        let code = self.ticket.as_deref().ok_or("接続用のチケットがない")?;
        self.link_url = Some(format!("http://{host}:{}/#link={code}", self.port.ok_or("待ち受け先がない")?));
        Ok(())
    }

    pub fn revoke_link(&mut self, id: &str) -> Result<(), String> { hisyocode_core::links::revoke(id) }

    pub fn refresh_ips(&mut self) {
        self.lan_ips = hisyocode_core::sys::listen_ips();
        if self.selected_lan >= self.lan_ips.len() {
            self.selected_lan = 0;
        }
    }

    pub fn share_host(&self) -> Option<String> {
        if !self.lan {
            return Some("127.0.0.1".into());
        }
        self.lan_ips.get(self.selected_lan).cloned()
    }

    fn rebuild_share(&mut self) {
        match (self.ticket.as_deref(), self.port, self.share_host()) {
            (Some(ticket), Some(port), Some(host)) => {
                self.share_url = Some(share_url(&host, port, ticket));
            }
            _ => self.share_url = None,
        }
    }

    pub fn listen_port(&self) -> Option<u16> {
        self.port
    }

    pub fn listen_bind(&self) -> Option<String> {
        let host = self.share_host()?;
        if self.lan && host == "127.0.0.1" {
            return None;
        }
        Some(format!("{host}:{DEFAULT_PORT}"))
    }

    pub fn select_lan(&mut self, index: usize) {
        if !self.lan {
            return;
        }
        if index >= self.lan_ips.len() {
            return;
        }
        if (self.is_running() || self.server_transition.is_some()) && index != self.selected_lan {
            self.error = Some("停止してから切り替える".into());
            return;
        }
        self.selected_lan = index;
        if let Some(bind) = self.listen_bind() {
            self.bind = bind;
        }
        self.rebuild_share();
        if let (Some(host), Some(port)) = (self.share_host(), self.port) {
            self.addr = Some(format!("{host}:{port}"));
            if self.is_running() {
                self.status = format!("待ち受け中 {host}:{port}");
            }
        }
        self.error = None;
    }

    pub fn toggle_lan(&mut self) {
        if self.is_running() || self.server_transition.is_some() {
            self.error = Some("起動中は切り替えできない。一度停止する".into());
            return;
        }
        self.lan = !self.lan;
        self.refresh_ips();
        self.bind = self
            .listen_bind()
            .unwrap_or_else(|| format!("127.0.0.1:{DEFAULT_PORT}"));
        if self.lan && self.lan_ips.is_empty() {
            self.error = Some("同じネットワークのアドレスが見つからない".into());
        } else {
            self.error = None;
        }
    }

    pub fn start(&mut self, supervisor: Supervisor) -> Result<(), String> {
        if self.is_running() || self.server_transition.is_some() {
            return Ok(());
        }
        let pairing_file = self.pairing_file.clone();
        let auth = self.mcp.auth.clone();
        let (lan, selected_lan) = (self.lan, self.selected_lan);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let (tx, result) = mpsc::channel();
        std::thread::Builder::new().name("share-start".into()).spawn(move || {
            let _span = hisyocode_core::dlog::slow("server.start");
            let started = (|| {
                let ips = hisyocode_core::sys::listen_ips();
                let selected = if selected_lan < ips.len() { selected_lan } else { 0 };
                let host = server_host(lan, &ips, selected)
                    .filter(|host| !lan || *host != "127.0.0.1")
                    .ok_or("同じネットワークのアドレスが見つからない")?;
                let bind = format!("{host}:{DEFAULT_PORT}");
                start_server(bind, host, pairing_file, supervisor, auth, worker_stop, selected)
            })();
            if let Err(mpsc::SendError(Ok(started))) = tx.send(started) {
                started.server.shutdown();
            }
        }).map_err(|error| error.to_string())?;
        self.error = None;
        self.status = "開始中".into();
        self.server_transition = Some(ServerTransition::Starting { stop, result });
        Ok(())
    }

    pub fn start_on(&mut self, bind: &str, supervisor: Supervisor) -> Result<(), String> {
        if self.is_running() || self.server_transition.is_some() {
            return Ok(());
        }
        let host = self.share_host().unwrap_or_else(|| "127.0.0.1".into());
        let started = start_server(
            bind.into(), &host, self.pairing_file.clone(), supervisor, self.mcp.auth.clone(),
            Arc::new(AtomicBool::new(false)), self.selected_lan,
        )?;
        self.apply_started(started);
        Ok(())
    }

    fn apply_started(&mut self, started: StartedServer) {
        self.bind = started.bind;
        self.ticket = Some(started.ticket);
        self.port = Some(started.port);
        self.lan_ips = started.ips;
        self.selected_lan = started.selected_lan;
        self.rebuild_share();
        self.error = if self.lan && self.share_url.is_none() {
            Some("同じネットワークのアドレスが見つからず QR を出せない".into())
        } else {
            None
        };
        self.addr = Some(self.share_host().map_or_else(
            || if self.lan { format!("0.0.0.0:{}", started.port) } else { started.addr },
            |host| format!("{host}:{}", started.port),
        ));
        self.status = format!("待ち受け中 {}", self.addr.as_deref().unwrap_or_default());
        self.server = Some(started.server);
    }

    pub(crate) fn poll_phone_devices(&mut self) -> bool {
        let revision = hisyocode_server::phone_auth::revision();
        std::mem::replace(&mut self.phone_revision, revision) != revision
            && self.open && self.page == Page::Connection
    }

    pub(crate) fn poll_server(&mut self) -> bool {
        match self.server_transition.take() {
            Some(ServerTransition::Starting { stop, result }) => {
                let outcome = match result.try_recv() {
                    Ok(outcome) => outcome,
                    Err(mpsc::TryRecvError::Empty) => {
                        self.server_transition = Some(ServerTransition::Starting { stop, result });
                        return false;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => Err("待ち受け開始を確認できない".into()),
                };
                if stop.load(Ordering::SeqCst) {
                    if let Ok(started) = outcome {
                        self.stop_server(started.server);
                    } else {
                        self.mcp.auth.clear_pending();
                        self.status = "停止中".into();
                    }
                } else {
                    match outcome {
                        Ok(started) => self.apply_started(started),
                        Err(error) => {
                            self.status = "停止中".into();
                            self.error = Some(error);
                        }
                    }
                }
                true
            }
            Some(ServerTransition::Stopping(result)) => {
                if matches!(result.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                    self.server_transition = Some(ServerTransition::Stopping(result));
                    return false;
                }
                self.status = "停止中".into();
                true
            }
            None => false,
        }
    }

    fn stop_server(&mut self, server: Server) {
        let (tx, result) = mpsc::channel();
        let auth = self.mcp.auth.clone();
        server.stop.store(true, Ordering::SeqCst);
        std::thread::spawn(move || {
            server.shutdown();
            auth.clear_pending();
            let _ = tx.send(());
        });
        self.status = "停止処理中".into();
        self.server_transition = Some(ServerTransition::Stopping(result));
    }

    pub(crate) fn stop_background(&mut self) -> Result<(), String> {
        self.clear_share();
        if let Some(ServerTransition::Starting { stop, .. }) = &self.server_transition {
            stop.store(true, Ordering::SeqCst);
            self.status = "停止処理中".into();
        } else if let Some(server) = self.server.take() {
            self.stop_server(server);
        }
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), String> {
        if self.server_transition.is_some() {
            return self.stop_background();
        }
        if let Some(server) = self.server.take() {
            server.shutdown();
        }
        self.mcp.auth.clear_pending();
        self.clear_share();
        self.status = "停止中".into();
        Ok(())
    }

    fn clear_share(&mut self) {
        self.mcp.pending = None;
        self.mcp.issued = None;
        self.share_url = None;
        self.link_url = None;
        self.ticket = None;
        self.port = None;
        self.addr = None;
        self.error = None;
    }

    fn server_toggle_on(&self) -> bool {
        self.is_running() || matches!(&self.server_transition, Some(ServerTransition::Starting { stop, .. })
            if !stop.load(Ordering::SeqCst))
    }
}

fn server_host(lan: bool, ips: &[String], selected: usize) -> Option<&str> {
    if lan { ips.get(selected).map(String::as_str) } else { Some("127.0.0.1") }
}

fn start_server(
    bind: String, host: &str, pairing_file: PathBuf, supervisor: Supervisor,
    auth: hisyocode_server::mcp_auth::Authorization, stop: Arc<AtomicBool>, selected: usize,
) -> Result<StartedServer, String> {
    if stop.load(Ordering::SeqCst) {
        return Err("待ち受けを停止した".into());
    }
    if let Some(parent) = pairing_file.parent() {
        fs::create_dir_all(parent).map_err(|_| "ペアリングファイルを作れない".to_string())?;
    }
    let pairing_path = pairing_file.to_string_lossy().to_string();
    let launch = launch::parse(
        ["--bind", &bind, "--pairing-file", &pairing_path],
        &Env { bind: None, pairing_file: None, relay: None, relay_room: None, relay_token_file: None, relay_token: None, e2e_base: None },
    ).map_err(|_| "hisyocode-server を起動できない".to_string())?;
    let thread_stop = stop.clone();
    let (tx, rx) = mpsc::channel();
    let (codes, share_codes) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let mut out = ListenWriter { sender: tx, pending: Vec::new() };
        let _ = launch::run_with_mcp(launch, OsIssuer, move || CoreBackend::with_supervisor(supervisor.handle())
                .with_mcp_remotes(Arc::new(crate::remote::RemoteAgent::mcp_call)),
            &thread_stop, &mut out, |server| { let _ = codes.send(server.relay_claimer()); }, auth);
    });
    let mut server = Server { stop, thread: Some(thread), share_codes: None };
    let outcome = (|| {
        let addr = rx.recv_timeout(LISTEN_WAIT).ok()
            .and_then(|line| line.strip_prefix("listening ").filter(|addr| !addr.is_empty()).map(str::to_string))
            .ok_or("待ち受け開始を確認できない")?;
        if server.stop.load(Ordering::SeqCst) {
            return Err("待ち受けを停止した".into());
        }
        server.share_codes = share_codes.recv_timeout(LISTEN_WAIT).ok();
        let port = port_of(&addr).unwrap_or(DEFAULT_PORT);
        let ticket = issue_ticket(&pairing_file, host, port)?;
        let ips = hisyocode_core::sys::listen_ips();
        let selected_lan = if selected < ips.len() { selected } else { 0 };
        Ok((addr, port, ticket, ips, selected_lan))
    })();
    match outcome {
        Ok((addr, port, ticket, ips, selected_lan)) =>
            Ok(StartedServer { server, bind, addr, port, ticket, ips, selected_lan }),
        Err(error) => {
            server.shutdown();
            Err(error)
        }
    }
}

/// 公式の共有 URL。トークンはフラグメントの `k`。クエリには置かない。
pub fn share_url(host: &str, port: u16, ticket: &str) -> String {
    format!("http://{host}:{port}/#k={ticket}")
}

pub fn ticket_from_pair_body(body: &str) -> Option<String> {
    let key = "\"ticket\"";
    let rest = body.split(key).nth(1)?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let ticket = &rest[..end];
    if ticket.is_empty() {
        None
    } else {
        Some(ticket.to_string())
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

fn port_of(addr: &str) -> Option<u16> {
    addr.rsplit(':').next()?.parse().ok()
}

fn issue_ticket(pairing_file: &Path, host: &str, port: u16) -> Result<String, String> {
    let code = fs::read_to_string(pairing_file)
        .map_err(|_| "ペアリングファイルが読めない".to_string())?;
    let code = code.trim();
    if code.is_empty() {
        return Err("ペアリングファイルが空".into());
    }
    redeem_ticket(host, port, code)
}

fn redeem_ticket(host: &str, port: u16, code: &str) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(
        &format!("{host}:{port}").parse().map_err(|_| "接続先を確認".to_string())?,
        Duration::from_secs(2),
    )
    .map_err(|_| "サーバーに接続できない".to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!(
        "GET {PAIR_PATH} HTTP/1.1\r\nHost: {host}:{port}\r\n{PAIR_HEADER}: {code}\r\n{SCOPE_HEADER}: write\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|_| "ペアリング要求を送れない".to_string())?;
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .map_err(|_| "ペアリング応答が読めない".to_string())?;
    let text = String::from_utf8_lossy(&buf);
    let Some((_, body)) = text.split_once("\r\n\r\n") else {
        return Err("接続用のチケットを発行できない".into());
    };
    ticket_from_pair_body(body).ok_or_else(|| "接続用のチケットを発行できない".into())
}

fn theme_file_for(pairing_file: &Path) -> PathBuf {
    pairing_file
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("ui-theme"))
        .unwrap_or_else(|| hisyocode_core::sys::home_dir().join(".hisyocode").join("ui-theme"))
}

fn parse_theme_pref(text: &str) -> (bool, ThemePreset) {
    let raw = text.trim();
    if raw.is_empty() {
        return (false, ThemePreset::Default);
    }
    if let Some((mode, preset)) = raw.split_once(':') {
        return (mode.trim().eq_ignore_ascii_case("light"), ThemePreset::from_id(preset));
    }
    if raw.eq_ignore_ascii_case("light") {
        return (true, ThemePreset::Default);
    }
    if raw.eq_ignore_ascii_case("dark") {
        return (false, ThemePreset::Default);
    }
    (false, ThemePreset::from_id(raw))
}

fn format_theme_pref(light: bool, preset: ThemePreset) -> String {
    let mode = if light { "light" } else { "dark" };
    if preset == ThemePreset::Default {
        mode.to_owned()
    } else {
        format!("{mode}:{}", preset.id())
    }
}

fn load_theme_pref(path: &Path) -> (bool, ThemePreset) {
    fs::read_to_string(path)
        .map(|text| parse_theme_pref(&text))
        .unwrap_or((false, ThemePreset::Default))
}

fn provider_status_view(status: &hisyocode_core::provider_status::ProviderStatus) -> (String, bool) {
    let label = match status.installed {
        Some(false) => "未導入",
        _ => match status.auth {
            hisyocode_core::provider_status::AuthState::Authenticated => "ログイン中",
            hisyocode_core::provider_status::AuthState::Unauthenticated => "未ログイン",
            hisyocode_core::provider_status::AuthState::Unknown => "不明",
        },
    };
    (label.into(), status.installed != Some(false) && status.auth != hisyocode_core::provider_status::AuthState::Authenticated)
}

fn save_theme_pref(path: &Path, light: bool, preset: ThemePreset) -> Result<(), String> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    fs::write(path, format_theme_pref(light, preset)).map_err(|error| error.to_string())
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PanelRequest {
    pub generation: u64,
    pub page: Page,
    pub cwd: Option<PathBuf>,
    pub share_url: Option<String>,
    pub data_revision: (u64, u64, u64),
}

pub(crate) enum UsageInput {
    Pending,
    Saved(ModelSummary),
    Sessions(Vec<hisyocode_core::session::Session>),
}

impl UsageInput {
    pub(crate) fn load(self, models: &hisyocode_core::model_catalog::ModelCatalog) -> String {
        use hisyocode_core::usage_dash;
        let summary = match self {
            Self::Pending => return "集計中…".to_owned(),
            Self::Saved(summary) => summary,
            Self::Sessions(sessions) => usage_dash::by_model(&sessions),
        };
        usage_dash::format(&summary, |id| models.display_name_for_id(id).to_owned())
    }
}

pub(crate) struct PanelData {
    pub request: Option<PanelRequest>,
    preferences: Arc<ModelPrefs>,
    key_groups: BTreeMap<&'static str, Vec<String>>,
    history_files: Option<u32>,
    usage_summary: String,
    qr: Option<Arc<qr::Qr>>,
    service_supported: bool,
    project_cwd: Option<PathBuf>,
    repo_lines: Vec<String>,
    comment_lines: Vec<String>,
    action_lines: Vec<String>,
    schedule_lines: String,
    service: hisyocode_core::resident::Status,
    links: Vec<hisyocode_core::links::Link>,
}

impl Default for PanelData {
    fn default() -> Self {
        Self {
            request: None, preferences: Arc::default(),
            key_groups: BTreeMap::new(), history_files: None, usage_summary: String::new(), qr: None,
            service_supported: false, project_cwd: None, repo_lines: Vec::new(), comment_lines: Vec::new(),
            action_lines: Vec::new(), schedule_lines: String::new(),
            service: hisyocode_core::resident::Status::unregistered(), links: Vec::new(),
        }
    }
}

impl PanelData {
    pub(crate) fn load(
        home: &Path, request: PanelRequest, prefs: Arc<ModelPrefs>, usage_summary: String,
        prior_qr: Option<Arc<qr::Qr>>, history_files: Option<u32>,
    ) -> Self {
        use hisyocode_core::{diff_comments, project_actions, schedule};
        let _span = hisyocode_core::dlog::slow("settings.page.load");
        let cwd = request.cwd.as_deref();
        let qr = prior_qr.or_else(|| request.share_url.as_deref().and_then(|url| {
            let _span = hisyocode_core::dlog::slow("settings.share.qr");
            qr::encode(url).ok().map(Arc::new)
        }));
        let history_files = if request.page == Page::Data {
            history_files.or_else(|| {
                let _span = hisyocode_core::dlog::slow("settings.history.count");
                Some(hisyocode_core::event_replay::usage(home).files)
            })
        } else {
            None
        };
        let mut data = Self {
            preferences: prefs,
            key_groups: crate::keys::display_groups(home),
            service_supported: hisyocode_core::resident::detect().is_some(),
            service: hisyocode_core::resident::status(home),
            links: hisyocode_core::links::list().unwrap_or_default(),
            usage_summary, qr, history_files, ..Default::default()
        };
        if let Some(cwd) = cwd {
            data.project_cwd = Some(cwd.to_path_buf());
            if hisyocode_core::checkpoint::git_context(cwd).is_some()
                || !hisyocode_core::project_repos::load(cwd).roots.is_empty()
            {
                data.repo_lines = crate::root::repo_lines(cwd);
            }
            data.comment_lines = diff_comments::list(home, cwd).iter()
                .map(|item| format!("{} {}:{} {}", item.id, item.file, item.line, item.body)).collect();
            data.action_lines = project_actions::load(cwd).actions.iter()
                .map(|item| format!("{} {}", item.id, item.label)).collect();
            data.schedule_lines = schedule::load(cwd).jobs.iter()
                .map(|job| format!("{} {} {}分", job.id, job.action_id, job.every_mins))
                .collect::<Vec<_>>().join(" / ");
        }
        data.request = Some(request);
        data
    }

    pub(crate) fn cached_qr(&self, request: &PanelRequest) -> Option<Arc<qr::Qr>> {
        self.request.as_ref().filter(|old| old.share_url == request.share_url)?;
        self.qr.clone()
    }

    pub(crate) fn cached_history_count(&self, request: &PanelRequest) -> Option<u32> {
        self.request.as_ref().filter(|old| {
            old.generation == request.generation && old.data_revision.0 == request.data_revision.0
        })?;
        self.history_files
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Page {
    #[default]
    General,
    Providers,
    Plugins,
    Mcp,
    Permissions,
    Keys,
    Connection,
    Sharing,
    Data,
    Resources,
    Project,
    About,
}

impl Page {
    const ALL: [Self; 12] = [
        Self::General, Self::Providers, Self::Plugins, Self::Permissions, Self::Keys,
        Self::Connection, Self::Sharing, Self::Mcp, Self::Data, Self::Resources, Self::Project, Self::About,
    ];

    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Resources => "resources",
            Self::Providers => "providers",
            Self::Plugins => "plugins",
            Self::Mcp => "agent-mcp",
            Self::Permissions => "permissions",
            Self::Keys => "keys",
            Self::Connection => "connection",
            Self::Sharing => "sharing",
            Self::Data => "data",
            Self::Project => "project",
            Self::About => "about",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::General => "一般",
            Self::Resources => "リソース",
            Self::Providers => "プロバイダー",
            Self::Plugins => "プラグイン",
            Self::Mcp => "MCP",
            Self::Permissions => "権限",
            Self::Keys => "キー",
            Self::Connection => "接続",
            Self::Sharing => "共有とアクセス",
            Self::Data => "データ",
            Self::Project => "プロジェクト",
            Self::About => "情報",
        }
    }

    fn groups(self) -> &'static [Group] {
        match self {
            Self::Resources => &[Group::Settings("", &[Row("resources", "リソース使用量", "")])],
            Self::General => &[
                Group::Settings("表示", &[
                    Row("theme", "テーマ", ""),
                    Row("color-theme", "カラーセット", ""),
                    Row("text-size", "文字の大きさ", ""),
                    Row("language", "言語", ""),
                    Row("settings.toggleResources", "リソース使用量を表示", ""),
                    Row("workspace.toggleGrouping", "ワークスペースでまとめる", ""),
                ]),
                Group::Settings("動き", &[
                    Row("features.toggleAutoWorktree", "worktree を自動で作る", "新規スレッドを別の worktree で開始"),
                    Row("features.toggleAutoTitle", "タイトルを自動で付ける", ""),
                    Row("titles.setInstructions", "タイトルの指示文", ""),
                    Row("features.toggleWorking", "実行中の見出し", ""),
                    Row("features.toggleSendKey", "Shift+Enter で送信", "オフなら Enter で送信、Shift+Enter で改行"),
                    Row("features.toggleAutoPrLink", "PR を自動でひも付ける", ""),
                    Row("features.toggleSuggest", "次の入力を提案", ""),
                    Row("features.toggleAutoSettle", "自動完了", "応答後に自動で完了"),
                    Row("features.toggleAutoCompact", "会話を自動で圧縮", ""),
                    Row("compact-threshold", "圧縮を始める使用率", ""),
                ]),
                Group::Settings("送信前の圧縮", &[
                    Row("features.toggleCacheCompact", "キャッシュ切れ後は圧縮してから送る", ""),
                    Row("cache-compact-tokens", "圧縮を始めるトークン数", ""),
                    Row("cache-compact-claude-ttl", "Claude のキャッシュ期限", ""),
                    Row("features.toggleCodexCacheCompact", "Codex でも圧縮", ""),
                    Row("cache-compact-codex-ttl", "Codex のキャッシュ期限", ""),
                    Row("features.toggleOpenCodeCacheCompact", "OpenCode でも圧縮", ""),
                    Row("cache-compact-opencode-ttl", "OpenCode のキャッシュ期限", ""),
                ]),
            ],
            Self::Providers => &[
                Group::Settings("この PC と WSL", &[
                    Row("provider-status", "導入・ログイン状態", ""),
                    Row("provider-versions", "プロバイダーのバージョン", ""),
                ]),
                Group::Settings("プロジェクト", &[
                    Row("project-providers", "プロバイダーの有効・無効", ""),
                ]),
                Group::Settings("モデル", &[
                    Row("model-visibility", "モデルの表示・非表示", ""),
                    Row("model-prices", "モデルの価格", ""),
                ]),
            ],
            Self::Plugins => &[
                Group::Settings("左サイドバー", &[
                    Row("plugins-visibility", "左サイドバーに表示", ""),
                    Row("plugins-position", "表示位置", ""),
                ]),
                Group::BuiltinPlugins,
                Group::Settings("Web プラグイン", &[
                    Row("plugins-custom", "カスタムプラグイン", ""),
                ]),
            ],
            Self::Permissions => &[
                Group::Settings("新規スレッド", &[
                    Row("default-permission", "既定の承認方法", ""),
                ]),
            ],
            Self::Keys => &[
                Group::Settings("ショートカット", &[
                    Row("keys.reset", "キー割り当ての初期化", ""),
                    Row("keys.list", "キー割り当て", ""),
                ]),
            ],
            Self::Connection => &[
                Group::Settings("接続サーバー", &[
                    Row("server", "接続サーバー", ""),
                    Row("listen-scope", "接続できる端末", ""),
                    Row("listen-address", "待ち受けアドレス", ""),
                    Row("share-qr", "接続用 QR", ""),
                    Row("login-startup", "ログオン時に起動", ""),
                ]),
                Group::Settings("スマホ", &[
                    Row("phone-devices", "つないだ端末", ""),
                    Row("phone-apns", "プッシュ通知", ""),
                ]),
                Group::Settings("他の PC", &[
                    Row("link-url", "他の PC からつなぐ URL", ""),
                    Row("linked-pcs", "つないだ PC", ""),
                ]),
            ],
            Self::Mcp => &[Group::Settings("", &[Row("agent-mcp", "MCP", "")])],
            Self::Sharing => &[Group::Settings("", &[Row("mcp", "外部アプリの接続", "")])],
            Self::Data => &[
                Group::Settings("会話履歴", &[
                    Row("history", "会話の記録", ""),
                    Row("thread.export", "会話の書き出し", "選択中の会話を Markdown で保存"),
                ]),
                Group::Settings("", &[
                    Row("usage", "使用量", ""),
                ]),
            ],
            Self::About => &[
                Group::Settings("hisyocode", &[
                    Row("version", "バージョン", ""),
                    Row("log-path", "ログの場所", ""),
                    Row("diagnostics.export", "診断の書き出し", "調査用ログをまとめて保存"),
                ]),
            ],
            Self::Project => &[
                Group::Settings("", &[
                    Row("project.identity", "プロジェクト", ""),
                    Row("repository", "リポジトリ", ""),
                    Row("diff-comments", "差分コメント", ""),
                    Row("project-actions", "アクション", ""),
                    Row("running-servers", "起動中のサーバー", ""),
                    Row("schedule", "予定", "アクションの定期実行"),
                    Row("issues", "Issue", ""),
                    Row("settings.resetProject", "プロジェクト設定を戻す", ""),
                ]),
            ],
        }
    }
}

enum Group {
    Settings(&'static str, &'static [Row]),
    BuiltinPlugins,
}

impl Group {
    fn title(&self) -> &'static str {
        match self {
            Self::Settings(title, _) => title,
            Self::BuiltinPlugins => "組み込み",
        }
    }

    fn rows(&self) -> impl Iterator<Item = SettingsRow> {
        let (settings, plugins) = match self {
            Self::Settings(_, rows) => (*rows, &[][..]),
            Self::BuiltinPlugins => (&[][..], plugin_host::builtins()),
        };
        settings.iter().copied().map(SettingsRow::Setting)
            .chain(plugins.iter().map(SettingsRow::Plugin))
    }
}

#[derive(Clone, Copy)]
struct Row(&'static str, &'static str, &'static str);

#[derive(Clone, Copy)]
enum SettingsRow {
    Setting(Row),
    Plugin(&'static PluginDescriptor),
}

impl SettingsRow {
    fn id(self) -> &'static str {
        match self {
            Self::Setting(row) => row.0,
            Self::Plugin(desc) => &desc.id,
        }
    }

    fn label(self) -> SharedString {
        match self {
            Self::Setting(row) => row.1.into(),
            Self::Plugin(desc) => format!("{} をつなぐ", desc.name).into(),
        }
    }

    fn search_id(self) -> String {
        match self {
            Self::Plugin(desc) if desc.kind == PluginKind::WebPage => format!("plugin-{}", desc.id),
            _ => self.id().to_owned(),
        }
    }
}

fn search_rows(query: &str) -> impl Iterator<Item = (Page, SettingsRow)> {
    let query = query.trim().to_lowercase();
    Page::ALL.into_iter().flat_map(|page| {
        page.groups().iter().flat_map(move |group| group.rows().map(move |row| (page, row)))
    }).filter(move |(_, row)| {
        row.label().to_lowercase().contains(&query)
            || matches!(row, SettingsRow::Setting(Row(_, _, description)) if description.to_lowercase().contains(&query))
    })
}

impl Settings {
    pub(crate) fn page(&self) -> Page { self.page }

    pub(crate) fn restore_page(&mut self, id: &str) {
        self.page = Page::ALL.into_iter().find(|page| page.id() == id).unwrap_or_default();
    }

    pub(crate) fn select_page(&mut self, page: Page) {
        if page != Page::Sharing { self.mcp.issued = None; }
        self.page = page;
        self.query.clear();
        self.search_focused = false;
        self.focused_filter = None;
        self.jump_to = None;
        self.error = None;
    }

    pub(crate) fn move_page(&mut self, delta: isize) {
        let index = self.page as usize;
        self.select_page(Page::ALL[index.saturating_add_signed(delta).min(Page::ALL.len() - 1)]);
    }

    pub(crate) fn set_query(&mut self, query: String) {
        self.query = query;
        self.search_index = 0;
        self.search_scroll.set_offset(gpui::point(px(0.), px(0.)));
    }

    pub(crate) fn filter_text(&self) -> &str {
        self.focused_filter.as_ref().and_then(|id| self.group_filters.get(id))
            .map_or("", String::as_str)
    }

    pub(crate) fn set_filter_text(&mut self, text: String) {
        if let Some(id) = &self.focused_filter {
            self.group_filters.insert(id.clone(), text);
        }
    }

    fn jump(&mut self, page: Page, id: &'static str) {
        self.select_page(page);
        self.jump_to = Some(id);
    }

    pub(crate) fn scroll(&self) -> &gpui::ScrollHandle {
        &self.page_scroll[self.page as usize]
    }
}

fn matches(root: &RootView) -> impl Iterator<Item = (Page, SettingsRow)> + '_ {
    search_rows(&root.settings.query).filter(|(_, row)| row_available(root, *row))
}

pub(crate) fn move_search(root: &mut RootView, delta: isize) {
    let last = matches(root).count().saturating_sub(1);
    let settings = &mut root.settings;
    settings.search_index = settings.search_index.saturating_add_signed(delta).min(last);
    settings.search_scroll.scroll_to_item(settings.search_index);
}

pub(crate) fn submit_search(root: &mut RootView) {
    let result = matches(root).nth(root.settings.search_index);
    if let Some((page, row)) = result {
        root.settings.jump(page, row.id());
        root.remember_settings_page();
    }
}

fn meaningfully_present(value: &str) -> bool {
    !matches!(value.trim(), "" | "なし" | "設定なし" | "未確認" | "未取得")
}

fn row_available(root: &RootView, row: SettingsRow) -> bool {
    let SettingsRow::Setting(row) = row else {
        return true;
    };
    let settings = &root.settings;
    let data = &root.frame_data().settings;
    let project_loaded = data.project_cwd.is_some()
        && root.settings_project_path() == data.project_cwd;
    match row.0 {
        "provider-versions" => root.last_probes.as_deref().is_some_and(meaningfully_present),
        "project-providers" => root.settings_cwd().is_some(),
        "listen-address" => settings.lan && !settings.lan_ips.is_empty(),
        "share-qr" => settings.share_url().is_some(),
        "login-startup" => data.service_supported,
        "project.identity" | "repository" | "project-actions" | "schedule" | "issues" | "settings.resetProject" =>
            root.settings_project_path().is_some(),
        "diff-comments" => project_loaded && !data.comment_lines.is_empty(),
        "running-servers" => !root.running_server_ids().is_empty(),
        _ => true,
    }
}

pub(crate) fn element(root: &mut RootView, viewport_width: f32, cx: &mut Context<RootView>) -> impl IntoElement {
    let jump_to = root.settings.jump_to.take();
    let settings = &root.settings;
    let page = settings.page;
    let theme = Theme::current();
    let cwd = root.settings_cwd();
    let title = if page == Page::Project {
        cwd.map(|path| path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned())
            .unwrap_or_else(|| page.title().into())
    } else {
        page.title().into()
    };

    let mut nav = div().id("settings-nav-items").flex().flex_col().min_h_0()
        .overflow_y_scroll().track_scroll(&settings.search_scroll).gap_1().pb_3();
    if settings.query.trim().is_empty() {
        nav = nav.children(Page::ALL.into_iter().map(|entry| {
            nav_item(format!("settings-nav-{}", entry.id()), entry.title(), entry == page, theme)
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                    root.hermes.editing = None;
                    root.plugins.settings_editing = None;
                    root.settings.select_page(entry);
                    root.remember_settings_page();
                    root.focus = Focus::Settings;
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                }))
        }));
    } else {
        let results: Vec<_> = matches(root).collect();
        nav = nav.children(results.into_iter().enumerate().map(|(index, (page, row))| {
                nav_item(format!("settings-result-{}", row.search_id()), row.label(), index == settings.search_index, theme)
                    .child(hint(page.title(), theme))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                        root.hermes.editing = None;
                        root.plugins.settings_editing = None;
                        root.settings.jump(page, row.id());
                        root.remember_settings_page();
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))
            }));
    }

    let content_width = gpui::px((viewport_width - 212. - 48.).clamp(0., 960.));
    let mut content = div().id("settings-scroll").debug_selector(|| "settings-scroll".into())
        .flex().flex_col().items_center().flex_1().min_h_0().overflow_y_scroll()
        .track_scroll(settings.scroll()).px_6().pb_6();
    let mut row_index = 0;
    let mut shown_groups = 0usize;
    for group in page.groups() {
        let title = group.title();
        let rows = group.rows().filter(|row| row_available(root, *row));
        let mut group_has_row = false;
        for (index, row) in rows.enumerate() {
            group_has_row = true;
            if jump_to == Some(row.id()) {
                settings.scroll().scroll_to_top_of_item(row_index);
            }
            row_index += 1;
            let show_divider = index == 0 && !title.is_empty() && shown_groups > 0;
            content = content.child(div().w(content_width).min_w_0().flex_shrink_0()
                .when(show_divider, |section| section.mt_3().pt_1().border_t_1().border_color(rgb(theme.line)))
                .when(index == 0 && !title.is_empty(), |section| section.child(section_label(title, theme)))
                .child(match row {
                    SettingsRow::Setting(row) => render_row(root, row, theme, cx),
                    SettingsRow::Plugin(desc) => match plugin_host::native_plugin(&desc.id) {
                        Some(plugin) => plugin.render_settings(root, theme, cx),
                        None => root.render_web_plugin_settings(&desc.id, theme, cx),
                    },
                }));
        }
        if group_has_row {
            shown_groups += 1;
        }
    }

    div().id("settings-panel").debug_selector(|| "settings-panel".into())
        .size_full().flex().overflow_hidden()
        .child(div().w(px(212.)).flex_shrink_0().min_h_0().flex().flex_col()
            .bg(rgb(theme.bg[0])).border_r_1().border_color(rgb(theme.line)).px_3().gap_3()
            .child(div().pt_5().px_2().text_size(crate::theme::TEXT_LG)
                .font_weight(gpui::FontWeight::SEMIBOLD).child("設定"))
            .child(div().id("settings-search").debug_selector(|| "settings-search".into())
                .min_w_0().h(px(34.)).flex().items_center().gap_2().px_2()
                .rounded(crate::theme::R_SM).border_1().bg(rgb(theme.bg[1])).cursor_text()
                .border_color(rgb(if settings.search_focused { theme.ring } else { theme.line_strong }))
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(|root, _, window, cx| {
                    root.hermes.editing = None;
                    root.plugins.settings_editing = None;
                    root.settings.focused_filter = None;
                    root.settings.search_focused = true;
                    root.focus = Focus::Settings;
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                }))
                .child(div().flex_1().min_w_0().child(input_field(
                    &root.text_input, InputField::SettingsSearch, &settings.query, "設定を検索", cx,
                )))
                .child(
                    crate::ui::icon_close_button("settings-search-clear", theme)
                        .debug_selector(|| "settings-search-clear".into())
                        .on_click(cx.listener(|root, _: &gpui::ClickEvent, window, cx| {
                            let had_query = !root.settings.query.is_empty();
                            root.settings.set_query(String::new());
                            root.settings.search_focused = had_query;
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })),
                ))
            .child(nav))
        .child(div().flex().flex_col().flex_1().min_w_0().min_h_0()
            .child(div().flex().items_start().justify_between().gap_3().px_6().pt_5().pb_3()
                .flex_shrink_0().border_b_1().border_color(rgb(theme.line))
                .child(div().min_w_0().text_size(crate::theme::TEXT_XL)
                    .font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                .child(crate::ui::icon_close_button("settings-close", theme)
                    .debug_selector(|| "settings-close".into())
                    .tab_index(2)
                    .tooltip(crate::theme::tooltip("閉じる · Esc"))
                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        let _ = root.dispatch("settings.close");
                        cx.notify();
                    }))))
            .when_some(
                root.last_error
                    .as_ref()
                    .or_else(|| (page != Page::Sharing).then_some(root.settings.error.as_ref()).flatten()),
                |panel, error| {
                    panel.child(div().px_6().py_1().text_color(rgb(theme.danger)).child(error.clone()))
                },
            )
            .when_some(root.fill.status.as_deref(), |panel, status| {
                panel.child(div().id("settings-command-result").px_6().py_1().max_h(px(100.)).overflow_y_scroll()
                    .child(crate::session_list::stacked_text(status, theme, None)))
            })
            .child(content)
            .when(page == Page::Providers && root.active_login_terminal_ref().is_some(), |page| {
                page.child(div().id("settings-login-terminal").px_6().pb_3().max_h(px(190.)).overflow_y_scroll()
                    .child(root.render_login_terminal(cx)))
            }))
}

fn nav_item(id: String, label: impl Into<SharedString>, active: bool, theme: Theme) -> gpui::Stateful<gpui::Div> {
    let selector = id.clone();
    let label = label.into();
    let caption = div().flex().items_center().gap_2().child(label.clone());
    #[cfg(test)]
    let caption = crate::theme::hover_test::measure_label(caption, label);
    div().id(SharedString::from(id)).debug_selector(move || selector.clone())
        .flex().flex_col().justify_center().min_h(px(36.)).flex_shrink_0().px_2().py_1()
        .rounded(crate::theme::R_SM).cursor_pointer()
        .bg(rgb(if active { theme.bg[2] } else { theme.bg[0] }))
        .text_color(rgb(if active { theme.fg[0] } else { theme.fg[1] }))
        .when(active, |item| item.font_weight(gpui::FontWeight::SEMIBOLD))
        .hover(move |style| {
            let style = style.bg(rgb(theme.bg[2])).text_color(rgb(theme.fg[0]));
            if active { style.font_weight(gpui::FontWeight::SEMIBOLD) } else { style }
        })
        .child(caption)
}

fn render_row(root: &RootView, row: Row, theme: Theme, cx: &mut Context<RootView>) -> gpui::AnyElement {
    use hisyocode_core::settings_layers::Layer;
    let Row(id, label, description) = row;
    if id == "resources" { return root.resource_page(theme).into_any_element(); }
    if id == "agent-mcp" { return crate::agent_mcp_settings::element(root, theme, cx).into_any_element(); }
    if id == "mcp" { return crate::mcp_settings::element(root, theme, cx).into_any_element(); }
    if id == "plugins-visibility" { return root.render_plugins_visibility_settings(theme, cx); }
    if id == "plugins-position" { return root.render_plugins_position_settings(theme, cx); }
    if id == "plugins-custom" { return root.render_custom_plugins_settings(theme, cx); }
    let settings = &root.settings;
    let frame = root.frame_data();
    let features = &frame.features;
    let data = &frame.settings;
    let mut details = div().flex().flex_col().min_w_0().pl_3();
    let mut subtitle = description.to_owned();
    let control = match id {
        "theme" => div().flex().items_center().gap_2()
            .child(hint(if settings.light { "ライト" } else { "ダーク" }, theme))
            .child(toggle(cx, "settings-theme", "ライト", settings.light, theme, "settings.toggleTheme"))
            .into_any_element(),
        "color-theme" => div()
            .flex()
            .flex_wrap()
            .justify_end()
            .gap_1()
            .children(ThemePreset::ALL.into_iter().map(|preset| {
                let active = settings.theme_preset == preset;
                let preview = preset.theme(settings.light);
                let id = format!("settings-color-theme-{}", preset.id());
                let selector = id.clone();
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || selector.clone())
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .gap_1()
                    .h(px(26.))
                    .px_2()
                    .rounded(crate::theme::R_SM)
                    .cursor_pointer()
                    .tab_index(1)
                    .border_1()
                    .border_color(rgb(if active { theme.line_strong } else { theme.line }))
                    .focus(move |style| style.border_color(rgb(theme.ring)))
                    .bg(theme.chip_bg(active))
                    .text_color(rgb(theme.chip_fg(active)))
                    .hover(|style| {
                        style
                            .bg(rgb(theme.bg[2]))
                            .border_color(rgb(theme.line_strong))
                            .text_color(rgb(theme.fg[0]))
                    })
                    .child(
                        div()
                            .size(px(10.))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(rgb(preview.accent))
                            .border_1()
                            .border_color(rgb(preview.line_strong)),
                    )
                    .child(preset.label())
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.settings.set_theme_preset(preset);
                        root.last_error = root.save_state_file("preferences.theme.save", root.settings.theme_save()).err();
                        cx.set_global(Theme::current());
                        cx.notify();
                    }))
            }))
            .into_any_element(),
        "text-size" => div().flex().flex_wrap().justify_end().gap_1()
            .children(hisyocode_core::ui_prefs::TextSize::ALL.into_iter().zip([
                "settings-text-size-small", "settings-text-size-standard", "settings-text-size-large",
            ]).map(|(size, id)| {
                control_button(id, size.label(), root.fill.prefs.text_size == size, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.set_text_size(size).err();
                        cx.notify();
                    }))
            }))
            .into_any_element(),
        "language" => setting_value("日本語", theme).into_any_element(),
        "settings.toggleResources" => toggle(cx, id, label, root.fill.prefs.show_resources, theme, id).into_any_element(),
        "workspace.toggleGrouping" => toggle(cx, id, label, root.workspace_grouped(), theme, id).into_any_element(),
        "titles.setInstructions" => commands(cx, &[("titles.setInstructions", "編集")], theme).into_any_element(),
        "features.toggleWorking" => toggle(cx, id, label, root.fill.prefs.show_working, theme, id).into_any_element(),
        "features.toggleSendKey" => toggle(cx, id, label, root.fill.prefs.shift_enter_sends, theme, id).into_any_element(),
        "features.toggleCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.enabled, theme, id).into_any_element(),
        "features.toggleCodexCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.codex_enabled, theme, id).into_any_element(),
        "features.toggleOpenCodeCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.opencode_enabled, theme, id).into_any_element(),
        "cache-compact-claude-ttl" => {
            let selected = root.fill.prefs.cache_compact.claude_minutes;
            div().flex().items_center().gap_2().children([5, 60].map(|minutes| {
                control_button(format!("cache-compact-claude-{minutes}"), format!("{minutes} 分"), selected == minutes, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.fill.prefs.cache_compact.claude_minutes = minutes;
                        if let Err(error) = root.save_ui_preferences() {
                            root.last_error = Some(error);
                        }
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "cache-compact-tokens" | "cache-compact-codex-ttl" | "cache-compact-opencode-ttl" =>
            cache_compact_stepper(id, root.fill.prefs.cache_compact, theme, cx).into_any_element(),
        "compact-threshold" => div().id("settings-compact-threshold").flex().items_center().gap_2()
            .child(chip(cx, "compact-decrease", "−", theme, "features.decreaseCompactThreshold"))
            .child(div().min_w(px(36.)).text_center().child(format!("{}%", features.auto_compact_threshold)))
            .child(chip(cx, "compact-increase", "＋", theme, "features.increaseCompactThreshold"))
            .into_any_element(),
        "provider-status" => {
            use crate::root::provider_updates::{terminal_key, UpdateProgress, UpdateRow};
            use hisyocode_core::provider_update::is_newer;
            let mut any_outdated = false;
            let updating = settings.provider_updates.values().any(UpdateRow::pending);
            let checking = settings.provider_status_loading > 0;
            details = details.children(settings.provider_status.iter().map(|(name, location, status)| {
                let location = location.clone();
                let location_text = crate::live::location_label(&location);
                let provider = name.to_ascii_lowercase();
                let key = terminal_key(name, &location);
                let update = settings.provider_updates.get(&key);
                let (status_text, show_login) = status.as_ref().map_or_else(
                    || ("確認中…".to_owned(), false), provider_status_view,
                );
                let version = status.as_ref().and_then(|status| status.version.as_deref());
                let latest = update.and_then(|row| row.latest.as_deref())
                    .filter(|latest| version.is_some_and(|installed| is_newer(latest, installed)));
                any_outdated |= latest.is_some();
                let verb = match update.map(|row| row.progress) {
                    Some(UpdateProgress::Queued) => "更新待ち",
                    Some(UpdateProgress::Running) => "更新中…",
                    _ => "更新",
                };
                let update_key = key.clone();
                let terminal_id = key.clone();
                let version = version.map(|version| format!(" · {}", version.strip_prefix("codex-cli ").unwrap_or(version)))
                    .unwrap_or_default();
                div().flex().flex_col().flex_shrink_0()
                    .child(setting_row(
                        div().flex().items_center().gap_1().min_w_0()
                            .children(crate::ui::provider_logo(&provider, px(14.)))
                            .child(*name),
                        &location_text,
                        div().flex().flex_wrap().justify_end().items_center().gap_2()
                            .child(setting_value(format!("{status_text}{version}"), theme))
                            .when_some(latest, |row, latest| row.child(
                                div().text_color(rgb(theme.warn)).child(format!("更新あり {latest}")),
                            ))
                            .when(latest.is_some() || update.is_some_and(UpdateRow::pending), |row| row.child(
                                control_button(update_key.clone(), verb, false, theme)
                                    .when(!updating && !checking, |button| button.on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.update_providers(Some(&update_key), cx);
                                    }))),
                            ))
                            .when(update.is_some_and(|row| row.has_terminal), |row| row.child(
                                control_button(format!("{terminal_id}-output"), "端末", false, theme)
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.show_update_terminal(&terminal_id);
                                        cx.notify();
                                    })),
                            ))
                            .when(show_login, |row| row.child(
                                control_button(format!("provider-login-{provider}-{location_text}"), "ログイン", false, theme)
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.last_error = root.login_provider_at(&provider, location.clone(), cx).err();
                                        cx.notify();
                                    })),
                            )),
                        theme,
                    ))
                    .when_some(update.and_then(|row| row.error.as_deref()), |row, error| {
                        row.child(div().pb_2().text_color(rgb(theme.danger)).child(error.to_owned()))
                    })
            }));
            div().flex().gap_2()
                .child(control_button("provider-update-all", "まとめて更新", any_outdated && !updating && !checking, theme)
                    .when(any_outdated && !updating && !checking, |button| button.on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        root.update_providers(None, cx);
                    }))))
                .child(control_button("provider-status-refresh", if checking { "確認中…" } else { "再確認" }, false, theme)
                    .when(!updating, |button| button.on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| root.refresh_provider_status(cx)))))
                .when_some(settings.provider_update_batch.as_ref(), |row, batch| row.child(
                    div().id("provider-update-summary").text_color(rgb(theme.fg[1])).child(batch.label())
                ))
                .into_any_element()
        }
        "provider-versions" => long_value(root.last_probes.clone().unwrap_or_default(), theme).into_any_element(),
        "project-providers" => {
            let project = root.current_project();
            let title = hisyocode_core::project_meta::label(
                root.settings_cwd().and_then(|cwd| hisyocode_core::project_meta::get(&frame.projects, cwd)),
                &project,
            );
            details = details.children(root.provider_ids().into_iter().map(|id| {
                let on = root.providers.is_enabled(&project, &id);
                let label = crate::live::provider_label(&id).to_owned();
                setting_row(div().flex().items_center().gap_1().min_w_0()
                    .children(crate::ui::provider_logo(&id, px(14.))).child(label), "",
                    toggle_switch(format!("provider-toggle-{id}"), crate::live::provider_label(&id), on, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.toggle_provider(&id);
                        cx.notify();
                    })), theme)
            }));
            setting_value(title, theme).into_any_element()
        }
        "model-visibility" => {
            details = details.children(model_visibility_groups(root, &data.preferences, theme, cx));
            div().into_any_element()
        }
        "model-prices" => {
            details = details.children(data.preferences.prices.iter().map(|(id, price)| {
                let id = id.clone();
                let label = root.models.display_name_for_id(&id).to_owned();
                let price = format!("入力 {} / 出力 {}", price.input, price.output);
                setting_row(label, &price, value_button(cx, "models.clearPrice", "価格を消す", id, theme), theme)
            }));
            commands(cx, &[("models.setPrice", "価格を編集")], theme).into_any_element()
        }
        "default-permission" => {
            let selected = frame.default_permission.as_ref().unwrap_or(&PermissionMode::Supervised);
            div().flex().flex_wrap().justify_end().gap_1()
                .children(hisyocode_core::mode_filter::ALL.into_iter().map(|mode| {
                    let label = crate::composer::permission_label(None, &mode);
                    control_button(format!("settings-permission-{label}"), label, *selected == mode, theme)
                        .tooltip(crate::theme::tooltip(crate::composer::permission_description(None, &mode)))
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_default_permission(mode.clone()).err();
                            cx.notify();
                        }))
                }))
                .into_any_element()
        }
        "keys.list" => {
            details = details.children(data.key_groups.iter().map(|(category, lines)| {
                let id = format!("keys-group-{category}");
                let title = format!("{category} · {} 件", lines.len());
                let group = collapsible_group(&id, title, settings, theme, cx);
                group.when(settings.expanded_groups.contains(&id), |group| {
                    group.children(lines.iter().map(|line| match line.split_once(" → ") {
                        Some((key, action)) => setting_row(action.to_owned(), "", setting_value(key.to_owned(), theme), theme),
                        None => setting_row(line.clone(), "", div(), theme),
                    }))
                })
            }));
            div().flex().gap_1()
                .children([
                    ("keys.bind", "変更"),
                    ("keys.unassign", "割り当てを外す"),
                ].into_iter().map(|(command, label)| {
                    control_button(command, label, false, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.edit_settings_key(command);
                            cx.notify();
                        }))
                }))
                .into_any_element()
        }
        "keys.reset" => chip(cx, "settings-key-reset", "初期化", theme, "keys.reset").into_any_element(),
        "server" => div().flex().items_center().gap_2()
            .child(setting_value(settings.status.clone(), theme))
            .child(toggle(cx, "settings-server-toggle", label, settings.server_toggle_on(), theme,
                if settings.server_toggle_on() { "settings.stop" } else { "settings.start" }))
            .into_any_element(),
        "listen-scope" => {
            if settings.lan {
                subtitle = "信頼できるネットワークで使う".into();
            }
            div().flex().items_center().gap_2()
                .child(hint(if settings.lan { "同じネットワーク" } else { "この PC だけ" }, theme))
                .child(toggle(cx, "settings-lan", "同じネットワーク", settings.lan, theme, "settings.toggleLan"))
                .into_any_element()
        }
        "listen-address" => lan_ip_row(settings, theme, cx).into_any_element(),
        "share-qr" => {
            let qr = data.request.as_ref()
                .filter(|request| request.share_url.as_deref() == settings.share_url())
                .and(data.qr.as_deref());
            if let Some(qr) = qr {
                details = details.child(qr_grid(qr, theme));
            }
            div().flex().gap_1()
                .when_some(settings.share_url.clone(), |row, url| row.child(
                    control_button("settings-share-copy", "URL をコピー", false, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                            root.fill.note("URL をコピーした");
                            cx.notify();
                        }))))
                .when(settings.server.as_ref().is_some_and(|server| server.share_codes.is_some()), |row| row.child(
                    control_button("settings-share-renew", "新しい QR", false, theme)
                        .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                            if let Some(codes) = root.settings.server.as_ref().and_then(|server| server.share_codes.as_ref()) {
                                root.settings.ticket = Some(codes.issue_share_ticket());
                                root.settings.rebuild_share();
                                root.refresh_frame(cx);
                                cx.notify();
                            }
                        }))))
                .into_any_element()
        }
        "phone-devices" => {
            let home = hisyocode_core::sys::home_dir();
            match hisyocode_server::phone_auth::list(&home) {
                Ok(devices) => {
                    details = details.children(devices.into_iter().map(|device| {
                        let id = device.id;
                        let home = home.clone();
                        setting_row(device.name, "", control_button(format!("phone-revoke-{id}"), "外す", false, theme)
                            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                root.last_error = hisyocode_server::phone_auth::revoke(&home, &id).err();
                                cx.notify();
                            })), theme)
                    }));
                    div().into_any_element()
                }
                Err(error) => setting_value(error, theme).into_any_element(),
            }
        }
        "phone-apns" => {
            let configured = hisyocode_server::phone_push::configured(&hisyocode_core::sys::home_dir());
            div().flex().gap_1()
                .child(control_button("phone-apns-import", "APNs 設定を開く", false, theme)
                    .on_click(cx.listener(|_, _: &gpui::ClickEvent, _, cx| {
                        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
                            files: true, directories: false, multiple: false, prompt: Some("APNs 設定".into()),
                        });
                        cx.spawn(async move |this, cx| {
                            let result = match paths.await {
                                Ok(Ok(Some(paths))) => cx.background_executor().spawn(async move {
                                    paths.first().and_then(|path| hisyocode_server::phone_push::import(
                                        &hisyocode_core::sys::home_dir(), path).err())
                                }).await,
                                Ok(Err(_)) => Some("APNs 設定を開けない".into()),
                                _ => return,
                            };
                            let _ = this.update(cx, |root, cx| { root.last_error = result; cx.notify(); });
                        }).detach();
                    })))
                .when(configured, |row| row.child(control_button("phone-apns-disable", "解除", false, theme)
                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = hisyocode_server::phone_push::disable(&hisyocode_core::sys::home_dir()).err();
                        cx.notify();
                    }))))
                .into_any_element()
        }
        "link-url" => {
            let can_issue = settings.is_running() && settings.lan;
            if let Some(url) = settings.link_url.clone() {
                details = details.child(div().id("settings-link-url-value").w_full().truncate().child(url));
            }
            div().flex().flex_wrap().justify_end().gap_1()
                .when(can_issue, |row| row.child(chip(cx, "settings-link-url",
                    if settings.link_url.is_some() { "新しい URL" } else { "URL を出す" }, theme, "settings.link")))
                .when_some(settings.link_url.clone(), |row, url| row.child(
                    control_button("settings-link-url-copy", "コピー", false, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                            root.fill.note("URL をコピーした");
                            cx.notify();
                        }))))
                .when(!can_issue && settings.link_url.is_none(), |row| row.child(
                    setting_value("接続サーバーを「同じネットワーク」で起動", theme)))
                .into_any_element()
        }
        "linked-pcs" => {
            details = details.children(root.remotes.iter().map(|remote| {
                let id = remote.remote.id.clone();
                setting_row(remote.remote.name.clone(), if remote.connected() { "つながっている" } else { "切断" },
                    control_button(format!("remote-unlink-{id}"), "外す", false, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.unlink_remote(id.clone()).err();
                            cx.notify();
                        })), theme)
            })).children(data.links.iter().map(|link| {
                let id = link.id.clone();
                setting_row(link.name.clone(), "この PC への接続",
                    control_button(format!("linked-pc-revoke-{id}"), "外す", false, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.settings.revoke_link(&id).err();
                            root.refresh_frame(cx);
                            cx.notify();
                        })), theme)
            }));
            commands(cx, &[("remote.link", "他の PC をつなぐ")], theme).into_any_element()
        }
        "login-startup" => {
            let service = root.last_service.as_ref().unwrap_or(&data.service);
            div().flex().items_center().gap_2()
                .child(setting_value(service.label().trim_start_matches("常駐: ").to_owned(), theme))
                .child(toggle(cx, "settings-login-startup", label, service.registered, theme,
                    if service.registered { "service.remove" } else { "service.install" })).into_any_element()
        }
        "history" => {
            if let Some(dropped) = root.last_prune {
                details = details.child(hint(format!("{dropped} 件削除"), theme));
            }
            div().flex().items_center().gap_2()
                .children(data.history_files.map(|count| setting_value(format!("{count} 件"), theme)))
                .child(chip(cx, "storage-prune", "古い記録を消す", theme, "storage.prune"))
                .into_any_element()
        }
        "thread.export" => {
            if let Some(path) = &root.last_thread_export {
                let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
                details = details.child(
                    crate::theme::single_line(format!("~/.hisyocode/exports/{name}"))
                        .id("settings-thread-export-location").text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .tooltip(crate::theme::tooltip(path.display().to_string())),
                );
            }
            if root.can_export_thread() {
                chip(cx, "settings-export-thread", "書き出す", theme, "thread.export").into_any_element()
            } else {
                div().into_any_element()
            }
        }
        "usage" => {
            if !data.usage_summary.is_empty() {
                details = details.child(hint(data.usage_summary.clone(), theme)
                    .debug_selector(|| "settings-usage-summary".into()));
            }
            crate::root::command_button(cx, "usage.open", "使用量を開く", theme).into_any_element()
        }
        "version" => {
            details = details.child(hint(format!("{} · {}", env!("CARGO_PKG_VERSION"), root.app_update_label()), theme));
            root.app_update_buttons(theme, cx).into_any_element()
        }
        "log-path" => {
            let path = hisyocode_core::dlog::dir().display().to_string();
            long_value(path, theme).into_any_element()
        }
        "diagnostics.export" => {
            if let Some(path) = &root.last_export {
                details = details.child(hint(path.display().to_string(), theme));
            }
            chip(cx, "settings-export", "書き出す", theme, "diagnostics.export").into_any_element()
        }
        "project.identity" => {
            let meta = root.settings_cwd().and_then(|cwd| hisyocode_core::project_meta::get(&frame.projects, cwd));
            let pin = if meta.is_some_and(|meta| meta.pin) { ("project.unpin", "ピン解除") } else { ("project.pin", "ピン留め") };
            let archive = if meta.is_some_and(|meta| meta.archived) { ("project.unarchive", "アーカイブ解除") } else { ("project.archive", "アーカイブ") };
            commands(cx, &[("project.setName", "名前を編集"), ("project.setIcon", "アイコンを編集"), pin, archive], theme).into_any_element()
        }
        "repository" => {
            if root.settings_project_path() == data.project_cwd {
                details = details.child(hint(data.repo_lines.join(" · "), theme));
            }
            commands(cx, &[
                ("repo.clone", "複製"), ("repo.init", "新規作成"), ("repo.publish", "リモートに送る"),
                ("project.addRepo", "追加"), ("project.removeRepo", "外す"), ("project.addExclude", "除外"),
                ("git.login", "Git ホストへログイン"),
            ], theme).into_any_element()
        }
        "diff-comments" => {
            details = details.children(frame.comments.iter().map(|comment| {
                setting_row(format!("{}:{}", comment.file, comment.line), &comment.body,
                    value_button(cx, "diff.deleteComment", "消す", comment.id.clone(), theme), theme)
            }));
            div().into_any_element()
        }
        "project-actions" => {
            if root.settings_project_path() == data.project_cwd {
                details = details.child(hint(data.action_lines.join(" · "), theme));
            }
            commands(cx, &[("action.add", "追加"), ("action.run", "実行"), ("action.start", "起動"),
                ("action.setWhen", "タイミング"), ("action.remove", "削除")], theme).into_any_element()
        }
        "running-servers" => {
            details = details.children(root.running_server_ids().into_iter().map(|id| {
                setting_row(id.clone(), "", value_button(cx, "action.stop", "停止", id, theme), theme)
            }));
            div().into_any_element()
        }
        "schedule" => {
            if root.settings_project_path() == data.project_cwd {
                details = details.child(hint(data.schedule_lines.clone(), theme));
            }
            commands(cx, &[("schedule.add", "追加"), ("schedule.remove", "削除")], theme).into_any_element()
        }
        "issues" => {
            if let Some(issues) = root.project_issues() {
                details = details.child(hint(issues.to_owned(), theme));
            }
            commands(cx, &[("issue.list", "一覧を取得"), ("issue.create", "作成")], theme).into_any_element()
        }
        "settings.resetProject" => commands(cx, &[("settings.resetProject", "戻す")], theme).into_any_element(),
        command => {
            let resolved = frame.resolved.as_ref();
            let (on, flag) = match command {
                "features.toggleAutoWorktree" => (features.auto_worktree, resolved.map(|r| &r.auto_worktree)),
                "features.toggleAutoTitle" => (features.auto_title, resolved.map(|r| &r.auto_title)),
                "features.toggleAutoPrLink" => (features.auto_pr_link, resolved.map(|r| &r.auto_pr_link)),
                "features.toggleSuggest" => (features.suggest_prompts, resolved.map(|r| &r.suggest_prompts)),
                "features.toggleAutoSettle" => (features.auto_settle, resolved.map(|r| &r.auto_settle)),
                "features.toggleAutoCompact" => (features.auto_compact, resolved.map(|r| &r.auto_compact)),
                _ => unreachable!("unknown setting {command}"),
            };
            if let Some(flag) = flag {
                if flag.mixed {
                    if !subtitle.is_empty() {
                        subtitle.push_str(" · ");
                    }
                    subtitle.push_str(&format!("設定が競合 · {}", flag.source.label()));
                } else if flag.source != Layer::Default {
                    if !subtitle.is_empty() {
                        subtitle.push_str(" · ");
                    }
                    subtitle.push_str(flag.source.label());
                }
            }
            toggle(cx, command, label, on, theme, command).into_any_element()
        }
    };
    div().id(id).debug_selector(move || format!("settings-row-{id}"))
        .flex().flex_col().w_full().min_w_0().border_b_1().border_color(rgb(theme.line))
        .child(setting_row(label, &subtitle, control, theme)).child(details).into_any_element()
}

fn commands(cx: &mut Context<RootView>, entries: &[(&'static str, &'static str)], theme: Theme) -> gpui::Div {
    div().flex().flex_wrap().justify_end().gap_1()
        .children(entries.iter().map(|&(id, label)| crate::root::command_button(cx, id, label, theme)))
}

fn value_button(cx: &mut Context<RootView>, command: &'static str, label: &'static str, value: String, theme: Theme) -> impl IntoElement {
    control_button(format!("{command}-{value}"), label, false, theme)
        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
            root.last_error = root.command_with_value(command, &value).err();
            root.refresh_frame(cx);
            cx.notify();
        }))
}

fn collapsible_group(
    id: &str,
    title: String,
    settings: &Settings,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Div {
    let expanded = settings.expanded_groups.contains(id);
    let id = id.to_owned();
    let selector = id.clone();
    div().flex().flex_col().min_w_0().child(
        control_button(id.clone(), format!("{}  {title}", if expanded { "▾" } else { "▸" }), false, theme)
            .debug_selector(move || selector.clone())
            .w_full().my_1()
            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                root.hermes.editing = None;
                root.plugins.settings_editing = None;
                if !root.settings.expanded_groups.remove(&id) {
                    root.settings.expanded_groups.insert(id.clone());
                }
                root.settings.focused_filter = None;
                cx.notify();
            })),
    )
}

fn group_filter(id: &str, root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> impl IntoElement {
    let query = root.settings.group_filters.get(id).map_or("", String::as_str);
    let active = root.settings.focused_filter.as_deref() == Some(id);
    let id = id.to_owned();
    let selector = format!("{id}-filter");
    div().id(SharedString::from(selector.clone())).debug_selector(move || selector.clone()).h(px(34.)).px_2()
        .flex().items_center().cursor_text().border_1().rounded(crate::theme::R_SM)
        .border_color(rgb(if active { theme.ring } else { theme.line }))
        .child(settings_filter_field(&root.text_input, &id, query, cx))
        .child(
            crate::ui::icon_close_button(SharedString::from(format!("{id}-filter-clear")), theme)
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                    let had_query = root.settings.group_filters.get(&id).is_some_and(|query| !query.is_empty());
                    root.settings.group_filters.insert(id.clone(), String::new());
                    root.settings.focused_filter = had_query.then(|| id.clone());
                    root.settings.search_focused = false;
                    root.focus = Focus::Settings;
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
        )
}

fn model_visibility_groups(
    root: &RootView, prefs: &ModelPrefs, theme: Theme, cx: &mut Context<RootView>,
) -> Vec<gpui::Div> {
    use hisyocode_core::{agent::ProviderId, model_prefs::FavoriteModel};
    let mut groups = Vec::new();
    for entry in &root.models.entries {
        if entry.models.is_empty() { continue; }
        let place = crate::live::location_label(&entry.location);
        let provider = match entry.provider.to_ascii_lowercase().as_str() {
            "antigravity" => "agy".to_owned(),
            name => name.to_owned(),
        };
        let id = format!("model-group-{provider}-{place}");
        let models: BTreeMap<_, _> = entry.models.iter().map(|model| (model.id.as_str(), model)).collect();
        let title = format!("{} · {place} · {} 件", crate::live::provider_label(&provider), models.len());
        let mut group = collapsible_group(&id, title, &root.settings, theme, cx);
        if root.settings.expanded_groups.contains(&id) {
            let target = |model: &str| FavoriteModel {
                remote: None,
                location: entry.location.clone(),
                provider: ProviderId(provider.clone()),
                model: model.to_owned(),
            };
            let targets: Vec<_> = models.keys().map(|id| target(id)).collect();
            let actions = div().flex().gap_2().my_1()
                .children([(true, "すべて表示"), (false, "すべて隠す")].into_iter().map(|(visible, label)| {
                    let targets = targets.clone();
                    control_button(format!("{id}-{visible}"), label, false, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_group_model_visibility(&targets, visible).err();
                            cx.notify();
                        }))
                }));
            group = group.child(actions);
            let query = if models.len() > 20 {
                group = group.child(group_filter(&id, root, theme, cx));
                root.settings.group_filters.get(&id).map_or(String::new(), |query| query.trim().to_lowercase())
            } else {
                String::new()
            };
            group = group.children(models.into_iter().filter(|(_, model)| {
                model.name.to_lowercase().contains(&query)
                    || model.id.to_lowercase().contains(&query)
            }).map(|(key, model)| {
                let targets = [target(key)];
                let hidden = prefs.is_catalog_model_hidden(model, target);
                let name = model.display_name();
                setting_row(name.to_owned(), "",
                    toggle_switch(format!("{id}-{key}"), name, !hidden, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_group_model_visibility(&targets, hidden).err();
                            cx.notify();
                        })), theme)
            }));
        }
        groups.push(group);
    }
    let unavailable: Vec<_> = prefs.hidden.iter().filter(|id| !root.models.entries.iter()
        .any(|entry| entry.models.iter().any(|model| model.matches_id(id))))
        .cloned().collect();
    if !unavailable.is_empty() {
        let id = "model-group-unavailable";
        let group = collapsible_group(id, format!("取得できていないモデル · {} 件", unavailable.len()), &root.settings, theme, cx);
        groups.push(group.when(root.settings.expanded_groups.contains(id), |group| {
            group.children(unavailable.into_iter().map(|model| setting_row(model.clone(), "",
                toggle_switch(format!("{id}-{model}"), &model, false, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.set_model_visibility(&model, true).err();
                        cx.notify();
                    })), theme)))
        }));
    }
    if groups.is_empty() {
        groups.push(hint("「再確認」でモデルを取得", theme));
    }
    groups
}

fn section_label(text: &'static str, theme: Theme) -> gpui::Div {
    div().pt_4().pb_1().text_size(crate::theme::TEXT_XS)
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(rgb(theme.fg[1])).child(text)
}

pub(crate) fn setting_row(label: impl IntoElement, description: &str, control: impl IntoElement, theme: Theme) -> gpui::Div {
    div().flex().flex_shrink_0().w_full().min_w_0().items_center().justify_between().gap_4()
        .min_h(px(if description.is_empty() { 34. } else { 48. })).py_1()
        .child(div().min_w_0().flex_1().flex().flex_col().whitespace_normal().child(label)
            .when(!description.is_empty(), |label| label.child(hint(description.to_owned(), theme))))
        .child(div().w(gpui::relative(0.56)).flex_shrink_0().flex().items_center().justify_end().child(control))
}

fn setting_value(label: impl Into<SharedString>, theme: Theme) -> impl IntoElement {
    div().max_w_full().text_right().truncate().text_color(rgb(theme.fg[1])).child(label.into())
}

fn long_value(label: impl Into<SharedString>, theme: Theme) -> impl IntoElement {
    div().w_full().text_right().whitespace_normal().text_color(rgb(theme.fg[1])).child(label.into())
}

pub(crate) fn hint(label: impl Into<SharedString>, theme: Theme) -> gpui::Div {
    div().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
        .whitespace_normal().child(label.into())
}

fn lan_ip_row(settings: &Settings, theme: Theme, cx: &mut Context<crate::root::RootView>) -> impl IntoElement {
    div().id("settings-lan-ips").flex().flex_wrap().justify_end().gap_1()
        .children(settings.lan_ips.iter().enumerate().map(|(index, ip)| {
            control_button(format!("settings-lan-ip-{index}"), ip.clone(), index == settings.selected_lan, theme)
                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    this.settings.select_lan(index);
                    cx.notify();
                }))
        }))
}

pub(crate) fn control_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let id = id.into();
    div().id(id.clone()).debug_selector(move || id.to_string()).flex().items_center().flex_shrink_0()
        .h(crate::theme::CONTROL_SM_H).px_2()
        .rounded(crate::theme::R_SM).cursor_pointer().tab_index(1)
        .border_1().border_color(rgb(if active { theme.line_strong } else { theme.line }))
        .focus(move |style| style.border_color(rgb(theme.ring)))
        .bg(theme.chip_bg(active)).text_color(rgb(theme.chip_fg(active)))
        .hover(|style| style.bg(rgb(theme.bg[2])).border_color(rgb(theme.line_strong)).text_color(rgb(theme.fg[0])))
        .child(label.into())
}

pub(crate) fn toggle(
    cx: &mut Context<crate::root::RootView>,
    id: &'static str,
    label: &'static str,
    on: bool,
    theme: Theme,
    command: &'static str,
) -> impl IntoElement {
    toggle_switch(id, label, on, theme).on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
        let _ = this.dispatch(command);
        this.refresh_frame(cx);
        cx.notify();
    }))
}

fn chip(
    cx: &mut Context<crate::root::RootView>,
    id: &'static str,
    label: &'static str,
    theme: Theme,
    command: &'static str,
) -> impl IntoElement {
    control_button(id, label, false, theme).on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
        let _ = this.dispatch(command);
        this.refresh_frame(cx);
        cx.notify();
    }))
}

fn cache_compact_stepper(
    id: &'static str,
    prefs: hisyocode_core::ui_prefs::CacheCompactPrefs,
    theme: Theme,
    cx: &mut Context<crate::root::RootView>,
) -> impl IntoElement {
    let (value, unit) = match id {
        "cache-compact-tokens" => (prefs.min_tokens, "トークン"),
        "cache-compact-codex-ttl" => (prefs.codex_minutes.into(), "分"),
        _ => (prefs.opencode_minutes.into(), "分"),
    };
    let step = |label, direction: i64| {
        control_button(format!("{id}-{label}"), label, false, theme)
            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                let prefs = &mut root.fill.prefs.cache_compact;
                let minutes = match id {
                    "cache-compact-tokens" => {
                        prefs.min_tokens = prefs.min_tokens.saturating_add_signed(direction * 10_000).max(10_000);
                        None
                    }
                    "cache-compact-codex-ttl" => Some(&mut prefs.codex_minutes),
                    _ => Some(&mut prefs.opencode_minutes),
                };
                if let Some(minutes) = minutes {
                    *minutes = minutes.saturating_add_signed(direction as i32).max(1);
                }
                if let Err(error) = root.save_ui_preferences() {
                    root.last_error = Some(error);
                }
                cx.notify();
            }))
    };
    div().flex().items_center().gap_2()
        .child(step("−", -1))
        .child(div().min_w(px(36.)).text_center().child(format!("{value} {unit}")))
        .child(step("＋", 1))
}

fn qr_grid(qr: &qr::Qr, _theme: Theme) -> impl IntoElement {
    let size = qr.size;
    let cell = 3.0;
    let quiet = 12.0;
    let side = cell * size as f32 + quiet * 2.0;
    div()
        .id("pairing-qr")
        .w(px(side))
        .h(px(side))
        .flex()
        .flex_col()
        .p(px(quiet))
        .bg(rgb(0xffffff)) // QR は白地が要る（読み取りのため、テーマに依らない）
        .children((0..size).map(move |row| {
            div()
                .flex()
                .flex_row()
                .children((0..size).map(move |col| {
                    let dark = qr.module(row, col);
                    div()
                        .w(px(cell))
                        .h(px(cell))
                        .bg(rgb(if dark { 0x000000 } else { 0xffffff }))
                }))
        }))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn settings_search_clear_button_clears_query(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.dispatch("settings.open").unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(980.), px(760.)));
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("settings-search-clear").is_some());
        let empty_bounds = cx.debug_bounds("settings-search-clear").unwrap();
        cx.simulate_click(empty_bounds.center(), gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(view.read_with(cx, |root, _| root.settings.query.is_empty()));
        assert!(!view.read_with(cx, |root, _| root.settings.search_focused));
        assert!(cx.debug_bounds("settings-search-clear").is_some());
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
        cx.simulate_resize(gpui::size(px(980.), px(760.)));
        let id = "workspace.toggleGrouping";
        let knob = "workspace.toggleGrouping-knob";
        cx.update(|window, cx| window.draw(cx).clear());
        let track = cx.debug_bounds(id).unwrap();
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
        use hisyocode_core::{agent::location::Location, model_catalog::{Model, ModelList, ModelState}};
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
    fn keys_groups_start_collapsed_and_expand_by_category(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.settings.open = true;
            root.settings.select_page(Page::Keys);
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        let category = "keys-group-スレッド";
        let before = cx.debug_bounds("settings-row-keys.list").unwrap().size.height;
        let click = cx.debug_bounds(category).unwrap().center();
        cx.simulate_click(click, gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("settings-row-keys.list").unwrap().size.height > before);
        assert_eq!(view.read_with(cx, |root, _| root.settings.expanded_groups.len()), 1);
    }

    #[gpui::test]
    fn settings_qr_drops_a_finished_load_for_a_replaced_url(cx: &mut gpui::TestAppContext) {
        let view = cx.new(|_| {
            let mut root = RootView::new();
            root.settings.open = true;
            root.settings.select_page(Page::Connection);
            root
        });
        let old = "http://old.local/#k=one";
        let new = "http://new.local/#k=two";
        view.update(cx, |root, cx| {
            root.settings.share_url = Some(old.into());
            root.refresh_frame(cx);
            root.settings.share_url = Some(new.into());
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert!(root.frame_data().settings.qr.is_none());
            root.refresh_frame(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, _| {
            let data = &root.frame_data().settings;
            assert_eq!(data.request.as_ref().unwrap().share_url.as_deref(), Some(new));
            let expected = qr::encode(new).unwrap();
            let actual = data.qr.as_ref().unwrap();
            assert_eq!(actual.size, expected.size);
            assert!((0..actual.size).all(|row| (0..actual.size).all(|col| actual.module(row, col) == expected.module(row, col))));
        });
    }

    #[test]
    fn settings_ids_belong_to_exactly_one_page() {
        let expected: &[(Page, &[&str])] = &[
            (Page::General, &[
                "theme", "color-theme", "text-size", "language", "settings.toggleResources", "workspace.toggleGrouping", "features.toggleAutoWorktree", "features.toggleAutoTitle",
                "titles.setInstructions", "features.toggleWorking", "features.toggleSendKey",
                "features.toggleAutoPrLink", "features.toggleSuggest", "features.toggleAutoSettle",
                "features.toggleAutoCompact", "compact-threshold",
                "features.toggleCacheCompact", "cache-compact-tokens", "cache-compact-claude-ttl",
                "features.toggleCodexCacheCompact", "cache-compact-codex-ttl",
                "features.toggleOpenCodeCacheCompact", "cache-compact-opencode-ttl",
            ]),
            (Page::Providers, &[
                "provider-status", "provider-versions", "project-providers", "model-visibility", "model-prices",
            ]),
            (Page::Plugins, &[
                "plugins-visibility", "plugins-position", "plugins-custom",
            ]),
            (Page::Permissions, &["default-permission"]),
            (Page::Keys, &["keys.reset", "keys.list"]),
            (Page::Connection, &[
                "server", "listen-scope", "listen-address", "share-qr", "login-startup", "phone-devices", "phone-apns", "link-url", "linked-pcs",
            ]),
            (Page::Sharing, &["mcp"]),
            (Page::Mcp, &["agent-mcp"]),
            (Page::Data, &["history", "thread.export", "usage"]),
            (Page::Resources, &["resources"]),
            (Page::Project, &["project.identity", "repository", "diff-comments", "project-actions", "running-servers", "schedule", "issues", "settings.resetProject"]),
            (Page::About, &["version", "log-path", "diagnostics.export"]),
        ];
        let mut all_ids = std::collections::BTreeSet::new();
        for (page, expected_ids) in expected {
            let mut expected_ids = expected_ids.to_vec();
            if *page == Page::Plugins {
                expected_ids.splice(2..2, plugin_host::builtins().iter().map(|desc| desc.id.as_str()));
            }
            let ids: Vec<_> = page.groups().iter().flat_map(|group| group.rows().map(SettingsRow::id)).collect();
            assert_eq!(ids, expected_ids, "{}", page.title());
            assert!(ids.into_iter().all(|id| all_ids.insert(id)));
        }
        assert_eq!(expected.len(), Page::ALL.len());
    }

    #[test]
    fn search_finds_a_setting_by_its_label_across_pages() {
        let matches: Vec<_> = search_rows(" url ").map(|(page, row)| (page, row.id())).collect();
        assert_eq!(matches, [(Page::Connection, "link-url")]);
        assert_eq!(search_rows("該当しない語").count(), 0);
        for desc in plugin_host::builtins() {
            let (page, row) = search_rows(&desc.name).find(|(_, row)| row.id() == desc.id).unwrap();
            assert_eq!(page, Page::Plugins);
            assert_eq!(row.label().as_ref(), format!("{} をつなぐ", desc.name));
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
        let status = hisyocode_core::provider_status::ProviderStatus {
            provider: "Grok".into(),
            location: hisyocode_core::agent::location::Location::Native,
            installed: Some(true),
            version: Some("grok 1.2.3".into()),
            auth: hisyocode_core::provider_status::AuthState::Unknown,
            message: "ログイン状態を確認する公式コマンドがない".into(),
        };
        let (label, show_login) = provider_status_view(&status);
        assert_eq!(label, "不明");
        assert!(show_login);
        let installed = hisyocode_core::provider_status::ProviderStatus { installed: Some(false), ..status };
        let (label, show_login) = provider_status_view(&installed);
        assert_eq!(label, "未導入");
        assert!(!show_login);
    }

    #[test]
    fn share_url_uses_fragment_and_never_query() {
        let url = share_url("127.0.0.1", 17475, "ticket-1");
        assert_eq!(url, "http://127.0.0.1:17475/#k=ticket-1");
        assert!(!url.contains("?k="));
        assert!(url.contains("#k="));
    }

    #[test]
    fn share_url_uses_selected_lan_host() {
        let url = share_url("192.0.2.10", 17475, "ticket-1");
        assert_eq!(url, "http://192.0.2.10:17475/#k=ticket-1");
        assert!(url.contains("#k="));
        assert!(!url.contains("?k="));
    }

    #[test]
    fn ticket_parser_reads_json_field() {
        let body = r#"{"ticket":"abc-123","scope":"write","expiresAtMs":1}"#;
        assert_eq!(ticket_from_pair_body(body).as_deref(), Some("abc-123"));
        assert!(ticket_from_pair_body("{}").is_none());
        assert!(ticket_from_pair_body("{\"ticket\":\"\"}").is_none());
    }

    #[test]
    fn debug_redacts_share_url() {
        let mut s = Settings::with_pairing_file(PathBuf::from("/tmp/example-pairing"));
        s.share_url = Some("http://127.0.0.1:17475/#k=secret-ticket".into());
        s.ticket = Some("secret-ticket".into());
        let text = format!("{s:?}");
        assert!(text.contains("[redacted]"));
        assert!(!text.contains("secret-ticket"));
    }

    #[test]
    fn default_listen_is_this_computer() {
        let s = Settings::with_pairing_file(PathBuf::from("/tmp/example-pairing"));
        assert!(!s.lan);
        assert_eq!(s.share_host().as_deref(), Some("127.0.0.1"));
        assert!(s.bind.starts_with("127.0.0.1:"));
    }

    #[test]
    fn select_lan_rebuilds_share_url() {
        let mut s = Settings::with_pairing_file(PathBuf::from("/tmp/example-pairing"));
        s.lan = true;
        s.lan_ips = vec!["192.0.2.10".into(), "192.0.2.11".into()];
        s.selected_lan = 0;
        s.port = Some(17475);
        s.ticket = Some("ticket-1".into());
        s.rebuild_share();
        assert_eq!(s.share_url(), Some("http://192.0.2.10:17475/#k=ticket-1"));
        s.select_lan(1);
        assert_eq!(s.selected_lan, 1);
        assert_eq!(s.share_url(), Some("http://192.0.2.11:17475/#k=ticket-1"));
    }

    #[test]
    fn select_lan_ignored_when_this_computer_only() {
        let mut s = Settings::with_pairing_file(PathBuf::from("/tmp/example-pairing"));
        s.lan_ips = vec!["192.0.2.10".into()];
        s.port = Some(17475);
        s.ticket = Some("ticket-1".into());
        s.select_lan(0);
        assert_eq!(s.selected_lan, 0);
        assert!(s.share_url.is_none());
    }

    #[test]
    fn toggle_lan_changes_bind_when_stopped() {
        let mut s = Settings::with_pairing_file(PathBuf::from("/tmp/example-pairing"));
        assert!(!s.lan);
        s.toggle_lan();
        assert!(s.lan);
        if s.lan_ips.is_empty() {
            assert!(s.listen_bind().is_none());
        } else {
            let bind = s.listen_bind().expect("lan bind");
            assert!(bind.starts_with(&format!("{}:", s.lan_ips[s.selected_lan])));
            assert!(!bind.starts_with("0.0.0.0:"));
            assert!(!bind.starts_with("127.0.0.1:"));
        }
        s.toggle_lan();
        assert!(!s.lan);
        assert!(s.bind.starts_with("127.0.0.1:"));
        assert_eq!(s.listen_bind().as_deref(), Some("127.0.0.1:17475"));
    }

    #[test]
    fn listen_bind_uses_selected_lan_ip() {
        let mut s = Settings::with_pairing_file(PathBuf::from("/tmp/example-pairing"));
        s.lan = true;
        s.lan_ips = vec!["192.0.2.10".into(), "192.0.2.11".into()];
        s.selected_lan = 1;
        assert_eq!(s.listen_bind().as_deref(), Some("192.0.2.11:17475"));
        assert_eq!(s.share_host().as_deref(), Some("192.0.2.11"));
    }

    #[test]
    fn select_lan_refused_while_running() {
        let mut s = Settings::with_pairing_file(PathBuf::from("/tmp/example-pairing"));
        s.lan = true;
        s.lan_ips = vec!["192.0.2.10".into(), "192.0.2.11".into()];
        s.selected_lan = 0;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || while !thread_stop.load(Ordering::SeqCst) { std::thread::yield_now(); });
        s.server = Some(Server { stop, thread: Some(thread), share_codes: None });
        s.select_lan(1);
        assert_eq!(s.selected_lan, 0);
        assert_eq!(
            s.error.as_deref(),
            Some("停止してから切り替える")
        );
        s.stop().unwrap();
    }

    #[test]
    fn stopping_drops_a_late_successful_start_and_waits_before_restarting() {
        let mut settings = Settings::with_pairing_file("unused".into());
        let stop = Arc::new(AtomicBool::new(false));
        let (started, result) = mpsc::channel();
        settings.server_transition = Some(ServerTransition::Starting { stop: stop.clone(), result });
        settings.stop_background().unwrap();
        assert!(stop.load(Ordering::SeqCst));
        started.send(Ok(StartedServer {
            server: Server { stop, thread: None, share_codes: None },
            bind: "127.0.0.1:17475".into(),
            addr: "127.0.0.1:17475".into(),
            port: 17475,
            ticket: "late".into(),
            ips: Vec::new(),
            selected_lan: 0,
        })).ok().unwrap();
        assert!(settings.poll_server());
        assert!(!settings.is_running());
        assert!(settings.share_url().is_none());
        settings.start(Supervisor::new(vec![])).unwrap();
        assert!(matches!(settings.server_transition, Some(ServerTransition::Stopping(_))));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !settings.poll_server() {
            assert!(std::time::Instant::now() < deadline, "shutdown did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(settings.status, "停止中");
    }

    #[test]
    fn start_and_stop_issues_share_url_without_query_key() {
        let dir = std::env::temp_dir().join(format!(
            "hisyocode-pair-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let pairing = dir.join("pairing");
        let mut s = Settings::with_pairing_file(pairing);
        s.start_on("127.0.0.1:0", Supervisor::new(vec![])).expect("start");
        let url = s.share_url().expect("share url").to_string();
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
        assert!(url.contains("/#k="), "{url}");
        assert!(!url.contains("?k="), "{url}");
        assert!(crate::qr::encode(&url).is_ok());
        s.stop().expect("stop");
        assert!(!s.is_running());
        assert!(s.share_url().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn theme_pref_round_trips_legacy_and_presets() {
        assert_eq!(parse_theme_pref("dark"), (false, ThemePreset::Default));
        assert_eq!(parse_theme_pref("light"), (true, ThemePreset::Default));
        assert_eq!(parse_theme_pref("dark:claude"), (false, ThemePreset::Claude));
        assert_eq!(parse_theme_pref("light:codex"), (true, ThemePreset::Codex));
        assert_eq!(parse_theme_pref("dark:agy"), (false, ThemePreset::Antigravity));
        assert_eq!(parse_theme_pref("grok"), (false, ThemePreset::Grok));

        assert_eq!(format_theme_pref(false, ThemePreset::Default), "dark");
        assert_eq!(format_theme_pref(true, ThemePreset::Default), "light");
        assert_eq!(format_theme_pref(false, ThemePreset::Claude), "dark:claude");
        assert_eq!(format_theme_pref(true, ThemePreset::Antigravity), "light:antigravity");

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
        save_theme_pref(&path, true, ThemePreset::Codex).unwrap();
        assert_eq!(load_theme_pref(&path), (true, ThemePreset::Codex));
        let _ = fs::remove_dir_all(&dir);
    }
}
