//! 設定とペアリング。hisyocode-server の起動・停止と公式の共有 URL の QR。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hisyocode_core::{
    agent::{Supervisor, location::Location},
    deepseek_config::{self, ApiKeyStatus, DeepSeekConfig},
    i18n::{format_error, ui_label, ui_label_str}, model_prefs::ModelPrefs,
    session::PermissionMode, ui_prefs::UiLanguage, usage_history::ModelSummary,
};
use hisyocode_core::sidebar_plugins::{PluginDescriptor, PluginKind};
use hisyocode_server::backend::CoreBackend;
use hisyocode_server::launch::{self, Env};
use hisyocode_server::pairing::OsIssuer;
use hisyocode_server::phone_auth::{self, Device, DeviceKind};
use hisyocode_server::ws::PhoneInvite;

use gpui::prelude::*;
use gpui::{div, px, rgb, Context, Pixels, SharedString};

use crate::qr;
use crate::root::{input_field, plugin_host, settings_filter_field, Focus, InputField, RootView};
use crate::theme::{
    self, Theme, ThemePreset, CONTROL_H, CONTROL_SM_H, ROW_MIN_H, SP_1, SP_12, SP_2, SP_3, SP_4,
    SP_6, SP_8, SP_HALF, TEXT_SM, TEXT_XL, TOPBAR_H, WIDE_W,
};
use crate::ui::{self, ButtonVariant, Icon};
pub(crate) use crate::ui::toggle_switch;

pub(crate) const DEFAULT_PORT: u16 = 17_475;
const LISTEN_WAIT: Duration = Duration::from_secs(5);
const LISTEN_RETRY_DELAY: Duration = if cfg!(test) { Duration::ZERO } else { Duration::from_secs(5) };
const STARTUP_ADDRESS_WAIT: Duration = Duration::from_secs(30);
const ADDRESS_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const NETWORK_PROBE_INTERVAL: Duration = Duration::from_secs(5);
const LISTEN_ADDRESS_UNAVAILABLE: &str = "選んだ IP が使えません";

struct Server {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    share_codes: Option<hisyocode_server::ws::RelayClaimer<OsIssuer, CoreBackend>>,
    serve: Arc<ServeProcess>,
    https_origin: Option<String>,
    supervisor: Option<Supervisor>,
    has_loopback: bool,
    late_serve_attempt: Option<(String, String)>,
    late_serve_starting: bool,
}

impl Server {
    fn shutdown(mut self) -> Result<(), String> {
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

struct StartedServer {
    server: Server,
    addr: String,
    port: u16,
    ips: Vec<String>,
    selected_lan: usize,
    https_auth_origin: Option<String>,
    mcp_endpoint_error: Option<String>,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub(crate) struct ConnectionPreferences {
    #[serde(default = "default_connection_enabled")]
    enabled: bool,
    #[serde(default = "default_connection_lan")]
    lan: bool,
    address: Option<String>,
}

/// 描画のたびに PATH を探さないよう、探した結果を覚える。
fn editor_installed(bin: &str) -> bool {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Vec<(String, Instant, bool)>> = Mutex::new(Vec::new());
    let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, _, found)) = cache.iter().find(|(name, at, _)| name == bin && at.elapsed() < Duration::from_secs(30)) {
        return *found;
    }
    let found = hisyocode_core::sys::has_bin(bin);
    cache.retain(|(name, _, _)| name != bin);
    cache.push((bin.to_string(), Instant::now(), found));
    found
}

fn default_connection_enabled() -> bool { true }
fn default_connection_lan() -> bool { true }

impl Default for ConnectionPreferences {
    fn default() -> Self {
        Self { enabled: true, lan: true, address: None }
    }
}

enum ServerTransition {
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

/// 設定パネル。接続サーバーの実行スレッドを持つ。チケットはデバッグ表示しない。
pub struct Settings {
    pub open: bool,
    pub(crate) data_generation: u64,
    pub(crate) deepseek_config: DeepSeekConfig,
    pub(crate) deepseek_key_status: std::collections::BTreeMap<String, ApiKeyStatus>,
    pub(crate) deepseek_edit_backend: Option<String>,
    pub(crate) mcp: crate::mcp_settings::McpSettings,
    pub(crate) bundles: crate::bundle_settings::State,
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
    pub(crate) menu: Option<String>,
    pub(crate) key_edit: Option<(String, String)>,
    pub(crate) finish_archive_key: String,
    pub(crate) ssh_candidates: Option<crate::root::remote_routes_ui::SshCandidates>,
    pub lan: bool,
    pub lan_ips: Vec<String>,
    pub selected_lan: usize,
    pub status: String,
    pub addr: Option<String>,
    connection_revision: (u64, u64),
    phone_requested: bool,
    phone_invite: Option<PhoneInvite>,
    connection_details: bool,
    connection: ConnectionPreferences,
    restart_after_stop: Option<(Supervisor, bool)>,
    network_probe_running: bool,
    network_probe_after: Option<Instant>,
    resume_when_address_ready: bool,
    listen_retry: Option<(Instant, Supervisor, u16, Duration)>,
    link_url: Option<String>,
    port: Option<u16>,
    pub error: Option<String>,
    pub listen_error: Option<String>,
    phone_error: Option<String>,
    pub light: bool,
    theme_mode: ThemeMode,
    pub theme_preset: ThemePreset,
    pub provider_status: Vec<(
        &'static str,
        hisyocode_core::agent::location::Location,
        Option<hisyocode_core::provider_status::ProviderStatus>,
    )>,
    pub(super) accounts: Vec<crate::root::provider_accounts::AccountList>,
    pub(super) account_form: Option<crate::root::provider_accounts::AccountForm>,
    pub(super) account_delete: Option<crate::root::provider_accounts::AccountId>,
    pub(super) account_logins: BTreeMap<usize, crate::root::provider_accounts::AccountId>,
    pub provider_status_loading: usize,
    /// 導入とログインの状態を調べている途中の行。
    pub(crate) provider_checking: BTreeSet<String>,
    pub(crate) provider_updates: BTreeMap<String, crate::root::provider_updates::UpdateRow>,
    pub(crate) provider_logging_out: BTreeMap<String, usize>,
    pub(super) provider_logout_terminals: BTreeMap<usize, (hisyocode_core::provider_login::ProviderLogin, hisyocode_core::agent::location::Location)>,
    pub(super) provider_logout_reprobes: Vec<(hisyocode_core::provider_login::ProviderLogin, hisyocode_core::agent::location::Location)>,
    pub(crate) provider_status_seq: u64,
    pub(crate) provider_status_applied_seq: BTreeMap<String, u64>,
    pub(crate) provider_logout_errors: BTreeMap<String, String>,
    pub(crate) provider_update_batch: Option<crate::root::provider_updates::UpdateBatch>,
    pub(crate) provider_checked: Option<std::time::Instant>,
    pub provider_status_loaded: bool,
    server: Option<Server>,
    pub(crate) phone_sidebar: hisyocode_server::phone_sidebar::PhoneSidebar,
    server_transition: Option<ServerTransition>,
    pairing_file: PathBuf,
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
            .field("link_url", &self.link_url.as_ref().map(|_| "[redacted]"))
            .field("error", &self.error)
            .field("listen_error", &self.listen_error)
            .field("light", &self.light)
            .field("theme_preset", &self.theme_preset)
            .field("running", &self.server.is_some())
            .finish()
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        self.shutdown_serve();
    }
}

impl Settings {
    pub(super) fn next_provider_status_seq(&mut self) -> u64 {
        self.provider_status_seq += 1;
        self.provider_status_seq
    }

    pub(super) fn provider_logout_finished(&mut self, terminal: usize) -> bool {
        if let Some(item) = self.provider_logout_terminals.remove(&terminal) {
            self.provider_logout_reprobes.push(item);
            true
        } else {
            false
        }
    }

    pub(super) fn provider_logout_discard(&mut self, terminal: usize) -> Option<(hisyocode_core::provider_login::ProviderLogin, hisyocode_core::agent::location::Location)> {
        self.provider_logout_terminals.remove(&terminal)
    }

    pub fn new() -> Self {
        Self::with_pairing_file(default_pairing_file())
    }

    pub fn with_pairing_file(pairing_file: PathBuf) -> Self {
        let (theme, lan_ips, connection) = Self::startup_preferences(&pairing_file);
        Self::from_startup(pairing_file, theme, lan_ips, connection)
    }

    pub(crate) fn load_deepseek_config(home: &Path) -> (DeepSeekConfig, std::collections::BTreeMap<String, ApiKeyStatus>) {
        let config = deepseek_config::load(home).unwrap_or_default();
        let key_status = config.backend_key_statuses(home, &Location::Native);
        (config, key_status)
    }

    pub(crate) fn deepseek_edit_id(&self) -> &str {
        self.deepseek_edit_backend.as_deref()
            .filter(|id| self.deepseek_config.backends.contains_key(*id))
            .unwrap_or(&self.deepseek_config.active_backend)
    }

