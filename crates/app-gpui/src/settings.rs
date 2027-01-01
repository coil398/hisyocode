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
    providers::deepseek_config::{self, ApiKeyStatus, DeepSeekConfig},
    i18n::{format_error, ui_label, ui_label_str}, providers::model_prefs::ModelPrefs,
    session::PermissionMode, ui_prefs::UiLanguage, usage::usage_history::ModelSummary,
};
use hisyocode_core::settings::sidebar_plugins::{PluginDescriptor, PluginKind};
use hisyocode_server::backend::CoreBackend;
use hisyocode_server::launch::{self, Env};
use hisyocode_server::pairing::OsIssuer;
use hisyocode_server::phone::phone_auth::{self, Device, DeviceKind};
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

pub(crate) mod agent_mcp_settings;
pub(crate) mod bundle_settings;
pub(crate) mod lsp_settings;
pub(crate) mod mcp_settings;

mod element;
mod row;
mod server;
mod widgets;

use element::{storage_row, worktree_cleanup_row};
pub(crate) use element::element;
use row::render_row;
use server::{select_address, Server, ServerTransition};
#[cfg(test)]
use server::{
    network_selection, port_in_use_message, serve_forwards_to, serve_port_in_use, server_host,
    wait_for_listen_ips, LISTEN_WAIT, NetworkAction, STARTUP_ADDRESS_WAIT, ServeProcess, StartedServer,
};
pub use server::{default_pairing_file, find_server_bin};
pub(crate) use server::{DEFAULT_PORT, poll_listen_ips};
use widgets::{
    cache_compact_stepper, chip, collapsible_group, commands, connection_error, deepseek_settings,
    lan_ip_row, localize_duration, model_visibility_groups, phone_device_rows, phone_pairing_row,
    setting_value, value_button,
};
#[cfg(test)]
use widgets::{phone_device_description, phone_notification_labels, phone_notification_registration_label};
pub(crate) use widgets::{
    control_button, divided_rows, hint, section_label, setting_row, settings_menu, toggle,
};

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

/// 設定パネル。接続サーバーの実行スレッドを持つ。チケットはデバッグ表示しない。
pub struct Settings {
    pub open: bool,
    pub(crate) data_generation: u64,
    pub(crate) deepseek_config: DeepSeekConfig,
    pub(crate) deepseek_key_status: std::collections::BTreeMap<String, ApiKeyStatus>,
    pub(crate) deepseek_edit_backend: Option<String>,
    pub(crate) mcp: crate::settings::mcp_settings::McpSettings,
    pub(crate) bundles: crate::settings::bundle_settings::State,
    pub(crate) agent_mcp: crate::settings::agent_mcp_settings::State,
    pub(crate) lsp: crate::settings::lsp_settings::State,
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
        Option<hisyocode_core::providers::provider_status::ProviderStatus>,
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
    pub(super) provider_logout_terminals: BTreeMap<usize, (hisyocode_core::providers::provider_login::ProviderLogin, hisyocode_core::agent::location::Location)>,
    pub(super) provider_logout_reprobes: Vec<(hisyocode_core::providers::provider_login::ProviderLogin, hisyocode_core::agent::location::Location)>,
    pub(crate) provider_status_seq: u64,
    pub(crate) provider_status_applied_seq: BTreeMap<String, u64>,
    pub(crate) provider_logout_errors: BTreeMap<String, String>,
    pub(crate) provider_update_batch: Option<crate::root::provider_updates::UpdateBatch>,
    pub(crate) provider_checked: Option<std::time::Instant>,
    pub provider_status_loaded: bool,
    server: Option<Server>,
    pub(crate) phone_sidebar: hisyocode_server::phone::phone_sidebar::PhoneSidebar,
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