    pub(crate) fn startup_preferences(
        pairing_file: &Path,
    ) -> ((ThemeMode, ThemePreset), Vec<String>, ConnectionPreferences) {
        let connection = fs::read(pairing_file.with_file_name("connection.json"))
            .map_err(|error| error.kind())
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|_| std::io::ErrorKind::InvalidData));
        if let Err(error) = connection.as_ref() {
            if *error != std::io::ErrorKind::NotFound {
                hisyocode_core::dlog::err("connection.load", &error.to_string());
            }
        }
        (load_theme_pref(&theme_file_for(pairing_file)), hisyocode_core::sys::listen_ips().unwrap_or_default(),
            connection.unwrap_or_default())
    }

    pub(crate) fn from_startup(
        pairing_file: PathBuf,
        (theme_mode, theme_preset): (ThemeMode, ThemePreset),
        lan_ips: Vec<String>,
        connection: ConnectionPreferences,
    ) -> Self {
        let selected_lan = select_address(&lan_ips, connection.address.as_deref());
        let (deepseek_config, deepseek_key_status) =
            Self::load_deepseek_config(&hisyocode_core::sys::home_dir());
        Self {
            open: false,
            data_generation: 0,
            deepseek_config,
            deepseek_key_status,
            deepseek_edit_backend: None,
            mcp: crate::mcp_settings::McpSettings::new(),
            agent_mcp: Default::default(),
            bundles: Default::default(),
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
            menu: None,
            key_edit: None,
            finish_archive_key: String::new(),
            lan: connection.lan,
            lan_ips,
            selected_lan,
            status: "停止中".into(),
            addr: None,
            connection_revision: (phone_auth::revision(), hisyocode_core::links::revision()),
            phone_requested: false,
            phone_invite: None,
            connection_details: false,
            connection,
            restart_after_stop: None,
            listen_retry: None,
            network_probe_running: false,
            network_probe_after: None,
            resume_when_address_ready: false,
            link_url: None,
            ssh_candidates: None,
            port: None,
            error: None,
            listen_error: None,
            phone_error: None,
            light: theme_mode == ThemeMode::Light,
            theme_mode,
            theme_preset,
            provider_status: Vec::new(),
            accounts: Vec::new(),
            account_form: None,
            account_delete: None,
            account_logins: BTreeMap::new(),
            provider_status_loading: 0,
            provider_checking: BTreeSet::new(),
            provider_updates: BTreeMap::new(),
            provider_logging_out: BTreeMap::new(),
            provider_logout_terminals: BTreeMap::new(),
            provider_logout_reprobes: Vec::new(),
            provider_status_seq: 0,
            provider_status_applied_seq: BTreeMap::new(),
            provider_logout_errors: BTreeMap::new(),
            provider_update_batch: None,
            provider_checked: None,
            provider_status_loaded: false,
            server: None,
            phone_sidebar: Default::default(),
            server_transition: None,
            pairing_file,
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
        let mode = if self.light {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        self.set_theme_mode(mode);
    }

    fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.theme_mode = mode;
        if mode != ThemeMode::System {
            self.light = mode == ThemeMode::Light;
            Theme::set_light(self.light);
        }
    }

    pub(crate) fn apply_system_theme(&mut self, window: &gpui::Window, cx: &mut gpui::App) {
        if self.theme_mode == ThemeMode::System {
            self.light = matches!(
                window.appearance(),
                gpui::WindowAppearance::Light | gpui::WindowAppearance::VibrantLight
            );
            Theme::set_light(self.light);
            cx.set_global(Theme::current());
        }
    }

    pub fn set_theme_preset(&mut self, preset: ThemePreset) {
        self.theme_preset = preset;
        Theme::set_preset(preset);
    }

    pub(crate) fn theme_save(&self) -> impl FnOnce() -> Result<(), String> + Send + 'static {
        let (path, mode, preset) = (
            theme_file_for(&self.pairing_file),
            self.theme_mode,
            self.theme_preset,
        );
        move || save_theme_pref(&path, mode, preset)
    }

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

    pub fn revoke_link(&mut self, id: &str) -> Result<(), String> { hisyocode_core::links::revoke(id) }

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

    fn finish_network_probe(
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

    fn start_with_port(&mut self, supervisor: Supervisor, port: u16, address_wait: Duration) -> Result<(), String> {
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
                        .or_else(|| crate::mcp_settings::detect_tailnet().map(|(_, tailnet)| tailnet.origin));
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
        let revision = (phone_auth::revision(), hisyocode_core::links::revision());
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
    fn offer_own_mcp(auth: &hisyocode_server::mcp_auth::Authorization, supervisor: &Supervisor, port: u16) -> Result<(), String> {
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
    fn own_mcp_tokens(
        home: &Path, auth: &hisyocode_server::mcp_auth::Authorization, in_use: bool, now: std::time::SystemTime,
    ) -> Result<(String, String), &'static str> {
        use hisyocode_server::mcp_auth::Scope;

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

    fn starting(&self) -> bool {
        matches!(&self.server_transition, Some(ServerTransition::Starting { stop, .. }) if !stop.load(Ordering::SeqCst))
    }

    /// 前の失敗を出したまま、もう一度待ち受けを試している。
    fn retrying(&self) -> bool {
        self.listen_error.is_some() && matches!(self.server_transition, Some(ServerTransition::Starting { .. }))
    }

    fn switching(&self) -> bool {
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
enum NetworkAction {
    Keep,
    Resume,
    Rebind,
}

fn network_selection(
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

fn server_host(lan: bool, ips: &[String], selected: usize) -> Option<&str> {
    if lan { ips.get(selected).map(String::as_str) } else { Some("127.0.0.1") }
}

fn select_address(ips: &[String], preferred: Option<&str>) -> usize {
    if let Some(preferred) = preferred.filter(|ip| is_tailscale_ip(ip)) {
        // A saved tailnet address must not silently switch to the local network at login.
        return ips.iter().position(|ip| ip == preferred).unwrap_or(ips.len());
    }
    ips.iter().position(|ip| Some(ip.as_str()) == preferred)
        .or_else(|| ips.iter().position(|ip| is_tailscale_ip(ip)))
        .or_else(|| ips.iter().position(|ip| !is_tailscale_ip(ip)))
        .unwrap_or(0)
}

fn wait_for_listen_ips(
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
struct ServeProcess {
    child: Mutex<Option<Child>>,
    // Serve が既にこの待ち受けへ転送している。終了時も止めない。
    existing: AtomicBool,
}

impl ServeProcess {
    fn start(&self, ip: &str, expected_origin: Option<&str>, port: u16, stop: &AtomicBool) -> Result<String, String> {
        let (cli, tailnet) = crate::mcp_settings::detect_tailnet()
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

    fn running(&self) -> bool {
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

    fn stop(&self) {
        self.existing.store(false, Ordering::SeqCst);
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = child.kill();
            hisyocode_core::dlog::ok_err("phone.serve.stop", &child.wait().map_err(|error| error.to_string()));
        }
    }
}

/// アプリが強制終了すると Serve だけが残る。次の起動ではその転送をそのまま使う。
fn serve_forwards_to(config: &serde_json::Value, host_port: &str, port: u16) -> bool {
    let sessions = || std::iter::once(config)
        .chain(config["Foreground"].as_object().into_iter().flat_map(|sessions| sessions.values()));
    sessions().all(|session| session["AllowFunnel"][host_port] != true)
        && sessions().any(|session| {
            session["Web"][host_port]["Handlers"]["/"]["Proxy"] == format!("http://127.0.0.1:{port}")
        })
}

fn serve_port_in_use(config: &serde_json::Value, host_port: &str) -> bool {
    !config["TCP"]["443"].is_null() || config["AllowFunnel"][host_port] == true
        || config["Foreground"].as_object().is_some_and(|sessions| {
            sessions.values().any(|session| !session["TCP"]["443"].is_null())
        })
}

fn port_in_use_message(port: impl std::fmt::Display) -> String {
    format!("ポート {port} は使用中です")
}

fn start_server(
    bind: String, pairing_file: PathBuf, supervisor: Supervisor,
    auth: hisyocode_server::mcp_auth::Authorization, stop: Arc<AtomicBool>,
    serve: Arc<ServeProcess>, lan: bool,
    ips: Vec<String>, selected_lan: usize,
    phone_sidebar: hisyocode_server::phone_sidebar::PhoneSidebar,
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

fn theme_file_for(pairing_file: &Path) -> PathBuf {
    pairing_file
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("ui-theme"))
        .unwrap_or_else(|| hisyocode_core::sys::home_dir().join(".hisyocode").join("ui-theme"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThemeMode {
    Light,
    Dark,
    System,
}

impl ThemeMode {
    fn id(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
            Self::System => "system",
        }
    }
}

fn parse_theme_pref(text: &str) -> (ThemeMode, ThemePreset) {
    let (mode, preset) = text
        .trim()
        .split_once(':')
        .unwrap_or_else(|| (text.trim(), ""));
    let theme_mode = match mode.trim().to_ascii_lowercase().as_str() {
        "light" => ThemeMode::Light,
        "system" => ThemeMode::System,
        _ => ThemeMode::Dark,
    };
    let preset = if preset.is_empty() && theme_mode == ThemeMode::Dark {
        ThemePreset::from_id(mode)
    } else {
        ThemePreset::from_id(preset)
    };
    (theme_mode, preset)
}

fn format_theme_pref(mode: ThemeMode, preset: ThemePreset) -> String {
    if preset == ThemePreset::Default {
        mode.id().to_owned()
    } else {
        format!("{}:{}", mode.id(), preset.id())
    }
}

fn load_theme_pref(path: &Path) -> (ThemeMode, ThemePreset) {
    fs::read_to_string(path)
        .map(|text| parse_theme_pref(&text))
        .unwrap_or((ThemeMode::Dark, ThemePreset::Default))
}

fn provider_status_view(status: &hisyocode_core::provider_status::ProviderStatus) -> (String, bool, bool) {
    let label = match status.installed {
        Some(false) => "",
        _ => match status.auth {
            hisyocode_core::provider_status::AuthState::Authenticated => "ログイン中",
            hisyocode_core::provider_status::AuthState::Unauthenticated => "未ログイン",
            hisyocode_core::provider_status::AuthState::Unknown => "",
        },
    };
    let show_login = status.installed != Some(false) && status.auth != hisyocode_core::provider_status::AuthState::Authenticated;
    let show_logout = status.installed == Some(true) && status.auth != hisyocode_core::provider_status::AuthState::Unauthenticated;
    (label.into(), show_login, show_logout)
}

fn save_theme_pref(path: &Path, mode: ThemeMode, preset: ThemePreset) -> Result<(), String> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    fs::write(path, format_theme_pref(mode, preset)).map_err(|error| error.to_string())
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PanelRequest {
    pub generation: u64,
    pub page: Page,
    pub cwd: Option<PathBuf>,
    pub action_project: Option<hisyocode_core::terminal::ProjectDirectory>,
    pub repo_config_cwd: Option<PathBuf>,
    pub share_url: Option<String>,
    pub data_revision: (u64, u64, u64),
}

impl PanelRequest {
    /// 読み込み中に変わる版（data_revision）以外が同じなら、その結果は今の画面に使える。
    pub(crate) fn same_view(&self, other: &Self) -> bool {
        self.generation == other.generation && self.page == other.page && self.cwd == other.cwd
            && self.action_project == other.action_project && self.repo_config_cwd == other.repo_config_cwd
            && self.share_url == other.share_url
    }
}

pub(crate) enum UsageInput {
    Pending,
    Saved(ModelSummary),
    Sessions(Vec<hisyocode_core::session::Session>),
}

impl UsageInput {
    pub(crate) fn load(self, _models: &hisyocode_core::model_catalog::ModelCatalog) -> String {
        use hisyocode_core::usage_dash;
        let summary = match self {
            Self::Pending => return "集計中…".to_owned(),
            Self::Saved(summary) => summary,
            Self::Sessions(sessions) => usage_dash::by_model(&sessions),
        };
        let total = summary.total;
        let count = total.token_count();
        if count == 0 {
            String::new()
        } else {
            format!("{} トークン", hisyocode_core::usage::format_tokens(count))
        }
    }
}

/// 履歴の数と使用容量。開いたときと、整理した後だけ数える。
#[derive(Clone, PartialEq)]
pub(crate) struct Measured {
    history_files: u32,
    pub(crate) storage: Vec<(hisyocode_core::storage::Inventory, Arc<hisyocode_core::storage::CleanupPlan>)>,
}

#[derive(PartialEq)]
pub(crate) struct PanelData {
    pub request: Option<PanelRequest>,
    preferences: Arc<ModelPrefs>,
    key_groups: BTreeMap<&'static str, Vec<crate::keys::SettingsBinding>>,
    pub(crate) measured: Option<Measured>,
    usage_summary: String,
    qr: Option<Arc<qr::Qr>>,
    phone_devices: Result<Vec<Device>, String>,
    service_supported: bool,
    project_cwd: Option<PathBuf>,
    repositories: Vec<hisyocode_core::project_repos::RepoEntry>,
    comment_lines: Vec<String>,
    project_actions: Vec<hisyocode_core::project_actions::ProjectAction>,
    worktree_includes: Vec<String>,
    worktree_include_exists: bool,
    actions_allowed: bool,
    service: hisyocode_core::resident::Status,
    pub(crate) links: Vec<hisyocode_core::links::Link>,
}

impl Default for PanelData {
    fn default() -> Self {
        Self {
            request: None, preferences: Arc::default(),
            key_groups: BTreeMap::new(), measured: None, usage_summary: String::new(), qr: None,
            phone_devices: Ok(Vec::new()),
            service_supported: false,
            project_cwd: None,
            repositories: Vec::new(),
            comment_lines: Vec::new(),
            project_actions: Vec::new(),
            worktree_includes: Vec::new(),
            worktree_include_exists: false,
            actions_allowed: false,
            service: hisyocode_core::resident::Status::unregistered(),
            links: Vec::new(),
        }
    }
}

impl PanelData {
    pub(crate) fn load(
        home: &Path, request: PanelRequest, prefs: Arc<ModelPrefs>, usage_summary: String,
        prior_qr: Option<Arc<qr::Qr>>, measured: Option<Measured>, prior_links: Vec<hisyocode_core::links::Link>,
    ) -> Self {
        use hisyocode_core::{diff_comments, project_actions};
        let _span = hisyocode_core::dlog::slow("settings.page.load");
        let cwd = request.cwd.as_deref();
        let qr = prior_qr.or_else(|| request.share_url.as_deref().and_then(|url| {
            let _span = hisyocode_core::dlog::slow("settings.share.qr");
            qr::encode(url).ok().map(Arc::new)
        }));
        let measured = (request.page == Page::Data).then(|| measured.unwrap_or_else(|| {
            let _span = hisyocode_core::dlog::slow("settings.storage.measure");
            let now = hisyocode_core::storage::now_ms();
            Measured {
                history_files: hisyocode_core::event_replay::usage(home).files,
                storage: hisyocode_core::storage::locations(home).into_iter()
                    .map(|location| (location.inventory(), Arc::new(location.cleanup_plan(now))))
                    .collect(),
            }
        }));
        let mut data = Self {
            preferences: prefs,
            key_groups: crate::keys::display_groups(home),
            service_supported: hisyocode_core::resident::detect().is_some(),
            service: hisyocode_core::resident::status(home),
            links: hisyocode_core::links::list().unwrap_or_else(|error| {
                hisyocode_core::dlog::err("settings.links", &error);
                prior_links
            }),
            usage_summary, qr, measured, ..Default::default()
        };
        if request.page == Page::Connection {
            data.phone_devices = phone_auth::list(home);
        }
        if let Some(cwd) = request.repo_config_cwd.as_deref() {
            if hisyocode_core::checkpoint::git_context(cwd).is_some()
                || !hisyocode_core::project_repos::load(cwd).roots.is_empty()
            {
                data.repositories = hisyocode_core::project_repos::list(cwd);
            }
        }
        if let Some(cwd) = cwd {
            data.project_cwd = Some(cwd.to_path_buf());
            data.comment_lines = diff_comments::list(home, cwd).iter()
                .map(|item| format!("{} {} {}", item.id, diff_comments::location_label(item), item.body)).collect();
            data.actions_allowed = request.action_project.as_ref()
                .is_some_and(|project| project_actions::permission(home, project) == Ok(Some(true)));
            data.project_actions = project_actions::load(cwd).actions;
            data.worktree_includes = hisyocode_core::worktrees::load_worktree_include(cwd);
            data.worktree_include_exists = hisyocode_core::worktrees::worktree_include_path(cwd).exists();

        }
        data.request = Some(request);
        data
    }

    pub(crate) fn cached_qr(&self, request: &PanelRequest) -> Option<Arc<qr::Qr>> {
        self.request.as_ref().filter(|old| old.share_url == request.share_url)?;
        self.qr.clone()
    }

    pub(crate) fn cached_measurements(&self, request: &PanelRequest) -> Option<Measured> {
        self.request.as_ref().filter(|old| old.generation == request.generation)?;
        self.measured.clone()
    }
}

pub(crate) use hisyocode_core::settings_catalog::Page;
use hisyocode_core::settings_catalog::{Group, Row};

fn group_rows(group: &Group) -> impl Iterator<Item = SettingsRow> {
    let (settings, plugins) = match group {
        Group::Settings(_, rows) => (*rows, &[][..]),
        Group::BuiltinPlugins => (&[][..], plugin_host::builtins()),
    };
    settings.iter().copied().map(SettingsRow::Setting)
        .chain(plugins.iter().map(SettingsRow::Plugin))
}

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

    fn label(self, lang: UiLanguage) -> SharedString {
        match self {
            Self::Setting(row) => row.label(lang).into(),
            Self::Plugin(desc) => hisyocode_core::settings_catalog::plugin_name(desc).into(),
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
        page.groups().iter().flat_map(move |group| group_rows(group).map(move |row| (page, group, row)))
    }).filter(move |(page, group, row)| {
        let fits = |text: &str| text.to_lowercase().contains(&query);
        UiLanguage::ALL.into_iter().any(|lang| {
            page.title_for(lang).to_lowercase() == query || fits(group.title_for(lang)) || fits(&row.label(lang))
                || matches!(row, SettingsRow::Setting(row) if fits(row.description(lang)))
        })
    }).map(|(page, _, row)| (page, row))
}

/// 検索結果の場所。ページ名と、あればグループ名。
fn search_place(page: Page, row: SettingsRow, lang: UiLanguage) -> String {
    let title = page.title_for(lang);
    let group = page.groups().iter()
        .find(|group| group_rows(group).any(|candidate| candidate.id() == row.id()))
        .map_or("", |group| group.title_for(lang));
    if group.is_empty() {
        title.to_owned()
    } else {
        format!("{title} · {group}")
    }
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
        self.menu = None;
        self.key_edit = None;
        self.error = None;
    }

    pub(crate) fn move_page(&mut self, delta: isize) {
        let index = Page::ALL
            .iter()
            .position(|page| *page == self.page)
            .unwrap();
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

    pub(crate) fn jump(&mut self, page: Page, id: &'static str) {
        self.select_page(page);
        if page == Page::Connection && connection_detail(id) {
            self.connection_details = true;
        }
        self.jump_to = Some(id);
    }

    pub(crate) fn scroll(&self) -> &gpui::ScrollHandle {
        &self.page_scroll[self.page as usize]
    }
}

fn matches(root: &RootView) -> impl Iterator<Item = (Page, SettingsRow)> + '_ {
    search_rows(&root.settings.query).filter(|(_, row)| row_available(root, *row, true))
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

fn connection_detail(id: &str) -> bool {
    matches!(id, "server" | "listen-address" | "login-startup" | "phone-apns")
}

fn is_child_row(id: &str) -> bool {
    matches!(
        id,
        "titles.setInstructions"
            | "finish-archive-judge"
            | "finish-archive-key"
            | "auto-archive-after"
            | "hibernate-after"
            | "compact-threshold"
            | "cache-compact-claude-ttl"
            | "cache-compact-codex-ttl"
            | "cache-compact-opencode-ttl"
            | "cache-compact-antigravity-ttl"
    )
}

/// 子の行を操作する親のトグル。
fn parent_row(id: &str) -> Option<&'static str> {
    match id {
        "titles.setInstructions" => Some("features.toggleAutoTitle"),
        "finish-archive-judge" | "finish-archive-key" => Some("features.toggleFinishArchive"),
        "auto-archive-after" => Some("features.toggleAutoArchive"),
        "hibernate-after" => Some("settings.toggleHibernate"),
        "compact-threshold" => Some("features.toggleAutoCompact"),
        "cache-compact-claude-ttl" => Some("features.toggleCacheCompact"),
        "cache-compact-codex-ttl" => Some("features.toggleCodexCacheCompact"),
        "cache-compact-opencode-ttl" => Some("features.toggleOpenCodeCacheCompact"),
        "cache-compact-antigravity-ttl" => Some("features.toggleAntigravityCacheCompact"),
        _ => None,
    }
}

/// フォルダの上書きを含む、現在有効なトグルの値。
fn resolved_toggle_on(root: &RootView, command: &'static str) -> bool {
    let Some(key) = Row(command, "", "").layered() else {
        return false;
    };
    let frame = root.frame_data();
    frame
        .resolved
        .as_ref()
        .and_then(|resolved| resolved.get(key))
        .map(|flag| flag.value)
        .or_else(|| hisyocode_core::settings_layers::LayerPatch::from(&frame.features).get(key))
        .unwrap_or(false)
}

/// 子の行は、親のトグルがオフのあいだ隠れる。
fn parent_enabled(root: &RootView, id: &str) -> bool {
    let cache = root.fill.prefs.cache_compact;
    match id {
        "titles.setInstructions" | "auto-archive-after" | "compact-threshold" => {
            parent_row(id).is_none_or(|parent| resolved_toggle_on(root, parent))
        }
        "finish-archive-judge" | "finish-archive-key" => root.fill.prefs.finish_archive.enabled,
        "hibernate-after" => root.fill.prefs.hibernate,
        "cache-compact-claude-ttl" => cache.enabled,
        "cache-compact-codex-ttl" => cache.codex_enabled,
        "cache-compact-opencode-ttl" => cache.opencode_enabled,
        "cache-compact-antigravity-ttl" => cache.antigravity_enabled,
        _ => true,
    }
}

fn compaction_customized(root: &RootView) -> bool {
    !root.fill.prefs.claude_auto_compact
        || root.fill.prefs.cache_compact != hisyocode_core::ui_prefs::CacheCompactPrefs::default()
        || resolved_toggle_on(root, "features.toggleAutoCompact")
        || root.frame_data().features.auto_compact
        || root.frame_data().features.auto_compact_threshold != hisyocode_core::extra::compact_threshold()
}

fn reset_compaction(root: &mut RootView) -> Result<(), String> {
    root.fill.prefs.claude_auto_compact = true;
    root.fill.prefs.cache_compact = hisyocode_core::ui_prefs::CacheCompactPrefs::default();
    root.save_ui_preferences()?;
    if resolved_toggle_on(root, "features.toggleAutoCompact")
        || root.frame_data().features.auto_compact_threshold != hisyocode_core::extra::compact_threshold()
    {
        root.reset_compaction_features()?;
    }
    root.fill.note("会話の圧縮を推奨値に戻しました");
    Ok(())
}

/// 自動圧縮をユーザー層・フォルダ層ともにオフ、使用率を既定へ戻す。
/// フォルダ層は、上書きがあるときだけ消し、新たな上書きは作らない。
pub(crate) fn reset_compaction_features_in(home: &Path, dirs: &[PathBuf]) -> Result<(), String> {
    use hisyocode_core::settings_layers::{self, Layer};
    for dir in dirs {
        if dir.is_dir() && settings_layers::load_patch(&settings_layers::project_path(dir)).auto_compact.is_some() {
            settings_layers::write_layer(home, Some(dir), Layer::Project, "compact", None)?;
        }
    }
    let mut features = hisyocode_core::extra::get_in(home);
    features.auto_compact = false;
    features.auto_compact_threshold = hisyocode_core::extra::compact_threshold();
    hisyocode_core::extra::save_in(home, features).map(|_| ())
}

fn row_available(root: &RootView, row: SettingsRow, searching: bool) -> bool {
    let SettingsRow::Setting(row) = row else {
        return true;
    };
    let settings = &root.settings;
    let data = &root.frame_data().settings;
    if settings.query.is_empty() && connection_detail(row.0) && !settings.connection_details {
        return false;
    }
    if !searching && !parent_enabled(root, row.0) {
        return false;
    }
    let project_loaded = data.project_cwd.is_some()
        && root.settings_project_path() == data.project_cwd;
    match row.0 {
        "linked-pcs" => !root.remotes.is_empty() || !data.links.is_empty(),
        "provider-versions" => root.last_probes.as_deref().is_some_and(meaningfully_present),
        "project-providers" => root.settings_cwd().is_some(),
        "project-default-permission" => root.settings_project_path().is_some(),
        "listen-address" => !settings.lan_ips.is_empty(),
        "phone-devices" => !data.phone_devices.as_ref().is_ok_and(Vec::is_empty),
        "login-startup" => data.service_supported,
        "update-channel" | "update-apply" => hisyocode_core::release_update::supported(),
        "project.identity" | "repository" | "project-actions" | "worktree-include" | "schedule" | "automation" | "issues" | "settings.resetProject" =>
            root.settings_project_path().is_some(),
        "diff-comments" => project_loaded && !data.comment_lines.is_empty(),
        "running-servers" => !root.running_server_ids().is_empty(),
        _ => true,
    }
}

pub(crate) fn element(root: &mut RootView, viewport_width: f32, window: &gpui::Window, cx: &mut Context<RootView>) -> impl IntoElement {
    let jump_to = root.settings.jump_to.take()
        .map(|id| match parent_row(id) {
            Some(parent) if !parent_enabled(root, id) => parent,
            _ => id,
        });
    let settings = &root.settings;
    let page = settings.page;
    let lang = root.fill.prefs.language;
    let label = |ja| ui_label(lang, ja);
    let theme = Theme::current();
    let cwd = root.settings_cwd();
    let subtitle = cwd
        .filter(|_| page == Page::Project)
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned());

    let mut nav = div()
        .id("settings-nav-items")
        .flex()
        .flex_col()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(&settings.search_scroll)
        .gap(SP_HALF)
        .pb(SP_3);
    if settings.query.trim().is_empty() {
        let mut previous_group = None;
        for entry in Page::ALL {
            let group = label(entry.nav_group());
            if previous_group != Some(group) {
                nav = nav.child(
                    div()
                        .px(SP_2)
                        .pt(if previous_group.is_none() { SP_1 } else { SP_3 })
                        .pb(SP_1)
                        .text_size(theme::TEXT_MICRO)
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(rgb(theme.fg[2]))
                        .child(group),
                );
                previous_group = Some(group);
            }
            nav = nav.child(
                nav_item(format!("settings-nav-{}", entry.id()), entry.title_for(lang), entry == page, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                        root.hermes.editing = None;
                        root.plugins.settings_editing = None;
                        root.settings.select_page(entry);
                        root.remember_settings_page();
                        root.focus = Focus::Settings;
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })),
            );
        }
        if root.app_control.controller.is_some() {
            nav = nav.child(nav_item("settings-nav-app-control".into(), label(crate::root::app_control_ui::OPEN_LABEL), false, theme)
                .debug_selector(|| "settings-nav-app-control".into())
                .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                    root.last_error = root.app_control_command(crate::root::app_control_ui::MANAGE).err();
                    cx.notify();
                })));
        }
    } else {
        let results: Vec<_> = matches(root).collect();
        nav = nav.children(results.into_iter().enumerate().map(|(index, (page, row))| {
                let place = search_place(page, row, lang);
                nav_item(format!("settings-result-{}", row.search_id()), row.label(lang), index == settings.search_index, theme)
                    .child(hint(place, theme))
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

    let available = px(viewport_width) - theme::SETTINGS_NAV_W - SP_8 - SP_8;
    let content_width = available.max(Pixels::ZERO).min(WIDE_W);
    let mut content = div()
        .id("settings-scroll")
        .debug_selector(|| "settings-scroll".into())
        .flex()
        .flex_col()
        .items_center()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .track_scroll(settings.scroll())
        .px(SP_8)
        .pb(SP_6);
    let project_empty = page == Page::Project && root.settings_project_path().is_none();
    if project_empty {
        content = content.child(
            div()
                .w(content_width)
                .min_w_0()
                .child(ui::empty_message(
                    Some(label("スレッドやフォルダを選ぶと、作業フォルダの設定が表示されます").into()),
                    theme,
                ))
                .debug_selector(|| "settings-project-empty".into()),
        );
    }
    let mut row_index = usize::from(project_empty);
    for group in page.groups() {
        let title = group.title_for(lang);
        let mut rows = group_rows(group)
            .filter(|row| row_available(root, *row, false))
            .peekable();
        let mut first = true;
        while let Some(row) = rows.next() {
            if jump_to == Some(row.id()) {
                settings.scroll().scroll_to_top_of_item(row_index);
            }
            row_index += 1;
            let divider = rows.peek().is_some();
            content = content.child(
                div()
                    .w(content_width)
                    .min_w_0()
                    .flex_shrink_0()
                    .when(first && !title.is_empty(), |section| {
                        if group.title() == "会話の圧縮" && compaction_customized(root) {
                            section.child(div().pt(SP_8).pb(SP_2).flex().items_center().justify_between()
                                .child(ui::section_heading(title, theme))
                                .child(control_button("settings-compaction-reset", label("推奨値に戻す"), false, theme)
                                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                                        root.last_error = reset_compaction(root).err();
                                        root.refresh_frame(cx);
                                        cx.notify();
                                    }))))
                        } else {
                            section.child(section_label(title, theme))
                        }
                    })
                    .child(
                        div()
                            .when(divider, |row| {
                                row.border_b_1().border_color(rgb(theme.line))
                            })
                            .when(is_child_row(row.id()), |row| row.pl(SP_6))
                            .child(match row {
                                SettingsRow::Setting(row) => render_row(root, row, theme, cx),
                                SettingsRow::Plugin(desc) => {
                                    match plugin_host::native_plugin(&desc.id) {
                                        Some(plugin) => plugin.render_settings(root, theme, cx),
                                        None => {
                                            root.render_web_plugin_settings(&desc.id, theme, cx)
                                        }
                                    }
                                }
                            }),
                    ),
            );
            first = false;
        }
    }

    if page == Page::General {
        content = content.child(
            div().w(content_width).min_w_0().flex_shrink_0()
                .child(section_label(label("ブラウザ"), theme))
                .child(root.render_browser_settings(theme, cx)),
        );
    }

    let panel = div()
        .id("settings-panel")
        .debug_selector(|| "settings-panel".into())
        .size_full()
        .flex()
        .overflow_hidden()
        .child(
            div()
                .w(crate::theme::SETTINGS_NAV_W)
                .flex_shrink_0()
                .min_h_0()
                .flex()
                .flex_col()
                .bg(rgb(theme.bg[0]))
                .border_r_1()
                .border_color(rgb(theme.line))
                .px(SP_3)
                .gap(SP_2)
                .child(
                    div()
                        .h(TOPBAR_H)
                        .flex_shrink_0()
                        .px(SP_2)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(crate::theme::TEXT_LG)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(label("設定")),
                        )
                        .child(
                            crate::ui::icon_close_button("settings-close", label("閉じる · Esc"), theme)
                                .debug_selector(|| "settings-close".into())
                                .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                                    let _ = root.dispatch("settings.close");
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    ui::input_shell("settings-search", settings.search_focused, true, theme)
                        .debug_selector(|| "settings-search".into())
                        .min_w_0()
                        .h(CONTROL_H)
                        .flex()
                        .items_center()
                        .gap(SP_2)
                        .px(SP_2)
                        .child(ui::icon(Icon::Search, SP_3 + SP_HALF, theme.fg[1]))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|root, _, window, cx| {
                                root.hermes.editing = None;
                                root.plugins.settings_editing = None;
                                root.settings.focused_filter = None;
                                root.settings.search_focused = true;
                                root.focus = Focus::Settings;
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }),
                        )
                        .child(div().flex_1().min_w_0().child(input_field(
                            &root.text_input,
                            InputField::SettingsSearch,
                            &settings.query,
                            label("設定を検索"),
                            cx,
                        )))
                        .when(!settings.query.is_empty(), |search| {
                            search.child(
                                ui::button_shell(
                                    "settings-search-clear",
                                    ButtonVariant::Ghost,
                                    false,
                                    true,
                                    theme,
                                )
                                .size(CONTROL_SM_H)
                                .px(Pixels::ZERO)
                                .child(ui::icon(Icon::X, SP_3 + SP_HALF, theme.fg[1]))
                                .tooltip(theme::tooltip(label("検索をクリア")))
                                .debug_selector(|| "settings-search-clear".into())
                                .on_click(cx.listener(
                                    |root, _: &gpui::ClickEvent, window, cx| {
                                        let had_query = !root.settings.query.is_empty();
                                        root.settings.set_query(String::new());
                                        root.settings.search_focused = had_query;
                                        root.ensure_focus(cx).focus(window);
                                        cx.notify();
                                    },
                                )),
                            )
                        }),
                )
                .child(nav),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(
                    div()
                        .flex()
                        .justify_center()
                        .px(SP_8)
                        .h(TOPBAR_H)
                        .flex_shrink_0()
                        .border_b_1()
                        .border_color(rgb(theme.line))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(SP_3)
                                .w(content_width)
                                .min_w_0()
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_size(TEXT_XL)
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(page.title_for(lang))
                                        .debug_selector(|| "settings-page-title".into()),
                                )
                                .when_some(subtitle, |header, subtitle| {
                                    header.child(hint(subtitle, theme).truncate())
                                }),
                        ),
                )
                .when_some(root.last_error.as_ref(), |panel, error| {
                    panel.child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .justify_center()
                            .px(SP_8)
                            .pt(SP_2)
                            .child(
                                div()
                                    .w(content_width)
                                    .min_w_0()
                                    .debug_selector(|| "settings-error-banner".into())
                                    .child(
                                        ui::error_banner_shell(theme)
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .whitespace_normal()
                                                    .debug_selector(|| "settings-error-text".into())
                                                    .child(label("設定を変更できません")),
                                            )
                                            .child(settings_menu(
                                                "settings-error-details",
                                                label("エラーの詳細"),
                                                div().child(label("詳細")),
                                                vec![ui::error_banner_details(format_error(lang, error), theme)
                                                    .into_any_element()],
                                                settings,
                                                theme,
                                                cx,
                                            ))
                                            .child(
                                                ui::icon_close_button("settings-error-close", label("閉じる"), theme)
                                                    .debug_selector(|| "settings-error-close".into())
                                                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                                                        root.last_error = None;
                                                        root.settings.menu = None;
                                                        cx.notify();
                                                    })),
                                            ),
                                    ),
                            ),
                    )
                })
                .when_some(root.fill.status.as_deref(), |panel, status| {
                    panel.child(
                        div()
                            .id("settings-command-result")
                            .pl(SP_8)
                            .pr(SP_6)
                            .py(SP_1)
                            .max_h(SP_12 + SP_12)
                            .overflow_y_scroll()
                            .child(crate::session_list::stacked_text(status, theme, None)),
                    )
                })
                .child(ui::surface_motion(
                    page.id(),
                    content,
                    theme::MOTION_FAST,
                    Pixels::ZERO,
                ))
                .when(
                    page == Page::Providers && root.active_login_terminal_ref().is_some(),
                    |page| {
                        page.child(
                            div()
                                .id("settings-login-terminal")
                                .pl(SP_8)
                                .pr(SP_6)
                                .pb(SP_3)
                                .child(root.render_login_terminal(window, cx)),
                        )
                    },
                ),
        );
    ui::surface_motion(
        "settings-surface",
        panel,
        theme::MOTION_BASE,
        theme::MOTION_SHIFT,
    )
}

fn nav_item(id: String, label: impl Into<SharedString>, active: bool, theme: Theme) -> gpui::Stateful<gpui::Div> {
    let selector = id.clone();
    let label = label.into();
    let caption = div().flex().items_center().gap_2().child(label.clone());
    #[cfg(test)]
    let caption = crate::theme::hover_test::measure_label(caption, label);
    ui::button_shell(
        SharedString::from(id),
        ButtonVariant::Ghost,
        active,
        true,
        theme,
    )
    .debug_selector(move || selector.clone())
    .flex_col()
    .items_start()
    .justify_center()
    .min_h(CONTROL_H)
    .h_auto()
    .flex_shrink_0()
    .px(SP_2)
    .gap(Pixels::ZERO)
    .when(active, |item| item.font_weight(gpui::FontWeight::MEDIUM))
    .child(caption)
}

fn storage_size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = 0usize;
    let units = ["B", "KiB", "MiB", "GiB"];
    while value >= 1024. && unit < units.len() - 1 { value /= 1024.; unit += 1; }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", units[unit]) }
}

fn storage_row(root: &RootView, row: Row, theme: Theme, cx: &mut Context<RootView>) -> gpui::AnyElement {
    let lang = root.fill.prefs.language;
    let data = root.frame_data();
    let storage = data.settings.measured.as_ref().map_or(&[][..], |data| &data.storage);
    let mut lines = div().flex().flex_col().gap_2().mt_2()
        .when(storage.is_empty(), |lines| {
            let loaded = data.settings.request.as_ref().is_some_and(|request| request.page == Page::Data);
            lines.child(hint(if loaded { "使用量を取得できませんでした" } else { "使用量を読み込み中…" }, theme))
        });
    for (index, (inventory, plan)) in storage.iter().enumerate() {
        let selector = if index == 0 { "storage-organize".into() } else { format!("storage-organize-{index}") };
        let button = crate::ui::compact_button(
            SharedString::from(selector.clone()), ui_label(lang, "整理"), crate::ui::ButtonVariant::Secondary,
            false, !plan.items.is_empty(), theme,
        )
        .debug_selector(move || selector.clone())
        .when(plan.items.is_empty(), |button| button.tooltip(crate::theme::tooltip("整理できる不要データはありません")))
        .when(!plan.items.is_empty(), |button| {
            let plan = plan.clone();
            button.on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                root.request_storage_cleanup(plan.clone());
                cx.notify();
            }))
        });
        let mut section = div().flex().flex_col().gap_1().pt_2()
            .child(div().flex().items_center().justify_between()
                .child(div().font_weight(gpui::FontWeight::MEDIUM).child(plan.location_label().to_owned()))
                .child(button));
        for category in [
            hisyocode_core::storage::Category::Events,
            hisyocode_core::storage::Category::Attachments,
            hisyocode_core::storage::Category::Images,
            hisyocode_core::storage::Category::Caches,
            hisyocode_core::storage::Category::Logs,
            hisyocode_core::storage::Category::Terminals,
            hisyocode_core::storage::Category::Archived,
            hisyocode_core::storage::Category::Other,
        ] {
            let usage = inventory.categories.get(&category).cloned().unwrap_or_default();
            section = section.child(div().flex().justify_between().text_size(crate::theme::TEXT_SM)
                .text_color(rgb(theme.fg[1])).child(ui_label(lang, category.label()))
                .child(format!("{} · {} {}", storage_size(usage.bytes), usage.files, ui_label(lang, "件"))));
        }
        lines = lines.child(section.child(div().flex().justify_between().mt_1()
            .font_weight(gpui::FontWeight::MEDIUM).child(ui_label(lang, "合計")).child(storage_size(inventory.total.bytes))));
    }
    if let Some(bytes) = root.storage_freed {
        lines = lines.child(div().text_color(rgb(theme.accent)).child(format!("{} {}", ui_label(lang, "前回の整理で"), storage_size(bytes))));
    }
    let auto = root.fill.prefs.storage_auto_cleanup;
    let auto_switch = crate::ui::toggle_switch("storage-auto-cleanup", ui_label(lang, "この PC を自動で整理"), auto, theme)
        .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
            root.fill.prefs.storage_auto_cleanup = !root.fill.prefs.storage_auto_cleanup;
            root.last_error = root.save_ui_preferences().err();
            cx.notify();
        }));
    div().id("settings-row-storage-organize").debug_selector(|| "settings-row-storage-organize".into())
        .flex().flex_col().py_2().gap_2()
        .child(div().flex().flex_col().child(row.1).child(hint(row.2, theme)))
        .child(lines)
        .child(div().flex().items_center().justify_between().gap_2()
            .child(ui_label(lang, "この PC を自動で整理"))
            .child(auto_switch))
        .into_any_element()
}