    pub(super) fn provider_logout_discard(&mut self, terminal: usize) -> Option<(hisyocode_core::providers::provider_login::ProviderLogin, hisyocode_core::agent::location::Location)> {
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
            mcp: crate::settings::mcp_settings::McpSettings::new(),
            agent_mcp: Default::default(),
            bundles: Default::default(),
            lsp: Default::default(),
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
            connection_revision: (phone_auth::revision(), hisyocode_core::text::links::revision()),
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

fn provider_status_view(status: &hisyocode_core::providers::provider_status::ProviderStatus) -> (String, bool, bool) {
    let label = match status.installed {
        Some(false) => "",
        _ => match status.auth {
            hisyocode_core::providers::provider_status::AuthState::Authenticated => "ログイン中",
            hisyocode_core::providers::provider_status::AuthState::Unauthenticated => "未ログイン",
            hisyocode_core::providers::provider_status::AuthState::Unknown => "",
        },
    };
    let show_login = status.installed != Some(false) && status.auth != hisyocode_core::providers::provider_status::AuthState::Authenticated;
    let show_logout = status.installed == Some(true) && status.auth != hisyocode_core::providers::provider_status::AuthState::Unauthenticated;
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
    pub(crate) fn load(self, _models: &hisyocode_core::providers::model_catalog::ModelCatalog) -> String {
        use hisyocode_core::usage::usage_dash;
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
    repositories: Vec<hisyocode_core::project::project_repos::RepoEntry>,
    comment_lines: Vec<String>,
    project_actions: Vec<hisyocode_core::project::project_actions::ProjectAction>,
    worktree_includes: Vec<String>,
    worktree_include_exists: bool,
    actions_allowed: bool,
    service: hisyocode_core::remote::resident::Status,
    pub(crate) links: Vec<hisyocode_core::text::links::Link>,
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
            service: hisyocode_core::remote::resident::Status::unregistered(),
            links: Vec::new(),
        }
    }
}

impl PanelData {
    pub(crate) fn load(
        home: &Path, request: PanelRequest, prefs: Arc<ModelPrefs>, usage_summary: String,
        prior_qr: Option<Arc<qr::Qr>>, measured: Option<Measured>, prior_links: Vec<hisyocode_core::text::links::Link>,
    ) -> Self {
        use hisyocode_core::{git::diff_comments, project::project_actions};
        let _span = hisyocode_core::dlog::slow("settings.page.load");
        let cwd = request.cwd.as_deref();
        let qr = prior_qr.or_else(|| request.share_url.as_deref().and_then(|url| {
            let _span = hisyocode_core::dlog::slow("settings.share.qr");
            qr::encode(url).ok().map(Arc::new)
        }));
        let measured = (request.page == Page::Data).then(|| measured.unwrap_or_else(|| {
            let _span = hisyocode_core::dlog::slow("settings.storage.measure");
            let now = hisyocode_core::sys::now_ms();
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
            service_supported: hisyocode_core::remote::resident::detect().is_some(),
            service: hisyocode_core::remote::resident::status(home),
            links: hisyocode_core::text::links::list().unwrap_or_else(|error| {
                hisyocode_core::dlog::err("settings.links", &error);
                prior_links
            }),
            usage_summary, qr, measured, ..Default::default()
        };
        if request.page == Page::Connection {
            data.phone_devices = phone_auth::list(home);
        }
        if let Some(cwd) = request.repo_config_cwd.as_deref() {
            if hisyocode_core::git::checkpoint::git_context(cwd).is_some()
                || !hisyocode_core::project::project_repos::load(cwd).roots.is_empty()
            {
                data.repositories = hisyocode_core::project::project_repos::list(cwd);
            }
        }
        if let Some(cwd) = cwd {
            data.project_cwd = Some(cwd.to_path_buf());
            data.comment_lines = diff_comments::list(home, cwd).iter()
                .map(|item| format!("{} {} {}", item.id, diff_comments::location_label(item), item.body)).collect();
            data.actions_allowed = request.action_project.as_ref()
                .is_some_and(|project| project_actions::permission(home, project) == Ok(Some(true)));
            data.project_actions = project_actions::load(cwd).actions;
            data.worktree_includes = hisyocode_core::git::worktrees::load_worktree_include(cwd);
            data.worktree_include_exists = hisyocode_core::git::worktrees::worktree_include_path(cwd).exists();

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
        .or_else(|| hisyocode_core::settings::settings_layers::LayerPatch::from(&frame.features).get(key))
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
        || root.frame_data().features.auto_compact_threshold != hisyocode_core::secretary::extra::compact_threshold()
}

fn reset_compaction(root: &mut RootView) -> Result<(), String> {
    root.fill.prefs.claude_auto_compact = true;
    root.fill.prefs.cache_compact = hisyocode_core::ui_prefs::CacheCompactPrefs::default();
    root.save_ui_preferences()?;
    if resolved_toggle_on(root, "features.toggleAutoCompact")
        || root.frame_data().features.auto_compact_threshold != hisyocode_core::secretary::extra::compact_threshold()
    {
        root.reset_compaction_features()?;
    }
    root.fill.note("会話の圧縮を推奨値に戻しました");
    Ok(())
}

/// 自動圧縮をユーザー層・フォルダ層ともにオフ、使用率を既定へ戻す。
/// フォルダ層は、上書きがあるときだけ消し、新たな上書きは作らない。
pub(crate) fn reset_compaction_features_in(home: &Path, dirs: &[PathBuf]) -> Result<(), String> {
    use hisyocode_core::settings::settings_layers::{self, Layer};
    for dir in dirs {
        if dir.is_dir() && settings_layers::load_patch(&settings_layers::project_path(dir)).auto_compact.is_some() {
            settings_layers::write_layer(home, Some(dir), Layer::Project, "compact", None)?;
        }
    }
    let mut features = hisyocode_core::secretary::extra::get_in(home);
    features.auto_compact = false;
    features.auto_compact_threshold = hisyocode_core::secretary::extra::compact_threshold();
    hisyocode_core::secretary::extra::save_in(home, features).map(|_| ())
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
        "update-channel" | "update-apply" => hisyocode_core::update::release_update::supported(),
        "project.identity" | "repository" | "project-actions" | "worktree-include" | "schedule" | "automation" | "issues" | "settings.resetProject" =>
            root.settings_project_path().is_some(),
        "diff-comments" => project_loaded && !data.comment_lines.is_empty(),
        "running-servers" => !root.running_server_ids().is_empty(),
        _ => true,
    }
}

#[cfg(test)]
mod tests;