fn worktree_cleanup_row(root: &RootView, row: Row, theme: Theme, cx: &mut Context<RootView>) -> gpui::AnyElement {
    let lang = root.fill.prefs.language;
    let prefs = root.fill.prefs.worktree_cleanup;
    let count = root.archived_worktrees.len();
    let limit_label = |value, unit| if value == 0 { ui_label(lang, "無制限").to_owned() } else { format!("{value} {}", ui_label(lang, unit)) };
    let toggle_label = ui_label(lang, "アーカイブ時に worktree を保管して片づける");
    let toggle = ui::toggle_switch("worktree-cleanup-toggle", toggle_label, prefs.archive_on_thread_archive, theme)
        .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
            root.last_error = root.dispatch("worktree.cleanup.toggle").err();
            cx.notify();
        }));
    div().id("settings-row-worktree-cleanup").debug_selector(|| "settings-row-worktree-cleanup".into())
        .flex().flex_col().py_2().gap_1()
        .child(row.1)
        .child(setting_row(toggle_label, "", toggle, theme))
        .child(setting_row(ui_label(lang, "残す件数"), "", crate::root::command_button(cx, "worktree.cleanup.count", &limit_label(prefs.max_kept, "件"), theme), theme))
        .child(setting_row(ui_label(lang, "残す日数"), "", crate::root::command_button(cx, "worktree.cleanup.age", &limit_label(prefs.max_age_days, "日"), theme), theme))
        .child(div().flex().flex_wrap().items_center().justify_between().gap_2()
            .when(count > 0, |row| row.child(hint(if lang == UiLanguage::En {
                format!("{count} saved worktree{}", if count == 1 { "" } else { "s" })
            } else { format!("保管中の worktree {count} 件") }, theme)))
            .child(crate::root::command_button(cx, "worktree.cleanup", ui_label(lang, "古い worktree を整理"), theme)))
        .into_any_element()
}

fn render_row(root: &RootView, row: Row, theme: Theme, cx: &mut Context<RootView>) -> gpui::AnyElement {
    use hisyocode_core::settings_catalog;
    let lang = root.fill.prefs.language;
    let localize = |ja| ui_label(lang, ja);
    let Row(id, label, description) = Row(row.0, row.label(lang), row.description(lang));
    let row = Row(id, label, description);
    if id == "resources" { return root.resource_page(theme, cx).into_any_element(); }
    if id == crate::bundle_settings::ROW { return crate::bundle_settings::element(root, theme, cx).into_any_element(); }
    if id == "agent-mcp" { return crate::agent_mcp_settings::element(root, theme, cx).into_any_element(); }
    if id == "mcp" { return crate::mcp_settings::element(root, theme, cx).into_any_element(); }
    if id == "plugins-visibility" { return root.render_plugins_visibility_settings(row, theme, cx); }
    if id == "plugins-position" { return root.render_plugins_position_settings(row, theme, cx); }
    if id == "plugins-custom" { return root.render_custom_plugins_settings(theme, cx); }
    if id == "worktree-cleanup" { return worktree_cleanup_row(root, row, theme, cx); }
    if id == "storage.organize" { return storage_row(root, row, theme, cx); }
    if id == "phone-pair" { return phone_pairing_row(root, row, theme, cx).into_any_element(); }
    if id == "phone-devices" { return phone_device_rows(root, theme, cx).into_any_element(); }
    if id == "connection-details" {
        let expanded = root.settings.connection_details;
        return div().id(id).debug_selector(|| "settings-row-connection-details".into())
            .flex().py_1()
            .child(crate::ui::button_shell("settings-connection-details", crate::ui::ButtonVariant::Ghost, false, true, theme)
                .h(crate::theme::CONTROL_SM_H)
                .child(crate::ui::animated_disclosure_icon(expanded, px(14.), theme.fg[1]))
                .child(label)
                .debug_selector(|| "settings-connection-details".into())
                .tab_index(1)
                .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                    root.settings.connection_details = !root.settings.connection_details;
                    cx.notify();
                })))
            .into_any_element();
    }
    let settings = &root.settings;
    let frame = root.frame_data();
    let features = &frame.features;
    let data = &frame.settings;
    let mut details = div().flex().flex_col().min_w_0();
    let mut subtitle = description.to_owned();
    let control = match id {
        "os-notify" => {
            let value = if features.notify {
                hisyocode_core::notify::os_problem().unwrap_or_else(|| localize("オン").into())
            } else {
                localize("オフ").into()
            };
            setting_value(value, theme).into_any_element()
        }
        "language" => {
            let choices = ui::segment_control("settings-language", theme);
            choices.row(UiLanguage::ALL.map(|choice| {
                choices.item(choice.code(), choice.native_label(), choice == lang, true)
                    .debug_selector(move || format!("settings-language-{}", choice.code()))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.set_language(choice, cx);
                    }))
            })).into_any_element()
        }
        "theme" => {
            let choices = ui::segment_control("settings-theme", theme);
            choices
                .row(
                    [
                        (ThemeMode::Light, "ライト"),
                        (ThemeMode::Dark, "ダーク"),
                        (ThemeMode::System, "OS に合わせる"),
                    ]
                    .map(|(mode, label)| {
                        choices
                            .item(mode.id(), localize(label), settings.theme_mode == mode, true)
                            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                                root.settings.set_theme_mode(mode);
                                root.settings.apply_system_theme(window, cx);
                                root.last_error = root
                                    .save_state_file(
                                        "preferences.theme.save",
                                        root.settings.theme_save(),
                                    )
                                    .err();
                                cx.set_global(Theme::current());
                                cx.notify();
                            }))
                    }),
                )
                .into_any_element()
        }
        "color-theme" => {
            let choices = ui::segment_control("settings-color-theme", theme);
            choices
                .row(ThemePreset::ALL.into_iter().chain(crate::custom_theme::all()).map(|preset| {
                    choices
                        .item(
                            preset.id(),
                            ui_label(lang, preset.label()),
                            settings.theme_preset == preset,
                            true,
                        )
                        .debug_selector(move || format!("settings-color-theme-{}", preset.id()))
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.settings.set_theme_preset(preset);
                            root.last_error = root
                                .save_state_file(
                                    "preferences.theme.save",
                                    root.settings.theme_save(),
                                )
                                .err();
                            cx.set_global(Theme::current());
                            cx.notify();
                        }))
                }))
                .into_any_element()
        }
        "custom-theme" => {
            let swatches = crate::theme::ACCENTS.map(|(label, accent)| {
                ui::compact_button(
                    SharedString::from(format!("settings-custom-theme-{label}")),
                    ui_label(lang, label),
                    ButtonVariant::Secondary,
                    false,
                    true,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                    let result = crate::custom_theme::create_accent(root.settings.theme_preset, label, accent);
                    root.last_error = result.and_then(|preset| root.apply_color_theme(preset)).err();
                    cx.set_global(Theme::current());
                    cx.notify();
                }))
            });
            div().flex().flex_wrap().items_center().justify_end().gap_1()
                .children(swatches)
                .child(control_button("settings-custom-theme-import", ui_label(lang, "取り込む"), false, theme)
                    .on_click(cx.listener(|_, _: &gpui::ClickEvent, _, cx| {
                        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
                            files: true, directories: false, multiple: false, prompt: Some("テーマ".into()),
                        });
                        cx.spawn(async move |this, cx| {
                            let result = match paths.await {
                                Ok(Ok(Some(paths))) => match paths.into_iter().next() {
                                    Some(path) => cx.background_executor()
                                        .spawn(async move { crate::custom_theme::import(&path) }).await,
                                    None => return,
                                },
                                Ok(Err(_)) => Err("テーマのファイルを開けませんでした".to_owned()),
                                _ => return,
                            };
                            let _ = this.update(cx, |root, cx| {
                                root.last_error = result.and_then(|preset| root.apply_color_theme(preset)).err();
                                cx.set_global(Theme::current());
                                cx.notify();
                            });
                        }).detach();
                    })))
                .into_any_element()
        }
        "text-size" => {
            let choices = ui::segment_control("settings-text-size", theme);
            choices
                .row(
                    hisyocode_core::ui_prefs::TextSize::ALL
                        .into_iter()
                        .zip([
                            "settings-text-size-small",
                            "settings-text-size-standard",
                            "settings-text-size-large",
                        ])
                        .map(|(size, id)| {
                            choices
                                .item(id, localize(size.label()), root.fill.prefs.text_size == size, true)
                                .debug_selector(move || id.into())
                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    root.last_error = root.set_text_size(size).err();
                                    cx.notify();
                                }))
                        }),
                )
                .into_any_element()
        }
        "transcript-detail" => {
            use hisyocode_core::ui_prefs::TranscriptDetail;
            let choices = ui::segment_control("settings-transcript-detail", theme);
            choices.row(TranscriptDetail::ALL.map(|mode| {
                let id = ("settings-transcript-detail", mode as u32);
                choices.item(id, localize(mode.label()), root.fill.prefs.transcript_detail == mode, true)
                    .debug_selector(move || format!("settings-transcript-detail-{mode:?}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.set_transcript_detail(mode).err();
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "chat-width" => {
            use hisyocode_core::ui_prefs::ChatWidth;
            let choices = ui::segment_control("settings-chat-width", theme);
            choices.row(ChatWidth::ALL.map(|width| {
                choices.item(("chat-width", width as u32), localize(width.label()), root.fill.prefs.chat_width == width, true)
                    .debug_selector(move || format!("chat-width-{width:?}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| root.set_chat_width(width, cx)))
            })).into_any_element()
        }
        "body-font" | "code-font" => {
            let code = id == "code-font";
            let current = if code { &root.fill.prefs.code_font } else { &root.fill.prefs.body_font };
            let choices = ui::segment_control(if code { "settings-code-font" } else { "settings-body-font" }, theme);
            let mut items = vec![String::new()];
            items.extend(crate::theme::font_choices(cx, code).iter().cloned());
            choices.row(items.into_iter().enumerate().map(|(index, family)| {
                let label = if family.is_empty() { localize("標準").to_owned() } else { family.clone() };
                choices.item((if code { "code-font" } else { "body-font" }, index), label, *current == family, true)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| root.set_conversation_font(code, &family, cx)))
            })).into_any_element()
        }
        "closed-pr-action" => {
            use hisyocode_core::ui_prefs::ClosedPrAction;
            let choices = ui::segment_control("settings-closed-pr-action", theme);
            choices.row(ClosedPrAction::ALL.map(|value| {
                choices.item(("closed-pr-action", value as u32), localize(value.label()), root.fill.prefs.closed_pr_action == value, true)
                    .debug_selector(move || format!("closed-pr-action-{value:?}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.set_closed_pr_action(value).err();
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "reduced-motion" => {
            use hisyocode_core::ui_prefs::ReducedMotion;
            let choices = crate::ui::segment_control("settings-reduced-motion", theme);
            choices.row([
                (ReducedMotion::System, "OS に合わせる"),
                (ReducedMotion::On, "オン"),
                (ReducedMotion::Off, "オフ"),
            ].map(|(setting, label)| {
                choices.item(("reduced-motion", setting as u32), localize(label), root.fill.prefs.reduced_motion == setting, true)
                    .debug_selector(move || format!("reduced-motion-{setting:?}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| root.set_reduced_motion(setting, cx)))
            })).into_any_element()
        }
        "notify-completed" => {
            use hisyocode_core::ui_prefs::CompletedNotify;
            let choices = crate::ui::segment_control("settings-notify-completed", theme);
            choices.row([
                (CompletedNotify::OtherThread, "別の会話のとき", "notify.completed.otherThread"),
                (CompletedNotify::Always, "いつも", "notify.completed.always"),
                (CompletedNotify::Off, "オフ", "notify.completed.off"),
            ].map(|(value, label, command)| choices.item(command, localize(label), root.fill.prefs.notify.completed == value, true)
                .debug_selector(move || command.into())
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| { let _ = root.dispatch(command); cx.notify(); }))))
                .into_any_element()
        }
        "notify.toggleScreenReader" => toggle(cx, id, label, root.fill.prefs.screen_reader_announce, theme, id).into_any_element(),
        "notify.toggleApproval" => toggle(cx, id, label, root.fill.prefs.notify.approval, theme, id).into_any_element(),
        "notify.toggleQuestion" => toggle(cx, id, label, root.fill.prefs.notify.question, theme, id).into_any_element(),
        "notify.toggleFailed" => toggle(cx, id, label, root.fill.prefs.notify.failed, theme, id).into_any_element(),
        "notify-sound" => {
            let choices = crate::ui::segment_control("settings-notify-sound", theme);
            choices.row(hisyocode_core::notify::sound_choices().iter().map(|&(value, label)| {
                choices.item(SharedString::from(format!("notify-sound-{value}")), localize(label), root.fill.prefs.notify_sound == value, true)
                    .debug_selector(move || format!("notify-sound-{value}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| root.set_notify_sound(value, cx)))
            })).into_any_element()
        }
        "editor" => {
            let current = root.fill.prefs.editor.clone();
            let choices = ui::segment_control("settings-editor", theme);
            let installed = [("code", "VS Code"), ("cursor", "Cursor"), ("zed", "Zed")]
                .into_iter().filter(|(bin, _)| *bin == current || editor_installed(bin));
            choices.row(std::iter::once(("", "既定")).chain(installed).map(|(bin, label)| {
                choices.item(SharedString::from(format!("editor-{bin}")), localize(label), current == bin, true)
                    .debug_selector(move || format!("settings-editor-{bin}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.set_editor(bin);
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "settings.toggleResources" => toggle(cx, id, label, root.fill.prefs.show_resources, theme, id).into_any_element(),
        "settings.toggleKeepAwake" => toggle(cx, id, label, root.fill.prefs.keep_awake, theme, id).into_any_element(),
        "settings.toggleKeepRunning" => toggle(cx, id, label, root.fill.prefs.keep_running, theme, id).into_any_element(),
        "settings.toggleResumeWork" => toggle(cx, id, label, root.fill.prefs.resume_work, theme, id).into_any_element(),
        "settings.toggleHibernate" => toggle(cx, id, label, root.fill.prefs.hibernate, theme, id).into_any_element(),
        "hibernate-after" => div().id("settings-hibernate-after").flex().items_center().gap_2()
            .child(chip(lang, cx, "hibernate-decrease", "−", theme, "settings.decreaseHibernate"))
            .child(div().min_w(px(72.)).text_center().child(localize_duration(hisyocode_core::ui_prefs::hibernate_label(root.fill.prefs.hibernate_minutes), lang)))
            .child(chip(lang, cx, "hibernate-increase", "＋", theme, "settings.increaseHibernate"))
            .into_any_element(),
        "workspace.toggleGrouping" => toggle(cx, id, label, root.workspace_grouped(), theme, id).into_any_element(),
        "titles.setInstructions" => commands(lang, cx, &[("titles.setInstructions", "編集")], theme).into_any_element(),
        "git.toggleKeepDefaultFresh" => toggle(cx, id, label, root.fill.prefs.keep_default_fresh, theme, id).into_any_element(),
        "git.toggleStripAiCoauthor" => toggle(cx, id, label, root.fill.prefs.strip_ai_coauthors, theme, id).into_any_element(),
        "git.setBranchPrefix" => commands(lang, cx, &[("git.setBranchPrefix", "編集")], theme).into_any_element(),
        "git.setBranchInstructions" => commands(lang, cx, &[("git.setBranchInstructions", "編集")], theme).into_any_element(),
        "features.toggleWorking" => toggle(cx, id, label, root.fill.prefs.show_working, theme, id).into_any_element(),
        "features.toggleSendKey" => toggle(cx, id, label, root.fill.prefs.shift_enter_sends, theme, id).into_any_element(),
        "side.toggleCarryOver" => toggle(cx, id, label, root.fill.prefs.side.carry_over, theme, id).into_any_element(),
        "composer.toggleAutoCompact" => toggle(cx, id, label, root.fill.prefs.claude_auto_compact, theme, id).into_any_element(),
        "features.toggleFinishArchive" => toggle(cx, id, label, root.fill.prefs.finish_archive.enabled, theme, id).into_any_element(),
        "finish-archive-judge" => {
            use hisyocode_core::finish_judge::Provider;
            let selected = root.fill.prefs.finish_archive.judge;
            if selected == Provider::Google {
                subtitle = localize("無料枠では送った内容が Google の製品改善に使われます").to_owned();
            }
            let choices = ui::segment_control("settings-finish-archive-judge", theme);
            choices.row(Provider::ALL.map(|provider| {
                choices.item(("finish-archive-judge", provider as u32), provider.label(), selected == provider, true)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        if provider != root.fill.prefs.finish_archive.judge {
                            root.fill.prefs.finish_archive.judge = provider;
                            root.settings.finish_archive_key.clear();
                            root.finish_archive.clear();
                            root.last_error = root.save_ui_preferences().err();
                        }
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "finish-archive-key" => {
            let field = InputField::FinishArchiveKey;
            let provider = root.fill.prefs.finish_archive.judge;
            let home = root.refresh_home();
            subtitle = if provider.has_env_key() {
                localize("環境変数 {name} を使用中").replace("{name}", provider.env_name())
            } else if provider.has_saved_key(&home) {
                localize("保存したキーを使用中").to_owned()
            } else {
                localize("キーがないため判定しません").to_owned()
            };
            div().flex().items_center().gap(SP_2)
                .child(ui::input_shell("finish-archive-key-input", root.input_target() == Some(field), true, theme)
                    .flex().items_center().w(px(128.)).h(CONTROL_H).px(SP_2)
                    .child(div().flex_1().min_w_0().child(input_field(
                        &root.text_input, field, &root.settings.finish_archive_key, localize("API キー"), cx,
                    )))
                    .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |root, _, window, cx| {
                        root.focus_plugin_settings_input(field, None);
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })))
                .child(ui::compact_button("finish-archive-key-save", localize("保存"), ui::ButtonVariant::Secondary, false, true, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        let result = provider.save_key(&home, &root.settings.finish_archive_key);
                        if result.is_ok() {
                            root.settings.finish_archive_key.clear();
                        }
                        root.last_error = result.err().map(|error| ui_label(lang, error).to_owned());
                        cx.notify();
                    })))
                .into_any_element()
        }
        "features.toggleCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.enabled, theme, id).into_any_element(),
        "features.toggleCodexCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.codex_enabled, theme, id).into_any_element(),
        "features.toggleOpenCodeCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.opencode_enabled, theme, id).into_any_element(),
        "features.toggleAntigravityCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.antigravity_enabled, theme, id).into_any_element(),
        "cache-compact-claude-ttl" => {
            let selected = root.fill.prefs.cache_compact.claude_minutes;
            let choices = ui::segment_control("settings-cache-compact-claude-ttl", theme);
            choices.row([(5, "5 分"), (60, "60 分")].map(|(minutes, label)| {
                choices
                    .item(SharedString::from(format!("cache-compact-claude-{minutes}")), localize(label), selected == minutes, true)
                    .debug_selector(move || format!("settings-cache-compact-claude-ttl-{minutes}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.fill.prefs.cache_compact.claude_minutes = minutes;
                        if let Err(error) = root.save_ui_preferences() {
                            root.last_error = Some(error);
                        }
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "cache-compact-tokens" => {
            const PRESETS: [(u64, &str, &str); 3] = [
                (100_000, "短め", "100k トークン超"),
                (200_000, "標準", "200k トークン超（推奨）"),
                (400_000, "長め", "400k トークン超"),
            ];
            let selected = root.fill.prefs.cache_compact.min_tokens;
            if !PRESETS.iter().any(|(tokens, ..)| *tokens == selected) {
                subtitle = format!("現在 {} トークン · {subtitle}", hisyocode_core::usage::format_tokens(selected));
            }
            let choices = ui::segment_control("settings-cache-compact-tokens", theme);
            choices.row(PRESETS.map(|(tokens, label, tooltip)| {
                choices
                    .item(SharedString::from(format!("cache-compact-tokens-{tokens}")), localize(label), selected == tokens, true)
                    .debug_selector(move || format!("settings-cache-compact-tokens-{tokens}"))
                    .tooltip(theme::tooltip(localize(tooltip)))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.fill.prefs.cache_compact.min_tokens = tokens;
                        if let Err(error) = root.save_ui_preferences() {
                            root.last_error = Some(error);
                        }
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "cache-compact-codex-ttl" | "cache-compact-opencode-ttl" | "cache-compact-antigravity-ttl" =>
            cache_compact_stepper(id, root.fill.prefs.cache_compact, lang, theme, cx).into_any_element(),
        "compact-threshold" => div().id("settings-compact-threshold").flex().items_center().gap_2()
            .child(chip(lang, cx, "compact-decrease", "−", theme, "features.decreaseCompactThreshold"))
            .child(div().min_w(px(36.)).text_center().child(format!("{}%", features.auto_compact_threshold)))
            .child(chip(lang, cx, "compact-increase", "＋", theme, "features.increaseCompactThreshold"))
            .into_any_element(),
        "auto-archive-after" => div().id("settings-auto-archive-after").flex().items_center().gap_2()
            .child(chip(lang, cx, "archive-after-decrease", "−", theme, "features.decreaseArchiveAfter"))
            .child(div().min_w(px(72.)).text_center().child(localize_duration(hisyocode_core::extra::archive_after_label(features.auto_archive_hours), lang)))
            .child(chip(lang, cx, "archive-after-increase", "＋", theme, "features.increaseArchiveAfter"))
            .into_any_element(),
        "provider-status" => {
            use crate::root::provider_updates::{terminal_key, UpdateProgress, UpdateRow};
            use hisyocode_core::provider_update::is_newer;
            let mut any_outdated = false;
            let updating = settings.provider_updates.values().any(UpdateRow::pending);
            let checking = settings.provider_status_loading > 0;
            let locations = settings.provider_status.iter().fold(
                Vec::new(),
                |mut locations, (_, location, _)| {
                    if !locations.contains(&location) {
                        locations.push(location);
                    }
                    locations
                },
            );
            details = details.children(locations.iter().map(|location| {
                div().flex().flex_col()
                    .when(locations.len() > 1, |group| group.child(section_label(crate::live::location_label(location), theme)))
                    .children(settings.provider_status.iter().filter(|(_, place, _)| place == *location)
                    .map(|(name, location, status)| {
                let not_installed = status.as_ref().is_some_and(|status| status.installed == Some(false));
                let accounts = status.as_ref().filter(|status| status.installed == Some(true))
                    .and_then(|_| root.render_provider_accounts(name, location, theme, cx));
                let location = location.clone();
                let location_text = crate::live::location_label(&location);
                let provider = name.to_ascii_lowercase();
                let login_provider = provider.clone();
                let login_location = location.clone();
                let logout_provider = provider.clone();
                let logout_location = location.clone();
                let key = terminal_key(name, &location);
                let logout_error_key = key.clone();
                let update = settings.provider_updates.get(&key);
                let (status_text, show_login, show_logout) = status.as_ref().map_or_else(
                    || (String::new(), false, false), provider_status_view,
                );
                let checking_row = status.is_none() || settings.provider_checking.contains(&key);
                let logging_out = settings.provider_logging_out.get(&key).copied().unwrap_or(0) > 0;
                let version = status.as_ref().and_then(|status| status.version.as_deref());
                let latest = update.and_then(|row| row.latest.as_deref())
                    .filter(|latest| version.is_some_and(|installed| is_newer(latest, installed)));
                any_outdated |= latest.is_some();
                let verb = match update.map(|row| row.progress) {
                    Some(UpdateProgress::Queued) => "待機中",
                    Some(UpdateProgress::Running) => "更新中…",
                    _ => "更新",
                };
                let update_key = key.clone();
                let terminal_id = key.clone();
                let install_url = match provider.as_str() {
                    "antigravity" => "https://antigravity.google/docs/getting-started?tab=cli",
                    "claude" => "https://code.claude.com/docs/en/setup",
                    "codex" => "https://developers.openai.com/codex/cli/",
                    "cursor" => "https://cursor.com/docs/cli/installation",
                    "devin" => "https://devin.ai/cli",
                    "grok" => "https://docs.x.ai/build/cli/getting-started",
                    "sakana" | "sakana code" => "https://github.com/SakanaAI/SakanaCode#install",
                    "opencode" => "https://opencode.ai/docs/",
                    _ => "",
                };
                let can_install = hisyocode_core::provider_login::from_name(&provider)
                    .is_some_and(|kind| hisyocode_core::provider_install::installable(kind, &location));
                let (install_location, install_provider) = (location.clone(), provider.clone());
                let version = version.map(str::to_owned);
                div().flex().flex_col().flex_shrink_0()
                    .child(setting_row(
                        div().flex().items_center().gap_1().min_w_0()
                            .children(crate::ui::provider_logo(&provider, px(14.)))
                            .child(*name),
                        "",
                        div().flex().flex_wrap().justify_end().items_center().gap_2()
                            .when(checking_row, |row| row.child(setting_value("確認中…", theme)))
                            .when(!status_text.is_empty(), |row| row.child(
                                setting_value(status_text, theme).id(SharedString::from(format!("provider-status-{key}")))
                                    .when_some(version, |status, version| status.tooltip(theme::tooltip(version)))
                            ))
                            .when(not_installed && (can_install || !install_url.is_empty()), |row| row.child({
                                let (location, provider) = (install_location, install_provider);
                                ui::compact_button(SharedString::from(format!("provider-install-{key}")), ui_label(lang, "インストール"),
                                    ButtonVariant::Secondary, false, true, theme)
                                    .when(!can_install, |button| button.tooltip(theme::tooltip("公式のインストール手順を開く")))
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        if can_install {
                                            root.last_error = root.install_provider_at(&provider, location.clone(), cx).err();
                                            cx.notify();
                                        } else {
                                            cx.open_url(install_url);
                                        }
                                    }))
                            }))
                            .when_some(latest, |row, latest| row.child(
                                div().id(SharedString::from(format!("provider-latest-{key}"))).text_color(rgb(theme.warn))
                                    .tooltip(theme::tooltip(latest.to_owned())).child(ui_label(lang, "更新あり")),
                            ))
                            .when(latest.is_some() || update.is_some_and(UpdateRow::pending), |row| row.child(
                                control_button(update_key.clone(), ui_label(lang, verb), false, theme)
                                    .when(!updating && !checking, |button| button.on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.update_providers(Some(&update_key), cx);
                                    }))),
                            ))
                            .when(update.is_some_and(|row| row.has_terminal), |row| row.child(
                                control_button(format!("{terminal_id}-output"), ui_label(lang, "出力を見る"), false, theme)
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.show_update_terminal(&terminal_id);
                                        cx.notify();
                                    })),
                            ))
                            .when(show_login, |row| row.child(
                                control_button(format!("provider-login-{provider}-{location_text}"), ui_label(lang, "ログイン"), false, theme)
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.last_error = root.login_provider_at(&login_provider, login_location.clone(), cx).err();
                                        cx.notify();
                                    })),
                            ))
                            .when(show_logout, |row| row.child(
                                control_button(format!("provider-logout-{provider}-{location_text}"), ui_label(lang, if logging_out { "ログアウト中…" } else { "ログアウト" }), false, theme)
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    if let Err(error) = root.logout_provider_at(&logout_provider, logout_location.clone(), cx) {
                                        root.settings.provider_logout_errors.insert(logout_error_key.clone(), error);
                                    }
                                        cx.notify();
                                    })),
                            )),
                        theme,
                    ))
                    .children(accounts)
                    .when_some(update.and_then(|row| row.error.as_deref()), |row, error| {
                        row.child(div().pb_2().text_color(rgb(theme.danger)).child(error.to_owned()))
                    })
                    .when_some(settings.provider_logout_errors.get(&key), |row, error| {
                        row.child(div().pb_2().text_color(rgb(theme.danger)).child(format_error(lang, error)))
                    })
            }))}));
            div()
                .flex()
                .gap_2()
                .when(any_outdated || updating, |row| {
                    row.child(
                        control_button(
                            "provider-update-all",
                            ui_label(lang, "まとめて更新"),
                            any_outdated && !updating && !checking,
                            theme,
                        )
                        .when(
                            any_outdated && !updating && !checking,
                            |button| {
                                button.on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                                    root.update_providers(None, cx);
                                }))
                            },
                        ),
                    )
                })
                .child(
                    control_button(
                        "provider-status-refresh",
                        ui_label(lang, if checking { "確認中…" } else { "再確認" }),
                        false,
                        theme,
                    )
                    .when(!updating, |button| {
                        button.on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                            root.refresh_provider_status(cx)
                        }))
                    }),
                )
                .when_some(settings.provider_update_batch.as_ref(), |row, batch| {
                    row.child(
                        div()
                            .id("provider-update-summary")
                            .text_color(rgb(theme.fg[1]))
                            .child(batch.label()),
                    )
                })
                .into_any_element()
        }
        "provider-versions" => div()
            .id("provider-versions-detail")
            .tooltip(theme::tooltip(root.last_probes.clone().unwrap_or_default()))
            .child(ui::icon(Icon::Info, SP_4, theme.fg[1]))
            .into_any_element(),
        "project-providers" => {
            let project = root.current_project();
            details = details.children(divided_rows(
                root.provider_ids().into_iter().map(|id| {
                    let on = root.providers.is_enabled(&project, &id);
                    let label = crate::live::provider_label(&id).to_owned();
                    let count = root
                        .list
                        .sessions
                        .iter()
                        .filter(|session| {
                            session.agent.runtime_name() == id
                                && session.cwd.as_deref() == root.settings_cwd()
                        })
                        .count();
                    setting_row(
                        div()
                            .flex()
                            .items_center()
                            .gap(SP_1)
                            .children(ui::provider_logo(&id, SP_3 + SP_HALF))
                            .child(label.clone()),
                        "",
                        div()
                            .flex()
                            .items_center()
                            .gap(SP_2)
                            .when(count > 0, |row| {
                                row.child(hint(format!("{count} 件"), theme))
                            })
                            .child(
                                toggle_switch(format!("provider-toggle-{id}"), &label, on, theme)
                                    .on_click(cx.listener(
                                        move |root, _: &gpui::ClickEvent, _, cx| {
                                            root.toggle_provider(&id);
                                            cx.notify();
                                        },
                                    )),
                            ),
                        theme,
                    )
                }),
                theme,
            ));
            div().into_any_element()
        }
        "provider-defaults" => {
            details = details.children(settings_catalog::PROVIDERS.into_iter().map(|provider| {
                let group_id = format!("defaults-{provider}");
                let group = collapsible_group(&group_id, settings_catalog::provider_label(provider).to_owned(), settings, theme, cx);
                group.when(settings.expanded_groups.contains(&group_id), |group| {
                    group.children(settings_catalog::provider_fields(row, provider, &frame.defaults, &root.models,
                        frame.accounts.get(provider).map(Vec::as_slice).unwrap_or_default()).into_iter().map(|field| {
                        let controls = div().flex().flex_wrap().justify_end().gap_1().children(field.choices.into_iter().map(|choice| {
                            let id = field.id.trim_start_matches("provider-defaults.").to_owned();
                            let selected = field.value.as_str() == Some(&choice.value);
                            control_button(format!("{}-{}", field.id, choice.value), ui_label_str(lang, &choice.label).into_owned(), selected, theme)
                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    let home = hisyocode_core::sys::home_dir();
                                    let models = root.models.clone();
                                    let id = id.clone();
                                    let value = choice.value.clone();
                                    root.last_error = root.save_state_file("preferences.provider-default.save", move || {
                                        settings_catalog::update(|| settings_catalog::set_provider_default(&home, &models, &id, &value))
                                    }).err();
                                    root.refresh_frame(cx);
                                    cx.notify();
                                }))
                        }));
                        setting_row(div().child(ui_label_str(lang, &field.name).into_owned()), &field.description, controls, theme)
                    }))
                })
            }));
            div().into_any_element()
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
                setting_row(label, &price, value_button(lang, cx, "models.clearPrice", "独自価格を削除", id, theme), theme)
            }));
            commands(lang, cx, &[("models.setPrice", "価格を編集")], theme).into_any_element()
        }
        "voice-input" => {
            let size = root.voice_size();
            let installed = root.voice_model_installed(size);
            let sizes = ui::segment_control("settings-voice-model", theme);
            let languages = ui::segment_control("settings-voice-language", theme);
            let language = root.fill.prefs.voice.language.clone();
            let download_label = match root.voice_downloading() {
                Some((_, percent)) if lang == UiLanguage::En => format!("Downloading {percent}%"),
                Some((_, percent)) => format!("取得中 {percent}%"),
                None => ui_label(lang, "モデルを取得").to_owned(),
            };
            div().flex().flex_wrap().justify_end().items_center().gap_2()
                .child(sizes.row(hisyocode_voice::Size::ALL.map(|option| {
                    sizes.item(option.id(), option.id(), option == size, true)
                        .debug_selector(move || format!("settings-voice-model-{}", option.id()))
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_voice_model(option).err();
                            cx.notify();
                        }))
                })))
                .child(languages.row([("ja", "日本語"), ("en", "English"), ("", "自動")].map(|(code, label)| {
                    languages.item(SharedString::from(format!("voice-language-{code}")), if code.is_empty() { ui_label(lang, "自動") } else { label }, language == code, true)
                        .debug_selector(move || format!("settings-voice-language-{code}"))
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_voice_language(code).err();
                            cx.notify();
                        }))
                })))
                .when(!installed, |row| row.child(crate::root::command_button(cx, "voice.download", &download_label, theme)))
                .child(crate::root::command_button(cx, "voice.vocabulary", ui_label(lang, "語彙を編集"), theme))
                .child(div().flex().items_center().gap(SP_2)
                    .child(div().id("voice-auto-send-label").child(ui_label(lang, "音声会話で自動送信"))
                        .tooltip(crate::theme::tooltip(ui_label(lang, "一部の進捗確認だけを自動で送る"))))
                    .child(toggle(cx, "voice-conversation-auto-send", ui_label(lang, "音声会話で自動送信"),
                        root.fill.prefs.voice.conversation_auto_send, theme, "voice.conversationAutoSend")))
                .into_any_element()
        }
        "project-default-permission" => {
            let selected = root.settings_project_path().as_deref()
                .and_then(|cwd| hisyocode_core::project_meta::get(&frame.projects, cwd))
                .and_then(|meta| meta.default_permission.as_ref());
            let choices = ui::segment_control("settings-project-permission", theme);
            choices.row(std::iter::once(None).chain(
                hisyocode_core::mode_filter::declared_for("codex").unwrap_or_default().into_iter().map(Some),
            ).map(|mode| {
                let label = mode.as_ref().map_or("全体の既定", |mode| crate::composer::permission_label(None, mode));
                choices.item(label, ui_label(lang, label), selected == mode.as_ref(), true)
                    .debug_selector(move || format!("settings-project-permission-{label}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.set_project_default_permission(mode.clone()).err();
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "default-permission" => {
            let selected = frame.default_permission.as_ref().unwrap_or(&PermissionMode::Supervised);
            let choices = ui::segment_control("settings-permission", theme);
            choices
                .row(hisyocode_core::mode_filter::ALL.into_iter().map(|mode| {
                    let label = crate::composer::permission_label(None, &mode);
                    choices
                        .item(label, ui_label(lang, label), *selected == mode, true)
                        .debug_selector(move || format!("settings-permission-{label}"))
                        .tooltip(theme::tooltip(ui_label(lang, crate::composer::permission_description(None, &mode))))
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_default_permission(mode.clone()).err();
                            cx.notify();
                        }))
                }))
                .into_any_element()
        }
        "keys.list" => {
            return div()
                .id(id)
                .debug_selector(|| "settings-row-keys.list".into())
                .flex()
                .flex_col()
                .children({
                    let mut groups: Vec<_> = data.key_groups.iter().collect();
                    groups.sort_by_key(|(category, _)| **category == "その他");
                    groups
                }.into_iter().map(|(category, bindings)| {
                    div()
                        .flex()
                        .flex_col()
                        .child(section_label(*category, theme))
                        .children(bindings.iter().enumerate().map(|(index, binding)| {
                            let id = format!("settings-key-{category}-{index}");
                            let keys = binding.keys.clone();
                            let command = binding.command.clone();
                            let when = binding.when.clone();
                            let can_unassign = command.is_some() && !keys.is_empty();
                            let actions =
                                [("keys.bind", "変更"), ("keys.unassign", "割り当てを外す")]
                                    .into_iter()
                                    .filter(move |(action, _)| {
                                        *action == "keys.bind" || can_unassign
                                    })
                                    .map(|(action, label)| {
                                        let keys = keys.clone();
                                        let command = command.clone();
                                        ui::menu_row(action, None, label, false, true, theme)
                                            .debug_selector(move || action.into())
                                            .on_click(cx.listener(
                                                move |root, _: &gpui::ClickEvent, _, cx| {
                                                    root.settings.menu = None;
                                                    if action == "keys.unassign" {
                                                        root.last_error = root
                                                            .command_with_value(action, &keys)
                                                            .err();
                                                        root.refresh_frame(cx);
                                                    } else {
                                                        root.edit_settings_key(action);
                                                        if let Some(command) = &command {
                                                            root.settings.key_edit = Some((
                                                                keys.clone(),
                                                                command.clone(),
                                                            ));
                                                            root.palette.argument = Some((
                                                                "keys.replace",
                                                                "新しいキーを入力",
                                                            ));
                                                        } else {
                                                            root.palette
                                                                .edit_query(format!("{keys} "));
                                                        }
                                                    }
                                                    cx.notify();
                                                },
                                            ))
                                            .into_any_element()
                                    })
                                    .collect();
                            setting_row(
                                binding.label.clone(),
                                "",
                                div().flex().items_center().gap_1()
                                    .when(command.is_some() && !keys.is_empty(), |controls| {
                                        let command = command.clone().unwrap_or_default();
                                        let keys = keys.clone();
                                        let selected_when = when.clone();
                                        let choices = [
                                            (None, "いつでも"), (Some("list"), "一覧"),
                                            (Some("composer"), "入力欄"), (Some("palette"), "パレット"),
                                            (Some("settings"), "設定"), (Some("find"), "検索"),
                                            (Some("terminal"), "端末"),
                                        ];
                                        let rows = choices.into_iter().enumerate().map(|(index, (value, label))| {
                                            let selected = value.map(str::to_owned) == selected_when;
                                            let keys = keys.clone();
                                            let command = command.clone();
                                            let value = value.map(str::to_owned);
                                            ui::menu_row(("binding-when", index), None, label, selected, true, theme)
                                                .debug_selector(move || format!("binding-when-{label}"))
                                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                                    root.last_error = crate::keys::set_binding_when(&hisyocode_core::sys::home_dir(), &keys, &command, value.clone()).err();
                                                    root.settings.menu = None;
                                                    root.settings.data_generation += 1;
                                                    root.refresh_frame(cx);
                                                    cx.notify();
                                                })).into_any_element()
                                        }).collect();
                                        controls.child(settings_menu(
                                            &format!("{id}-when"), "適用条件",
                                            div().flex().items_center().gap_1()
                                                .text_size(theme::TEXT_SM)
                                                .text_color(rgb(theme.fg[1]))
                                                .child(when.as_deref().map(crate::keys::when_label).unwrap_or("いつでも"))
                                                .child(ui::icon(ui::Icon::ChevronDown, px(12.), theme.fg[1])),
                                            rows, settings, theme, cx,
                                        ))
                                    })
                                    .child(settings_menu(
                                        &id, &binding.shortcut,
                                        ui::kbd_badge(binding.shortcut.clone(), theme),
                                        actions, settings, theme, cx,
                                    )),
                                theme,
                            )
                            .when(index + 1 < bindings.len(), |row| {
                                row.border_b_1().border_color(rgb(theme.line))
                            })
                        }))
                }))
                .into_any_element()
        }
        "keys.reset" => {
            return div()
                .id(id)
                .mt(SP_8)
                .flex()
                .justify_end()
                .child(chip(
                    lang,
                    cx,
                    "settings-key-reset",
                    "すべて初期値に戻す",
                    theme,
                    "keys.reset",
                ))
                .into_any_element()
        }
        "connection-autostart" => toggle(
            cx,
            "settings-connection-autostart",
            label,
            settings.connection_enabled(),
            theme,
            "settings.toggleAutostart",
        )
        .into_any_element(),
        "server" => div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                setting_value(
                    if settings.switching() {
                        ui_label(lang, "切り替え中")
                    } else if settings.is_running() {
                        ui_label(lang, "待ち受け中")
                    } else {
                        ui_label(lang, "停止中")
                    },
                    theme,
                )
                .id("settings-server-status")
                .when_some(settings.addr.clone(), |status, addr| {
                    status.tooltip(theme::tooltip(addr))
                }),
            )
            .child(toggle(
                cx,
                "settings-server-toggle",
                label,
                settings.server_toggle_on(),
                theme,
                if settings.server_toggle_on() {
                    "settings.stop"
                } else {
                    "settings.start"
                },
            ))
            .into_any_element(),
        "listen-scope" => div().flex().items_center().gap_2()
            .child(toggle(cx, "settings-lan", label, settings.lan, theme, "settings.toggleLan"))
            .into_any_element(),
        "listen-address" => div().flex().flex_col().items_end().gap_1()
            .child(lan_ip_row(settings, theme, cx))
            .into_any_element(),
        "phone-apns" => {
            let configured = hisyocode_server::phone_push::configured(&hisyocode_core::sys::home_dir());
            div().flex().gap_1()
                .child(control_button("phone-apns-import", ui_label(lang, "APNs 設定を開く"), false, theme)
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
                                Ok(Err(_)) => Some("APNs 設定を開けません".into()),
                                _ => return,
                            };
                            let _ = this.update(cx, |root, cx| { root.last_error = result; cx.notify(); });
                        }).detach();
                    })))
                .when(configured, |row| row.child(control_button("phone-apns-disable", ui_label(lang, "解除"), false, theme)
                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = hisyocode_server::phone_push::disable(&hisyocode_core::sys::home_dir()).err();
                        cx.notify();
                    }))))
                .into_any_element()
        }
        "link-url" => {
            let can_issue = settings.is_running() && settings.lan;
            let url = settings.link_url.clone();
            let mut actions =
                vec![
                    ui::menu_row("remote.link", None, ui_label(lang, "URL を入力"), false, true, theme)
                        .debug_selector(|| "remote.link".into())
                        .on_click(cx.listener(|root, _: &gpui::ClickEvent, window, cx| {
                            root.settings.menu = None;
                            root.activate_from_button("remote.link", window, cx);
                        }))
                        .into_any_element(),
                ];
            actions.push(
                ui::menu_row("remote.sshCandidates", None, ui_label(lang, "SSH 設定から候補を見る"), false, true, theme)
                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        root.settings.menu = None;
                        root.discover_ssh_hosts(None, cx);
                    }))
                    .into_any_element(),
            );
            if settings.is_running() {
                actions.push(
                    ui::menu_row("remote.sshLink", None, ui_label(lang, "SSH 用の接続 URL を出す"), false, true, theme)
                        .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                            root.settings.menu = None;
                            root.settings.error = root.settings.issue_ssh_link_url().err();
                            cx.notify();
                        }))
                        .into_any_element(),
                );
            }
            if settings.lan {
                actions.push(
                    ui::menu_row(
                        "settings-link-url",
                        None,
                        if can_issue {
                            ui_label(lang, "接続用 URL を出す")
                        } else {
                            ui_label(lang, "接続サーバーを起動")
                        },
                        false,
                        true,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.settings.menu = None;
                        let result = if can_issue {
                            root.dispatch("settings.link")
                        } else {
                            root.dispatch("settings.start")
                        };
                        root.settings.error = result.err();
                        cx.notify();
                    }))
                    .into_any_element(),
                );
            } else {
                actions.push(
                    ui::menu_row(
                        "settings-lan-start",
                        None,
                        ui_label(lang, "ほかの端末からの接続を有効にして起動"),
                        false,
                        true,
                        theme,
                    )
                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        root.settings.menu = None;
                        let result = root
                            .dispatch("settings.toggleLan")
                            .and_then(|_| root.dispatch("settings.start"));
                        root.settings.error = result.err();
                        cx.notify();
                    }))
                    .into_any_element(),
                );
            }
            let controls = div()
                .flex()
                .min_w_0()
                .items_center()
                .justify_end()
                .gap(SP_2)
                .when_some(url, |row, url| {
                    row.child(
                        control_button("settings-link-url-copy", ui_label(lang, "URL をコピー"), false, theme)
                            .tooltip(theme::tooltip(url.clone()))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                            }),
                    )
                })
                .child(settings_menu(
                    "settings-peer-menu",
                    ui_label(lang, "他の PC をつなぐ"),
                    div().child(ui_label(lang, "つなぐ")),
                    actions,
                    settings,
                    theme,
                    cx,
                ));
            div().flex().flex_col().min_w_0()
                .child(controls)
                .children(root.render_ssh_candidates(None, cx))
                .into_any_element()
        }
        "linked-pcs" => {
            return div()
                .id(id)
                .debug_selector(|| "settings-row-linked-pcs".into())
                .flex()
                .flex_col()
                .child(section_label(label, theme))
                .children(root.remotes.iter().map(|remote| {
                    let id = remote.remote.id.clone();
                    let connection = remote.connection_summary(lang);
                    let state = match (&remote.app_version, remote.is_updating()) {
                        (_, true) => format!("{connection} · {}", ui_label(lang, "更新中")),
                        (Some((version, _)), false) => format!("{connection} · {version}"),
                        (None, false) => connection,
                    };
                    let update = remote.outdated() && !remote.is_updating();
                    let update_id = id.clone();
                    let heading = setting_row(
                        remote.remote.name.clone(),
                        &state,
                        div().flex().items_center().gap(SP_2)
                            .when(update, |row| row.child(
                                control_button(format!("remote-update-{update_id}"), ui_label(lang, "更新"), false, theme)
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.update_remote(update_id.clone(), cx);
                                    })),
                            ))
                            .child(control_button(format!("remote-unlink-{id}"), ui_label(lang, "外す"), false, theme)
                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    root.last_error = root.unlink_remote(id.clone()).err();
                                    cx.notify();
                                }))),
                        theme,
                    );
                    div().flex().flex_col().min_w_0()
                        .child(heading)
                        .child(root.render_remote_route_settings(remote, cx))
                        .children(root.render_ssh_candidates(Some(&remote.remote.id), cx))
                }))
                .children(data.links.iter().map(|link| {
                    let id = link.id.clone();
                    setting_row(
                        link.name.clone(),
                        "この PC への接続",
                        control_button(format!("linked-pc-revoke-{id}"), ui_label(lang, "外す"), false, theme)
                            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                root.last_error = root.settings.revoke_link(&id).err();
                                root.refresh_frame(cx);
                                cx.notify();
                            })),
                        theme,
                    )
                }))
                .into_any_element()
        }
        "login-startup" => {
            let service = root.last_service.as_ref().unwrap_or(&data.service);
            div().flex().items_center().gap_2()
                .child(setting_value(service.label().trim_start_matches("常駐: ").to_owned(), theme))
                .child(toggle(cx, "settings-login-startup", label, service.registered, theme,
                    if service.registered { "service.remove" } else { "service.install" }))
                .into_any_element()
        }
        "history" => {
            if let Some(dropped) = root.last_prune {
                details = details.child(hint(format!("{dropped} 件の古い記録を削除しました"), theme));
            }
            div().flex().items_center().gap_2()
                .children(data.measured.as_ref().map(|data| setting_value(format!("{} 件", data.history_files), theme)))
                .child(chip(lang, cx, "storage-prune", "古い記録を消す", theme, "storage.prune"))
                .into_any_element()
        }
        "thread.export" => {
            if let Some(path) = &root.last_thread_export {
                let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
                details = details.child(
                    crate::theme::single_line(name.into_owned())
                        .id("settings-thread-export-location").text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .tooltip(crate::theme::tooltip(path.display().to_string())),
                );
            }
            let enabled = root.can_export_thread();
            div().flex().gap(SP_2).children([
                ("settings-export-thread", ui_label(lang, "書き出す"), "thread.export"),
                ("settings-export-messages", ui_label(lang, "発言だけ"), "thread.exportMessages"),
            ].map(|(id, label, command)| {
                ui::compact_button(id, label, ButtonVariant::Secondary, false, enabled, theme)
                    .debug_selector(move || id.into())
                    .when(enabled, |button| button.on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.dispatch(command).err();
                        cx.notify();
                    })))
            })).into_any_element()
        }
        "usage" => div()
            .flex()
            .items_center()
            .gap(SP_2)
            .when(!data.usage_summary.is_empty(), |row| {
                row.child(
                    setting_value(data.usage_summary.clone(), theme)
                        .debug_selector(|| "settings-usage-summary".into()),
                )
            })
            .child(chip(lang, cx, "usage.open", "開く", theme, "usage.open"))
            .into_any_element(),
        "version" => div()
            .flex()
            .items_center()
            .gap(SP_2)
            .child(setting_value(env!("CARGO_PKG_VERSION"), theme))
            .child(root.app_update_buttons(theme, cx))
            .into_any_element(),
        "update-channel" => {
            use hisyocode_core::release_update::{Channel, Prefs};
            let current = root.app_update_prefs();
            let choices = ui::segment_control("settings-update-channel", theme);
            choices
                .row([(Channel::Stable, "安定版"), (Channel::Beta, "先行版")].map(|(channel, label)| {
                    choices
                        .item(label, ui_label(lang, label), current.channel == channel, true)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_app_update_prefs(Prefs { channel, ..current }).err();
                            cx.notify();
                        }))
                }))
                .into_any_element()
        }
        "update-apply" => {
            use hisyocode_core::release_update::{Apply, Prefs};
            let current = root.app_update_prefs();
            let choices = ui::segment_control("settings-update-apply", theme);
            choices
                .row([(Apply::Notify, "確認して入れる"), (Apply::Auto, "自動で入れる")].map(|(apply, label)| {
                    choices
                        .item(label, ui_label(lang, label), current.apply == apply, true)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_app_update_prefs(Prefs { apply, ..current }).err();
                            cx.notify();
                        }))
                }))
                .into_any_element()
        }
        "log-path" => {
            let path = hisyocode_core::dlog::dir();
            let name = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned();
            div()
                .flex()
                .items_center()
                .gap(SP_2)
                .child(
                    setting_value(name, theme)
                        .id("settings-log-path-tooltip")
                        .tooltip(theme::tooltip(path.display().to_string())),
                )
                .child(
                    control_button("settings-open-logs", ui_label(lang, "開く"), false, theme).on_click(
                        cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = hisyocode_core::sys::open_path(&path).err();
                            cx.notify();
                        }),
                    ),
                )
                .into_any_element()
        }
        "diagnostics.export" => {
            if let Some(path) = &root.last_export {
                details = details.child(hint(
                    path.file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned(),
                    theme,
                ));
            }
            chip(lang, cx, "settings-export", ui_label(lang, "書き出す"), theme, "diagnostics.export").into_any_element()
        }
        "project.identity" => {
            let meta = root.settings_cwd().and_then(|cwd| hisyocode_core::project_meta::get(&frame.projects, cwd));
            let pin = if meta.is_some_and(|meta| meta.pin) { ("project.unpin", settings_catalog::project_pin(true)) } else { ("project.pin", settings_catalog::project_pin(false)) };
            let archive = if meta.is_some_and(|meta| meta.archived) { ("project.unarchive", settings_catalog::project_archive(true)) } else { ("project.archive", settings_catalog::project_archive(false)) };
            commands(lang, cx, &[("project.setName", settings_catalog::PROJECT_NAME), ("project.setIcon", settings_catalog::PROJECT_ICON), pin, archive], theme).into_any_element()
        }
        "repository" => {
            if root.settings_project_path() == data.project_cwd {
                details = details.children(data.repositories.iter().enumerate().map(
                    |(index, repository)| {
                        let path = repository.path.display().to_string();
                        let name = repository
                            .path
                            .file_name()
                            .unwrap_or(repository.path.as_os_str())
                            .to_string_lossy()
                            .into_owned();
                        let actions = [
                            ("project.removeRepo", "外す"),
                            ("project.addExclude", ui_label(lang, "除外")),
                        ]
                        .map(|(command, label)| {
                            let path = path.clone();
                            ui::menu_row(command, None, ui_label(lang, label), false, true, theme)
                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    root.settings.menu = None;
                                    root.last_error = root.command_with_value(command, &path).err();
                                    root.refresh_frame(cx);
                                    cx.notify();
                                }))
                                .into_any_element()
                        })
                        .into_iter()
                        .collect();
                        setting_row(
                            div()
                                .id(SharedString::from(format!("repository-{index}")))
                                .tooltip(theme::tooltip(path))
                                .child(name),
                            if repository.excluded { ui_label(lang, "除外") } else { "" },
                            settings_menu(
                                &format!("repository-menu-{index}"),
                                "リポジトリの操作",
                                ui::icon(Icon::Ellipsis, SP_4, theme.fg[1]),
                                actions,
                                settings,
                                theme,
                                cx,
                            ),
                            theme,
                        )
                    },
                ));
            }
            let actions = [
                ("repo.clone", "リポジトリを複製"),
                ("repo.init", "リポジトリを新規作成"),
                ("repo.publish", ui_label(lang, "リモートへ公開")),
                ("git.login", "Git ホストへログイン"),
            ]
            .map(|(command, label)| {
                ui::menu_row(command, None, ui_label(lang, label), false, true, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                        root.settings.menu = None;
                        root.activate_from_button(command, window, cx);
                    }))
                    .into_any_element()
            })
            .into_iter()
            .collect();
            div()
                .flex()
                .items_center()
                .gap(SP_2)
                .child(crate::root::command_button(
                    cx,
                    "project.addRepo",
                    ui_label(lang, "追加"),
                    theme,
                ))
                .child(settings_menu(
                    "repository-menu",
                    "リポジトリのその他の操作",
                    ui::icon(Icon::Ellipsis, SP_4, theme.fg[1]),
                    actions,
                    settings,
                    theme,
                    cx,
                ))
                .into_any_element()
        }
        "diff-comments" => {
            details = details.children(frame.comments.iter().map(|comment| {
                setting_row(format!("{}:{}", comment.file, comment.line), &comment.body,
                    value_button(lang, cx, "diff.deleteComment", "消す", comment.id.clone(), theme), theme)
            }));
            div().into_any_element()
        }
        "project-actions" => {
            if data.project_cwd.is_some() && root.settings_project_path() == data.project_cwd {
                details =
                    details
                        .child(setting_row(
                            ui_label(lang, "このフォルダで定期実行とイベントからの自動実行を許可"),
                            "",
                            toggle_switch(
                                "settings-action-permission",
                                ui_label(lang, "このフォルダで定期実行とイベントからの自動実行を許可"),
                                data.actions_allowed,
                                theme,
                            )
                            .on_click(cx.listener(
                                |root, _: &gpui::ClickEvent, _, cx| {
                                    root.last_error = if root.frame_data().settings.actions_allowed
                                    {
                                        root.revoke_project_actions()
                                    } else {
                                        root.allow_project_actions()
                                    }
                                    .err();
                                    cx.notify();
                                },
                            )),
                            theme,
                        ))
                        .children(data.project_actions.iter().enumerate().map(
                            |(index, action)| {
                                let actions = [
                                    ("action.run", ui_label(lang, "実行")),
                                    ("action.start", ui_label(lang, "起動")),
                                    ("action.setWhen", ui_label(lang, "実行タイミングを変更")),
                                    ("action.remove", "削除"),
                                ]
                                .map(|(command, label)| {
                                    let id = action.id.clone();
                                    ui::menu_row(command, None, ui_label(lang, label), false, true, theme)
                                        .on_click(cx.listener(
                                            move |root, _: &gpui::ClickEvent, window, cx| {
                                                root.settings.menu = None;
                                                root.activate_from_button(command, window, cx);
                                                root.palette.edit_query(id.clone());
                                            },
                                        ))
                                        .into_any_element()
                                })
                                .into_iter()
                                .collect();
                                setting_row(
                                    action.label.clone(),
                                    match action.when.as_deref() { Some("settle") => "完了時に実行", Some("terminal") => "端末を開いたときに実行", Some("worktree") => "worktree 作成時に実行", _ => "" },
                                    settings_menu(
                                        &format!("project-action-{index}"),
                                        "アクションの操作",
                                        ui::icon(Icon::Ellipsis, SP_4, theme.fg[1]),
                                        actions,
                                        settings,
                                        theme,
                                        cx,
                                    ),
                                    theme,
                                )
                            },
                        ));
            }
            commands(lang, cx, &[("action.add", "追加")], theme).into_any_element()
        }
        "worktree-include" => {
            if data.project_cwd.is_some() {
                details = details.children(data.worktree_includes.iter().cloned().map(|pattern| {
                    setting_row(pattern.clone(), "", value_button(lang, cx, "worktree.removeInclude", "削除", pattern, theme), theme)
                }));
                if data.worktree_include_exists {
                    commands(lang, cx, &[("worktree.addInclude", "追加"), ("worktree.openInclude", "ファイルを開く")], theme).into_any_element()
                } else {
                    commands(lang, cx, &[("worktree.addInclude", "追加")], theme).into_any_element()
                }
            } else { div().into_any_element() }
        }
        "running-servers" => {
            details = details.children(root.running_server_ids().into_iter().map(|id| {
                setting_row(id.clone(), "", value_button(lang, cx, "action.stop", "停止", id, theme), theme)
            }));
            div().into_any_element()
        }
        "provider-config" => commands(lang, cx, &[
            ("instructions.edit", "指示ファイルを編集"), ("hooks.edit", "フックを編集"),
        ], theme).into_any_element(),
        "deepseek-harness" => {
            details = details.child(deepseek_settings(root, cx, theme));
            div().into_any_element()
        }
        "automation" => commands(lang, cx, &[("automation.open", "自動化を管理")], theme).into_any_element(),
        "schedule" => commands(lang, cx, &[("schedule.open", "定期実行を管理")], theme).into_any_element(),
        "issues" => {
            if let Some(issues) = root.project_issues() {
                details = details.child(hint(issues.to_owned(), theme));
            }
            commands(lang, cx, &[("issue.list", "一覧を取得"), ("issue.create", "作成")], theme).into_any_element()
        }
        "settings.resetProject" => commands(lang, cx, &[("settings.resetProject", "全体設定に戻す")], theme).into_any_element(),
        command => {
            let key = row.layered().unwrap_or_else(|| unreachable!("unknown setting {command}"));
            let on = if let Some(flag) = frame.resolved.as_ref().and_then(|resolved| resolved.get(key)) {
                subtitle = settings_catalog::layer_description(description, flag);
                if lang == UiLanguage::En {
                    subtitle = subtitle.replace(settings_catalog::PROJECT_ONLY, ui_label(lang, settings_catalog::PROJECT_ONLY));
                }
                flag.value
            } else {
                hisyocode_core::settings_layers::LayerPatch::from(features).get(key).unwrap()
            };
            toggle(cx, command, label, on, theme, command).into_any_element()
        }
    };
    let caption = div().when(id != "provider-status", |title| title.child(label));
    #[cfg(test)]
    let caption = crate::theme::hover_test::measure_label(caption, label.into());
    let label = caption.when_some(
        (id == "listen-scope")
            .then(|| connection_error(settings, id))
            .flatten(),
        |label, error| {
            label.child(ui::surface_motion(
                "connection-error",
                hint(format_error(lang, &error), theme).text_color(rgb(theme.danger)),
                theme::MOTION_FAST,
                Pixels::ZERO,
            ))
        },
    );
    let row = setting_row(label, &subtitle, control, theme);
    div()
        .id(id)
        .debug_selector(move || format!("settings-row-{id}"))
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .child(row)
        .child(details)
        .into_any_element()
}

fn localize_duration(value: String, lang: UiLanguage) -> String {
    if lang == UiLanguage::Ja { return value; }
    value.replace(" 日", " days").replace(" 時間", " hours").replace(" 分", " minutes")
}

fn commands(lang: UiLanguage, cx: &mut Context<RootView>, entries: &[(&'static str, &'static str)], theme: Theme) -> gpui::Div {
    div().flex().flex_wrap().justify_end().gap_1()
        .children(entries.iter().map(|&(id, label)| crate::root::command_button(cx, id, ui_label(lang, label), theme)))
}

fn value_button(lang: UiLanguage, cx: &mut Context<RootView>, command: &'static str, label: &'static str, value: String, theme: Theme) -> impl IntoElement {
    control_button(format!("{command}-{value}"), ui_label(lang, label), false, theme)
        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
            root.last_error = root.command_with_value(command, &value).err();
            root.refresh_frame(cx);
            cx.notify();
        }))
}

pub(crate) fn settings_menu(
    id: &str,
    tooltip: &str,
    label: impl IntoElement,
    rows: Vec<gpui::AnyElement>,
    settings: &Settings,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> impl IntoElement {
    let id = id.to_owned();
    let open = settings.menu.as_deref() == Some(id.as_str());
    let selector = id.clone();
    let error_details = id == "settings-error-details";
    let labelled = matches!(id.as_str(), "settings-peer-menu" | "mcp-app-menu") || id.starts_with("remote-route-add-");
    ui::button_shell(
        SharedString::from(id.clone()),
        if labelled { ButtonVariant::Secondary } else { ButtonVariant::Ghost },
        open,
        true,
        theme,
    )
    .when(!labelled, |button| button.h(CONTROL_SM_H).px(if error_details { SP_2 } else { SP_1 }))
    .debug_selector(move || selector.clone())
    .relative()
    .child(label)
    .tooltip(theme::tooltip(tooltip.to_owned()))
    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
        root.settings.menu = if root.settings.menu.as_ref() == Some(&id) {
            None
        } else {
            Some(id.clone())
        };
        cx.notify();
    }))
    .when(open, |trigger| {
        trigger.child(ui::trigger_popover(
            gpui::Corner::TopRight,
            ui::popover_surface(theme)
                .id("settings-menu")
                .w(if error_details {
                    theme::MENU_W_MAX
                } else {
                    theme::MENU_W_MIN
                })
                .p(SP_1)
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .on_mouse_down_out(cx.listener(|root, _: &gpui::MouseDownEvent, _, cx| {
                    root.settings.menu = None;
                    cx.notify();
                }))
                .children(rows),
            None,
        ))
    })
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
        crate::ui::button_shell(
            gpui::SharedString::from(id.clone()),
            crate::ui::ButtonVariant::Ghost,
            false,
            true,
            theme,
        )
        .child(crate::ui::animated_disclosure_icon(
            expanded,
            px(14.),
            theme.fg[1],
        ))
        .child(title.to_owned())
        .debug_selector(move || selector.clone())
        .w_full()
        .justify_start()
        .my_1()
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
    ui::input_shell(SharedString::from(selector.clone()), active, true, theme)
        .debug_selector(move || selector.clone())
        .h(CONTROL_H)
        .px(SP_2)
        .flex()
        .items_center()
        .child(settings_filter_field(&root.text_input, &id, query, cx))
        .when(!query.is_empty(), |filter| filter.child(
            crate::ui::icon_close_button(SharedString::from(format!("{id}-filter-clear")), "検索をクリア", theme)
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                    let had_query = root.settings.group_filters.get(&id).is_some_and(|query| !query.is_empty());
                    root.settings.group_filters.insert(id.clone(), String::new());
                    root.settings.focused_filter = had_query.then(|| id.clone());
                    root.settings.search_focused = false;
                    root.focus = Focus::Settings;
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
        ))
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
        let group = collapsible_group(id, format!("未取得のモデル · {} 件", unavailable.len()), &root.settings, theme, cx);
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

pub(crate) fn divided_rows(
    rows: impl IntoIterator<Item = gpui::Div>,
    theme: Theme,
) -> impl Iterator<Item = gpui::Div> {
    let mut rows = rows.into_iter().peekable();
    std::iter::from_fn(move || {
        let row = rows.next()?;
        Some(row.when(rows.peek().is_some(), |row| {
            row.border_b_1().border_color(rgb(theme.line))
        }))
    })
}

pub(crate) fn section_label(text: impl Into<SharedString>, theme: Theme) -> gpui::Div {
    ui::section_heading(text, theme).pt(SP_8).pb(SP_2)
}

fn format_deepseek_price(price: Option<deepseek_config::ApiPrice>) -> String {
    match price {
        None => "単価未設定".into(),
        Some(price) => match price.cached_input {
            Some(cached) => format!("入力 ${} / キャッシュ ${} / 出力 ${}", price.input, cached, price.output),
            None => format!("入力 ${} / 出力 ${}", price.input, price.output),
        },
    }
}

fn deepseek_settings(root: &RootView, cx: &mut Context<RootView>, theme: Theme) -> gpui::Div {
    let cfg = &root.settings.deepseek_config;
    let edit = root.settings.deepseek_edit_id();
    let has_key = |id: &str| !matches!(root.settings.deepseek_key_status.get(id), None | Some(ApiKeyStatus::Missing));
    let order = cfg.ordered_backends_with_keys(None, &has_key);
    let mode = if cfg.routing_enabled {
        "ルーティングモード".to_owned()
    } else {
        format!("単一モード · {}", cfg.backend_name(&cfg.active_backend))
    };
    let mut list = div().w_full().flex().flex_col().gap_1()
        .child(setting_row("API ルーティング", &mode,
            toggle(cx, "deepseek.toggleRouting", "API ルーティング", cfg.routing_enabled, theme, "deepseek.toggleRouting"),
            theme))
        .child(setting_row(
            if cfg.routing_enabled { "API の優先順位" } else { "API 接続先" },
            if !cfg.routing_enabled { "" } else if cfg.priority.is_empty() { "料金順（入力＋出力）" } else { "手動順" },
            div().flex().flex_wrap().justify_end().gap_1()
                .when(cfg.routing_enabled && !cfg.priority.is_empty(), |row| row.child(
                    crate::root::command_button(cx, "deepseek.autoOrder", "料金順に戻す", theme)))
                .child(crate::root::command_button(cx, "deepseek.add", "API を追加", theme)),
            theme,
        ));
    let candidates: Vec<_> = order.iter().copied().filter(|id| cfg.routes_through_with_key(id, has_key(id))).collect();
    // 候補の下に、まだ料金を設定していないプリセットを表示する。
    for id in candidates.iter().copied().chain(order.into_iter().filter(|id| !cfg.routes_through_with_key(id, has_key(id)))) {
        let selected = id == edit;
        let rank = cfg.routing_enabled.then(|| candidates.iter().position(|&candidate| candidate == id)).flatten();
        let key_status = match root.settings.deepseek_key_status.get(id) {
            Some(ApiKeyStatus::Configured) => "キー設定済み".to_owned(),
            Some(ApiKeyStatus::Environment(name)) => format!("環境変数（{name}）"),
            Some(ApiKeyStatus::OpenCodeAuth) => "OpenCode 認証".to_owned(),
            _ => "キー未設定".to_owned(),
        };
        let price = format_deepseek_price(cfg.price_for(id, None));
        let description = match rank {
            Some(rank) => format!("優先 {} · {price} · {key_status}", rank + 1),
            None if cfg.routing_enabled => format!("候補外 · {key_status}"),
            None if id == cfg.active_backend => format!("使用中 · {key_status}"),
            None => key_status,
        };
        let mut controls = div().flex().flex_wrap().justify_end().gap_1();
        if let Some(rank) = rank {
            for (direction, label, enabled) in [
                ("up", "上へ", rank > 0),
                ("down", "下へ", rank + 1 < candidates.len()),
            ] {
                if enabled {
                    let command = format!("deepseek.move:{direction}:{id}");
                    controls = controls.child(control_button(command.clone(), label, false, theme)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.dispatch(&command).err();
                            cx.notify();
                        })));
                }
            }
        }
        let selector = format!("deepseek-backend-{id}");
        let command = format!("deepseek.backend:{id}");
        controls = controls.child(control_button(selector.clone(), if selected { "編集中" } else { "編集" }, selected, theme)
            .debug_selector(move || selector.clone())
            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                root.last_error = root.dispatch(&command).err();
                cx.notify();
            })));
        list = list.child(setting_row(cfg.backend_name(id).to_owned(), &description, controls, theme));
    }
    let Some(backend) = cfg.backends.get(edit) else { return list };
    let model_choices = div().flex().flex_wrap().items_center().justify_end().gap_1()
        .children(backend.models.iter().cloned().map(|model| {
            let selected = backend.default_model == model;
            let command = format!("deepseek.default:{model}");
            control_button(format!("deepseek-model-{model}"), model, selected, theme)
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                    root.last_error = root.dispatch(&command).err();
                    cx.notify();
                }))
        }))
        .child(crate::root::command_button(cx, "deepseek.setModels", "編集", theme));
    let key_controls = div().flex().items_center().gap_1()
        .child(crate::root::command_button(cx, "deepseek.setApiKey", "設定", theme))
        .when(!backend.api_key.trim().is_empty(), |row| row.child(
            crate::root::command_button(cx, "deepseek.clearApiKey", "削除", theme)));
    list.child(setting_row(cfg.backend_name(edit).to_owned(),
            if edit == cfg.active_backend && !cfg.routing_enabled { "単一モードの接続先" }
            else if edit == cfg.active_backend { "既定のモデルの接続先" } else { "" },
            div().flex().flex_wrap().justify_end().gap_1()
                .when(edit != cfg.active_backend, |row| row.child(
                    crate::root::command_button(cx, "deepseek.useDefault",
                        if cfg.routing_enabled { "既定に設定" } else { "この API を使う" }, theme)))
                .when(!deepseek_config::BACKENDS.iter().any(|(id, _)| *id == edit), |row| row.child(
                    crate::root::command_button(cx, "deepseek.remove", "接続先を削除", theme))),
            theme))
        .child(setting_row("接続先 URL", if backend.base_url.is_empty() { "未設定" } else { &backend.base_url },
            crate::root::command_button(cx, "deepseek.setBaseUrl", "編集", theme), theme))
        .child(setting_row("単価", &cfg.price_for(edit, None).map_or_else(|| "入力と出力（USD / 100 万トークン）".to_owned(), |price| format!("{}（USD / 100 万トークン）", format_deepseek_price(Some(price)))),
            crate::root::command_button(cx, "deepseek.setPrice", "設定", theme), theme))
        .child(setting_row("API キー", "", key_controls, theme))
        .child(setting_row("モデル", "", model_choices, theme))
}

pub(crate) fn setting_row(
    label: impl IntoElement,
    description: &str,
    control: impl IntoElement,
    theme: Theme,
) -> gpui::Div {
    div()
        .flex()
        .flex_shrink_0()
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap(SP_4)
        .min_h(ROW_MIN_H)
        .py(SP_3)
        .text_size(TEXT_SM)
        .font_weight(gpui::FontWeight::NORMAL)
        .text_color(rgb(theme.fg[0]))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .whitespace_normal()
                .child(label)
                .when(!description.is_empty(), |label| {
                    label.child(hint(description.to_owned(), theme))
                }),
        )
        .child(
            div()
                .min_w_0()
                .max_w(gpui::relative(0.72))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_end()
                .child(control),
        )
}

fn setting_value(label: impl Into<SharedString>, theme: Theme) -> gpui::Div {
    div().max_w_full().text_right().truncate().text_color(rgb(theme.fg[1])).child(label.into())
}

fn connection_error(settings: &Settings, row: &str) -> Option<String> {
    if let Some(error) = settings.listen_error.as_ref() {
        if row == "listen-scope" {
            return Some(error.clone());
        }
    }
    if row == "phone-pair" {
        if let Some(error) = settings.phone_error.as_ref() {
            return Some(error.clone());
        }
    }
    let error = settings.error.as_ref()?;
    let row_for_error = if error.contains("切り替え")
        || error.contains("ネットワーク")
        || error.contains("アドレス")
    {
        "listen-scope"
    } else {
        "phone-pair"
    };
    (row == row_for_error).then(|| error.clone())
}

pub(crate) fn hint(label: impl Into<SharedString>, theme: Theme) -> gpui::Div {
    div().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
        .whitespace_normal().child(label.into())
}

fn lan_ip_row(settings: &Settings, theme: Theme, cx: &mut Context<crate::root::RootView>) -> impl IntoElement {
    div().id("settings-lan-ips").flex().flex_wrap().justify_end().gap_1()
        .children(settings.lan_ips.iter().enumerate().map(|(index, ip)| {
            let id = SharedString::from(format!("settings-lan-ip-{index}"));
            let address = ip.clone();
            crate::ui::compact_button(id.clone(), ip.clone(), crate::ui::ButtonVariant::Secondary,
                index == settings.selected_lan, settings.lan, theme)
                .debug_selector(move || id.to_string())
                .when(settings.lan, |button| button.tab_index(1).on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    if let Some(supervisor) = this.live.supervisor_handle() {
                        this.settings.select_lan_address(&address, supervisor);
                    }
                    cx.notify();
                })))
        }))
}

pub(crate) fn control_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let id = id.into();
    ui::compact_button(
        id.clone(),
        label,
        ButtonVariant::Secondary,
        active,
        true,
        theme,
    )
    .debug_selector(move || id.to_string())
    .tab_index(1)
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
    lang: UiLanguage,
    cx: &mut Context<crate::root::RootView>,
    id: &'static str,
    label: &'static str,
    theme: Theme,
    command: &'static str,
) -> impl IntoElement {
    control_button(id, ui_label(lang, label), false, theme).on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
        let _ = this.dispatch(command);
        this.refresh_frame(cx);
        cx.notify();
    }))
}

fn cache_compact_stepper(
    id: &'static str,
    prefs: hisyocode_core::ui_prefs::CacheCompactPrefs,
    lang: UiLanguage,
    theme: Theme,
    cx: &mut Context<crate::root::RootView>,
) -> impl IntoElement {
    let value = match id {
        "cache-compact-codex-ttl" => prefs.codex_minutes,
        "cache-compact-opencode-ttl" => prefs.opencode_minutes,
        _ => prefs.antigravity_minutes,
    };
    let step = |label, direction: i64| {
        control_button(format!("{id}-{label}"), label, false, theme)
            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                let prefs = &mut root.fill.prefs.cache_compact;
                let minutes = match id {
                    "cache-compact-codex-ttl" => &mut prefs.codex_minutes,
                    "cache-compact-opencode-ttl" => &mut prefs.opencode_minutes,
                    _ => &mut prefs.antigravity_minutes,
                };
                *minutes = minutes.saturating_add_signed(direction as i32).max(1);
                if let Err(error) = root.save_ui_preferences() {
                    root.last_error = Some(error);
                }
                cx.notify();
            }))
    };
    div().flex().items_center().gap_2()
        .child(step("−", -1))
        .child(div().min_w(px(36.)).text_center().child(format!("{value} {}", ui_label(lang, "分"))))
        .child(step("＋", 1))
}

fn phone_pairing_row(root: &RootView, row: Row, theme: Theme, cx: &mut Context<RootView>) -> impl IntoElement {
    let settings = &root.settings;
    let data = &root.frame_data().settings;
    let url = settings.phone_url();
    let qr = data.request.as_ref().filter(|request| request.share_url == url).and(data.qr.as_deref());
    let ready = url.zip(qr);
    let can_pair = settings.lan;
    let lang = root.fill.prefs.language;
    let label = if settings.phone_requested {
        ui_label(lang, "閉じる")
    } else {
        ui_label(root.fill.prefs.language, "つなぐ")
    };
    div()
        .id("phone-pair")
        .debug_selector(|| "settings-row-phone-pair".into())
        .flex()
        .flex_col()
        .child(setting_row(
            row.1,
            row.2,
            ui::button_shell(
                "settings-phone-connect",
                ButtonVariant::Secondary,
                false,
                can_pair,
                theme,
            )
            .debug_selector(|| "settings-phone-connect".into())
            .child(label)
            .when(!settings.lan, |button| {
                button.tooltip(crate::theme::tooltip("「ほかの端末からの接続を受け付ける」をオンにする"))
            })
            .when(can_pair, |button| {
                button
                    .tab_index(1)
                    .focus(move |style| style.border_color(rgb(theme.ring)))
                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        if root.settings.phone_requested {
                            root.settings.phone_requested = false;
                            root.settings.phone_invite = None;
                            cx.notify();
                            return;
                        }
                        let _ = root.dispatch("settings.phone");
                        cx.notify();
                    }))
            }),
            theme,
        ))
        .when(settings.phone_requested, |row| {
            row.child(
                div()
                    .id("settings-phone-invite")
                    .w_full()
                    .h(px(crate::ui::PAIRING_QR_SIDE + 34.))
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_2()
                    .when(ready.is_none(), |panel| panel.child(hint("準備中…", theme)))
                    .when_some(ready, |panel, (url, qr)| {
                        panel.child(crate::ui::pairing_qr(qr)).child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .text_size(crate::theme::TEXT_XS)
                                        .text_color(rgb(theme.fg[1]))
                                        .child(url.clone()),
                                )
                                .child(
                                    crate::ui::compact_button(
                                        "settings-share-copy",
                                        ui_label(lang, "コピー"),
                                        crate::ui::ButtonVariant::Secondary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "settings-share-copy".into())
                                    .tab_index(1)
                                    .on_click(
                                        move |_, _, cx| {
                                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                                url.clone(),
                                            ));
                                        },
                                    ),
                                ),
                        )
                    }),
            )
        })
        .when_some(connection_error(settings, "phone-pair"), |row, error| {
            row.child(
                hint(format_error(lang, &error), theme)
                    .id("settings-phone-error")
                    .debug_selector(|| "settings-phone-error".into()),
            )
        })
}

fn phone_device_rows(root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> impl IntoElement {
    let devices = &root.frame_data().settings.phone_devices;
    div().id("phone-devices").debug_selector(|| "settings-row-phone-devices".into())
        .flex().flex_col().pb_2()
        .child(section_label(ui_label(root.fill.prefs.language, "つないだスマホ"), theme))
        .when_some(devices.as_ref().err(), |list, error| list.child(hint(format_error(root.fill.prefs.language, error), theme)))
        .children(devices.iter().flatten().map(|device| {
            let id = device.id.clone();
            let description = phone_device_description(&device.name, device.kind, device.last_seen);
            let lang = root.fill.prefs.language;
            let status = phone_notification_registration_label(lang, device.notifications_registered());
            let description = if description.is_empty() { status.to_owned() } else { format!("{description} · {status}") };
            let row = setting_row(device.name.clone(), &description,
                crate::ui::compact_button(SharedString::from(format!("phone-revoke-{id}")), ui_label(root.fill.prefs.language, "外す"),
                    crate::ui::ButtonVariant::Secondary, false, true, theme)
                    .tab_index(1)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = phone_auth::revoke(&hisyocode_core::sys::home_dir(), &id).err();
                        root.settings.poll_phone(Instant::now());
                        cx.notify();
                    })), theme);
            div().child(row).children(phone_auth::NoticeKind::ALL.map(|kind| {
                let id = device.id.clone();
                let enabled = device.notifications.enabled(kind);
                let (label, state) = phone_notification_labels(lang, kind, enabled);
                setting_row(label, "", control_button(
                    SharedString::from(format!("phone-notification-{id}-{kind_label}", kind_label = kind.label())),
                    state, enabled, theme,
                ).on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                    root.last_error = phone_auth::set_notification(
                        &hisyocode_core::sys::home_dir(), &id, kind, !enabled,
                    ).err();
                    root.settings.poll_phone(Instant::now());
                    cx.notify();
                })), theme)
            }))
        }))
}

fn phone_notification_labels(lang: UiLanguage, kind: phone_auth::NoticeKind, enabled: bool) -> (&'static str, &'static str) {
    (ui_label(lang, kind.label()), ui_label(lang, if enabled { "オン" } else { "オフ" }))
}

fn phone_notification_registration_label(lang: UiLanguage, registered: bool) -> &'static str {
    ui_label(lang, if registered { "通知の登録あり" } else { "通知の登録なし" })
}

fn phone_device_description(name: &str, kind: Option<DeviceKind>, last_seen: Option<u64>) -> String {
    let kind = match kind {
        Some(DeviceKind::Web) if !name.contains("ウェブアプリ") => Some("ウェブアプリ"),
        Some(DeviceKind::App) => Some("アプリ"),
        _ => None,
    };
    let last = last_seen.map(|time| format!("最終接続 {}", crate::mcp_settings::relative_age(time)));
    kind.into_iter().chain(last.as_deref()).collect::<Vec<_>>().join(" · ")
}


#[cfg(test)]
mod tests {
    use super::*;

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
        let action = hisyocode_core::project_actions::add(repo.path(), "準備", "true", vec![]).unwrap();
        hisyocode_core::project_actions::set_when(repo.path(), &action.id, Some("worktree")).unwrap();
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
        use hisyocode_core::settings_layers::{self, Layer};
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let dirs = vec![project.path().to_path_buf()];
        let user_on = || {
            let mut features = hisyocode_core::extra::get_in(home.path());
            features.auto_compact = true;
            features.auto_compact_threshold = 90;
            hisyocode_core::extra::save_in(home.path(), features).unwrap();
        };
        let settings_file = settings_layers::project_path(project.path());

        user_on();
        reset_compaction_features_in(home.path(), &dirs).unwrap();
        let features = hisyocode_core::extra::get_in(home.path());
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
        assert!(!hisyocode_core::extra::get_in(home.path()).auto_compact);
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
                &["plugins-visibility", "plugins-position", "plugins-custom", crate::bundle_settings::ROW],
            ),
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
        let status = hisyocode_core::provider_status::ProviderStatus {
            provider: "Grok".into(),
            location: hisyocode_core::agent::location::Location::Native,
            installed: Some(true),
            version: Some("grok 1.2.3".into()),
            auth: hisyocode_core::provider_status::AuthState::Unknown,
            message: "ログイン状態を確認する公式コマンドがありません".into(),
        };
        let (label, show_login, show_logout) = provider_status_view(&status);
        assert!(label.is_empty());
        assert!(show_login);
        assert!(show_logout);
        let authenticated = hisyocode_core::provider_status::ProviderStatus { auth: hisyocode_core::provider_status::AuthState::Authenticated, ..status.clone() };
        let (label, show_login, show_logout) = provider_status_view(&authenticated);
        assert_eq!(label, "ログイン中");
        assert!(!show_login);
        assert!(show_logout);
        let unauthenticated = hisyocode_core::provider_status::ProviderStatus { auth: hisyocode_core::provider_status::AuthState::Unauthenticated, ..status.clone() };
        let (label, show_login, show_logout) = provider_status_view(&unauthenticated);
        assert_eq!(label, "未ログイン");
        assert!(show_login);
        assert!(!show_logout);
        let installed = hisyocode_core::provider_status::ProviderStatus { installed: Some(false), ..status };
        let (label, show_login, show_logout) = provider_status_view(&installed);
        assert!(label.is_empty());
        assert!(!show_login);
        assert!(!show_logout);
        let unknown_install = hisyocode_core::provider_status::ProviderStatus { installed: None, auth: hisyocode_core::provider_status::AuthState::Unknown, ..installed };
        let (_, show_login, show_logout) = provider_status_view(&unknown_install);
        assert!(show_login);
        assert!(!show_logout);
    }

    #[test]
    fn provider_logout_finished_queues_reprobe() {
        let mut settings = Settings::new();
        let location = hisyocode_core::agent::location::Location::Native;
        settings.provider_logout_terminals.insert(7, (hisyocode_core::provider_login::ProviderLogin::OpenCode, location.clone()));
        assert!(settings.provider_logout_finished(7));
        assert_eq!(settings.provider_logout_reprobes, vec![(hisyocode_core::provider_login::ProviderLogin::OpenCode, location)]);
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
        use hisyocode_core::{agent::location::Location, provider_status::{AuthState, ProviderStatus}};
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
            assert_eq!(known(root).as_deref(), Some("1.2.3"));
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
        use hisyocode_server::mcp_auth::{Authorization, Scope};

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
        let auth = hisyocode_server::mcp_auth::Authorization::persisted(home.path());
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
}
