//! Right-panel LSP status/control tab and shared lazy `LspPool` backend.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{AnyElement, App, ClickEvent, Context, SharedString, div, px, rgb};
use hisyocode_core::agent::location::Location;
use hisyocode_core::lsp::{
    LspPool, LspPoolConfig, ServerAction, ServerDetection, ServerSourceKind, ServerState,
    ServerStatusSnapshot, catalog, manager,
};
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::ui_prefs::LspPrefs;

use crate::remote::{LspInstallAction, RemoteAgent, RemoteThread};
use crate::root::RootView;
use crate::root::preview::code_reader::lsp_ui::{LspBadgeInfo, LspQueryContext};
use crate::theme::{self, StatusTone, Theme};
use crate::ui::{self, ButtonVariant, Icon};

use super::rows::{expandable_panel_row, panel_heading, panel_message, panel_scroll};
use super::{PanelTab, RightPanel};

const POLL_INTERVAL_ACTIVE: Duration = Duration::from_secs(2);
const POLL_INTERVAL_IDLE: Duration = Duration::from_secs(10);

/// Cloneable handle to the lazy per-window `LspPool`.
/// `pool` stays uninitialized until a server actually needs to start or handle a query.
#[derive(Clone, Default)]
pub(in crate::root) struct LspBackend {
    pub(in crate::root) pool: Arc<OnceLock<LspPool>>,
    pub(in crate::root) prefs: Arc<Mutex<LspPrefs>>,
    pub(in crate::root) home: Arc<Mutex<Option<PathBuf>>>,
}

impl LspBackend {
    pub(in crate::root) fn set_home(&self, home: PathBuf) {
        *self.home.lock().unwrap_or_else(|e| e.into_inner()) = Some(home);
    }

    pub(in crate::root) fn resolved_home(&self) -> PathBuf {
        self.home
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir)
    }

    pub(in crate::root) fn current_prefs(&self) -> LspPrefs {
        self.prefs.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(in crate::root) fn sync_prefs(&self, prefs: &LspPrefs) {
        *self.prefs.lock().unwrap_or_else(|e| e.into_inner()) = prefs.clone();
        if let Some(pool) = self.pool.get() {
            pool.update_prefs(prefs);
        }
    }

    pub(in crate::root) fn pool_if_running(&self) -> Option<&LspPool> {
        self.pool.get()
    }

    pub(in crate::root) fn get_or_init_pool(&self) -> LspPool {
        if let Some(pool) = self.pool.get() {
            return pool.clone();
        }
        let home = self.resolved_home();
        let prefs = self.current_prefs();
        self.pool
            .get_or_init(|| LspPool::new(home, LspPoolConfig::from(&prefs)))
            .clone()
    }

    pub(in crate::root) fn refresh_open_files_mtime(&self, cx: &mut App) {
        let Some(pool) = self.pool.get().cloned() else {
            return;
        };
        cx.background_executor()
            .spawn(async move {
                let _ = pool.refresh_open_files_mtime().await;
            })
            .detach();
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::root) enum LspPanelSource {
    Local {
        root: PathBuf,
        location: Location,
    },
    Remote {
        thread: RemoteThread,
        cwd: PathBuf,
        location: Location,
        label: String,
    },
}

impl LspPanelSource {
    fn root(&self) -> &Path {
        match self {
            Self::Local { root, .. } => root,
            Self::Remote { cwd, .. } => cwd,
        }
    }

    fn location_label(&self) -> String {
        match self {
            Self::Local {
                location: Location::Native,
                ..
            } => "この PC".into(),
            Self::Local {
                location: Location::Wsl { distro },
                ..
            } => format!("WSL: {distro}"),
            Self::Remote { label, location, .. } => match location {
                Location::Native => format!("リモート: {label}"),
                Location::Wsl { distro } => format!("リモート: {label} (WSL: {distro})"),
            },
        }
    }
}

#[derive(Default)]
pub(in crate::root) struct LspPanel {
    pub(in crate::root) backend: LspBackend,
    pub(in crate::root) source: Option<LspPanelSource>,
    pub(in crate::root) statuses: Vec<ServerStatusSnapshot>,
    pub(in crate::root) detected: Vec<ServerDetection>,
    pub(in crate::root) loading: bool,
    pub(in crate::root) busy_servers: BTreeSet<String>,
    pub(in crate::root) checked_at: Option<Instant>,
    pub(in crate::root) error: Option<String>,
    pub(in crate::root) note: Option<String>,
    pub(in crate::root) badge_menu_open: bool,
    pub(in crate::root) was_window_active: bool,
    pub(in crate::root) last_project_root: Option<PathBuf>,
    #[cfg(test)]
    pub(in crate::root) test_override: bool,
}

impl LspPanel {
    pub(in crate::root) fn status_for(&self, server_id: &str) -> Option<&ServerStatusSnapshot> {
        self.statuses.iter().find(|s| s.server_id == server_id)
    }

    pub(in crate::root) fn detected_for(&self, server_id: &str) -> Option<&ServerDetection> {
        self.detected.iter().find(|d| d.server_id == server_id)
    }

    pub(in crate::root) fn badge_map(&self) -> BTreeMap<String, LspBadgeInfo> {
        let mut out = BTreeMap::new();
        for det in &self.detected {
            out.insert(
                det.server_id.clone(),
                LspBadgeInfo {
                    server_id: det.server_id.clone(),
                    display_name: det.display_name.clone(),
                    state: ServerState::Stopped,
                    progress_percent: None,
                    installed: det.installed,
                    can_install: det.can_install,
                    source: det.source,
                    last_error: None,
                },
            );
        }
        for snap in &self.statuses {
            let det = self.detected_for(&snap.server_id);
            let installed = det
                .map(|d| d.installed)
                .unwrap_or(snap.source_kind != ServerSourceKind::NotFound);
            let can_install = det.is_some_and(|d| d.can_install);
            out.insert(
                snap.server_id.clone(),
                LspBadgeInfo {
                    server_id: snap.server_id.clone(),
                    display_name: snap.display_name.clone(),
                    state: snap.state,
                    progress_percent: snap.progress_percent,
                    installed,
                    can_install,
                    source: snap.source_kind,
                    last_error: snap.last_error.clone(),
                },
            );
        }
        out
    }

    pub(in crate::root) fn has_active_servers(&self) -> bool {
        self.statuses.iter().any(|s| {
            matches!(
                s.state,
                ServerState::Starting | ServerState::Indexing | ServerState::Ready
            )
        })
    }
}

pub(in crate::root) fn server_state_tone(state: ServerState, installed: bool) -> StatusTone {
    if !installed && state == ServerState::Stopped {
        return StatusTone::Idle;
    }
    match state {
        ServerState::Ready => StatusTone::Running,
        ServerState::Starting | ServerState::Indexing => StatusTone::Watching,
        ServerState::Failed => StatusTone::Error,
        ServerState::Stopped => StatusTone::Idle,
    }
}

pub(in crate::root) fn server_state_label(
    state: ServerState,
    progress_percent: Option<u32>,
    installed: bool,
) -> String {
    match state {
        ServerState::Ready => "稼働中".into(),
        ServerState::Starting => "起動中".into(),
        ServerState::Indexing => match progress_percent {
            Some(pct) => format!("インデックス中 {pct}%"),
            None => "インデックス中".into(),
        },
        ServerState::Failed => "エラー".into(),
        ServerState::Stopped => {
            if installed {
                "停止中".into()
            } else {
                "未導入".into()
            }
        }
    }
}

pub(crate) fn source_kind_label(source: ServerSourceKind) -> &'static str {
    match source {
        ServerSourceKind::ProjectLocal => "プロジェクト",
        ServerSourceKind::SystemPath => "システム",
        ServerSourceKind::Managed => "管理導入",
        ServerSourceKind::NotFound => "未導入",
    }
}

pub(in crate::root) fn format_rss_mib(bytes: u64) -> String {
    let mib = bytes as f64 / (1024.0 * 1024.0);
    format!("{mib:.1} MiB")
}

impl RootView {
    pub(crate) fn lsp_home(&self) -> PathBuf {
        self.term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir)
    }

    pub(crate) fn show_lsp_panel(&mut self) {
        self.show_panel_tab(PanelTab::Lsp);
    }

    pub(crate) fn sync_lsp_config(&self) {
        self.right_panel.lsp.backend.set_home(self.lsp_home());
        self.right_panel
            .lsp
            .backend
            .sync_prefs(&self.fill.prefs.lsp);
    }

    pub(in crate::root) fn lsp_panel_source(&self) -> Option<LspPanelSource> {
        if self.displaying_hermes() {
            return None;
        }
        if let Some(session) = self.panel_session() {
            let cwd = session.cwd.clone()?;
            if let Some(thread) = self.panel_remote_thread() {
                let label = self
                    .remotes
                    .iter()
                    .find(|r| r.owns(&thread))
                    .map(|r| r.remote.name.clone())
                    .unwrap_or_else(|| "リモート".into());
                let location = self.live.session_location(session);
                return Some(LspPanelSource::Remote {
                    thread,
                    cwd,
                    location,
                    label,
                });
            }
            return Some(LspPanelSource::Local {
                root: cwd,
                location: self.live.session_location(session),
            });
        }
        if self.displaying_web_plugin() || self.terminal_remote() || self.composer_remote().is_some()
        {
            return None;
        }
        let cwd = self
            .current_workspace()
            .map(|w| w.folder.as_str())
            .unwrap_or_else(|| self.new_thread.cwd.trim());
        if cwd.is_empty() {
            return None;
        }
        Some(LspPanelSource::Local {
            root: PathBuf::from(cwd),
            location: self.composer_location(),
        })
    }

    pub(in crate::root) fn lsp_query_context(&self) -> Option<LspQueryContext> {
        self.sync_lsp_config();
        let source = self.lsp_panel_source()?;
        let (root, location, remote) = match source {
            LspPanelSource::Local { root, location } => (root, location, None),
            LspPanelSource::Remote {
                thread,
                cwd,
                location,
                ..
            } => {
                let agent = self.panel_remote_agent(&thread)?;
                (cwd, location, Some((agent, thread.thread.0)))
            }
        };
        Some(LspQueryContext {
            backend: self.right_panel.lsp.backend.clone(),
            root,
            location,
            remote,
            #[cfg(test)]
            mock: None,
        })
    }

    pub(in crate::root) fn open_lsp_panel_callback(
        &self,
        cx: &mut Context<Self>,
    ) -> Rc<dyn Fn(&mut App)> {
        let weak = cx.weak_entity();
        Rc::new(move |cx: &mut App| {
            let _ = weak.update(cx, |root, cx| {
                root.show_panel_tab(PanelTab::Lsp);
                root.notify_right_panel(cx);
                cx.notify();
            });
        })
    }

    pub(in crate::root) fn lsp_badge_for_path(&self, path: &Path) -> Option<LspBadgeInfo> {
        let home = self.lsp_home();
        let project_root = self.lsp_panel_source().map(|s| s.root().to_path_buf());
        let specs = catalog::load_catalog(&home, project_root.as_deref());
        let spec = catalog::candidates_for_path(path, &specs).into_iter().next()?;
        let panel = &self.right_panel.lsp;
        if let Some(snap) = panel.status_for(&spec.id) {
            let det = panel.detected_for(&spec.id);
            let installed = det
                .map(|d| d.installed)
                .unwrap_or(snap.source_kind != ServerSourceKind::NotFound);
            let can_install = det.map_or_else(|| spec.can_install(), |d| d.can_install);
            return Some(LspBadgeInfo {
                server_id: spec.id,
                display_name: snap.display_name.clone(),
                state: snap.state,
                progress_percent: snap.progress_percent,
                installed,
                can_install,
                source: snap.source_kind,
                last_error: snap.last_error.clone(),
            });
        }
        if let Some(det) = panel.detected_for(&spec.id) {
            return Some(LspBadgeInfo {
                server_id: det.server_id.clone(),
                display_name: det.display_name.clone(),
                state: ServerState::Stopped,
                progress_percent: None,
                installed: det.installed,
                can_install: det.can_install,
                source: det.source,
                last_error: None,
            });
        }
        Some(LspBadgeInfo {
            server_id: spec.id.clone(),
            display_name: spec.display_name.clone(),
            state: ServerState::Stopped,
            progress_percent: None,
            installed: false,
            can_install: spec.can_install(),
            source: ServerSourceKind::NotFound,
            last_error: None,
        })
    }

    pub(in crate::root) fn refresh_lsp_on_focus_or_project_change(
        &mut self,
        active: bool,
        cx: &mut Context<Self>,
    ) {
        let project_root = self.lsp_panel_source().map(|s| s.root().to_path_buf());
        let project_changed = project_root != self.right_panel.lsp.last_project_root;
        let became_active = active && !self.right_panel.lsp.was_window_active;
        self.right_panel.lsp.was_window_active = active;
        self.right_panel.lsp.last_project_root = project_root;
        if became_active || project_changed {
            self.sync_lsp_config();
            if self.right_panel.lsp.backend.pool_if_running().is_some() {
                self.right_panel.lsp.backend.refresh_open_files_mtime(cx);
            }
            if project_changed {
                self.right_panel.lsp.badge_menu_open = false;
                if self.popout_open() {
                    let ctx = self.lsp_query_context();
                    if let Some(handle) = self.right_panel.popout.active.as_ref() {
                        handle.reader.update(cx, |store, _| {
                            store.set_lsp_context(ctx);
                        });
                    }
                }
            }
        }
    }

    pub(in crate::root) fn notify_lsp_on_open(&mut self, path: &Path, text: &str, cx: &mut Context<Self>) {
        self.sync_lsp_config();
        let prefs = self.right_panel.lsp.backend.current_prefs();
        if prefs.start_mode != hisyocode_core::ui_prefs::LspStartMode::OnOpen {
            return;
        }
        let Some(LspPanelSource::Local { root, location }) = self.lsp_panel_source() else {
            return;
        };
        let home = self.lsp_home();
        let specs = catalog::load_catalog(&home, Some(&root));
        let Some(spec) = catalog::candidates_for_path(path, &specs)
            .into_iter()
            .find(|s| !prefs.disabled_servers.contains(&s.id))
        else {
            return;
        };
        let Some(language_id) = catalog::language_id_for_path(path, std::slice::from_ref(&spec))
        else {
            return;
        };
        let server_root = catalog::find_project_root(path, &spec).unwrap_or(root);
        let pool = self.right_panel.lsp.backend.get_or_init_pool();
        let file_path = path.to_path_buf();
        let text = text.to_owned();
        cx.background_executor()
            .spawn(async move {
                let _ = pool
                    .ensure_open(&server_root, &location, &spec.id, &file_path, &text, &language_id)
                    .await;
            })
            .detach();
    }

    pub(in crate::root) fn sync_lsp_panel(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        if self.right_panel.lsp.test_override {
            return;
        }
        let want_badge = self.file_preview_visible();
        let tab_open = self.panel_tab() == Some(PanelTab::Lsp);
        if !tab_open && !want_badge {
            return;
        }
        let source = self.lsp_panel_source();
        let remote_agent = match &source {
            Some(LspPanelSource::Remote { thread, .. }) => self.panel_remote_agent(thread),
            _ => None,
        };
        let panel = &mut self.right_panel.lsp;
        if panel.source != source {
            panel.source = source.clone();
            panel.statuses.clear();
            panel.detected.clear();
            panel.checked_at = None;
            panel.error = None;
            panel.note = None;
            panel.badge_menu_open = false;
        }
        let interval = if panel.has_active_servers() || tab_open {
            POLL_INTERVAL_ACTIVE
        } else {
            POLL_INTERVAL_IDLE
        };
        if panel.loading || panel.checked_at.is_some_and(|at| at.elapsed() < interval) {
            return;
        }
        let Some(source) = source else {
            return;
        };
        self.refresh_lsp_status(source, remote_agent, false, cx);
    }

    pub(in crate::root) fn force_refresh_lsp_panel(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.lsp_panel_source() else {
            return;
        };
        let remote_agent = match &source {
            LspPanelSource::Remote { thread, .. } => self.panel_remote_agent(thread),
            LspPanelSource::Local { .. } => None,
        };
        self.right_panel.lsp.checked_at = None;
        self.refresh_lsp_status(source, remote_agent, false, cx);
    }

    fn refresh_lsp_status(
        &mut self,
        source: LspPanelSource,
        remote_agent: Option<RemoteAgent>,
        include_versions: bool,
        cx: &mut Context<Self>,
    ) {
        self.sync_lsp_config();
        let home = self.lsp_home();
        let disabled = self.fill.prefs.lsp.disabled_servers.clone();
        let pool_opt = self.right_panel.lsp.backend.pool_if_running().cloned();
        self.right_panel.lsp.loading = true;
        cx.spawn(async move |view, cx| {
            let query_source = source.clone();
            let result: Result<(Vec<ServerStatusSnapshot>, Vec<ServerDetection>), String> = cx
                .background_executor()
                .spawn(async move {
                    match query_source {
                        LspPanelSource::Local { root, location } => {
                            let statuses = pool_opt
                                .map(|pool| pool.status_for_project(&root, &location))
                                .unwrap_or_default();
                            let detected = if include_versions {
                                manager::detect_servers_with_versions(
                                    &home,
                                    Some(&root),
                                    &location,
                                    &disabled,
                                )
                            } else {
                                manager::detect_servers(&home, Some(&root), &location, &disabled)
                            };
                            Ok((statuses, detected))
                        }
                        LspPanelSource::Remote { cwd, location, .. } => {
                            let agent = remote_agent
                                .ok_or_else(|| "接続先が見つかりません".to_owned())?;
                            let res = agent.lsp_status(&cwd, &location, include_versions)?;
                            Ok((res.servers, res.detected))
                        }
                    }
                })
                .await;
            let _ = view.update(cx, |root, cx| {
                let panel = &mut root.right_panel.lsp;
                panel.loading = false;
                if panel.source.as_ref() != Some(&source) {
                    return;
                }
                panel.checked_at = Some(Instant::now());
                let changed = match result {
                    Ok((statuses, detected)) => {
                        let diff = panel.statuses != statuses
                            || panel.detected != detected
                            || panel.error.is_some();
                        panel.statuses = statuses;
                        panel.detected = detected;
                        panel.error = None;
                        diff
                    }
                    Err(err) => {
                        let diff = panel.error.as_deref() != Some(err.as_str());
                        panel.error = Some(err);
                        diff
                    }
                };
                if changed {
                    if root.popout_open() {
                        if let Some(handle) = root.right_panel.popout.active.as_ref() {
                            let badges = root.right_panel.lsp.badge_map();
                            handle.reader.update(cx, |store, cx| {
                                store.set_lsp_badges(badges, cx);
                            });
                        }
                    }
                    if root.panel_tab() == Some(PanelTab::Lsp) {
                        root.notify_right_panel(cx);
                    } else if root.file_preview_visible() {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(in crate::root) fn control_lsp_server(
        &mut self,
        server_id: String,
        action: ServerAction,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.lsp_panel_source() else {
            return;
        };
        let remote_agent = match &source {
            LspPanelSource::Remote { thread, .. } => self.panel_remote_agent(thread),
            LspPanelSource::Local { .. } => None,
        };
        self.sync_lsp_config();
        let backend = self.right_panel.lsp.backend.clone();
        let panel = &mut self.right_panel.lsp;
        if !panel.busy_servers.insert(server_id.clone()) {
            return;
        }
        panel.error = None;
        panel.note = None;
        self.notify_right_panel(cx);
        let action_label = match action {
            ServerAction::Start => "起動",
            ServerAction::Restart => "再起動",
            ServerAction::Stop => "停止",
        };
        cx.spawn(async move |view, cx| {
            let sid = server_id.clone();
            let src = source.clone();
            let res: Result<Option<Vec<ServerStatusSnapshot>>, String> = cx
                .background_executor()
                .spawn(async move {
                    match src {
                        LspPanelSource::Local { root, location } => {
                            let pool = if action == ServerAction::Stop {
                                match backend.pool_if_running() {
                                    Some(p) => p.clone(),
                                    None => return Ok(None),
                                }
                            } else {
                                backend.get_or_init_pool()
                            };
                            pool.control(root.clone(), location.clone(), sid, action)
                                .await
                                .map_err(|e| e.to_string())?;
                            Ok(Some(pool.status_for_project(&root, &location)))
                        }
                        LspPanelSource::Remote { cwd, location, .. } => {
                            let agent = remote_agent
                                .ok_or_else(|| "接続先が見つかりません".to_owned())?;
                            agent
                                .lsp_control(&cwd, &location, &sid, action)
                                .map(Some)
                        }
                    }
                })
                .await;
            let _ = view.update(cx, |root, cx| {
                let panel = &mut root.right_panel.lsp;
                panel.busy_servers.remove(&server_id);
                match res {
                    Ok(Some(statuses)) => {
                        panel.statuses = statuses;
                        panel.note = Some(format!("{server_id} を{action_label}しました"));
                        panel.checked_at = Some(Instant::now());
                    }
                    Ok(None) => {
                        panel.note = Some(format!("{server_id} を{action_label}しました"));
                    }
                    Err(err) => {
                        panel.error = Some(format!(
                            "{server_id} を{action_label}できませんでした: {err}"
                        ));
                    }
                }
                root.notify_right_panel(cx);
                if root.file_preview_visible() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(in crate::root) fn install_lsp_server_action(
        &mut self,
        server_id: String,
        action: LspInstallAction,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.lsp_panel_source() else {
            return;
        };
        let remote_agent = match &source {
            LspPanelSource::Remote { thread, .. } => self.panel_remote_agent(thread),
            LspPanelSource::Local { .. } => None,
        };
        self.sync_lsp_config();
        let home = self.lsp_home();
        let panel = &mut self.right_panel.lsp;
        if !panel.busy_servers.insert(server_id.clone()) {
            return;
        }
        panel.error = None;
        panel.note = None;
        self.notify_right_panel(cx);
        let verb = match action {
            LspInstallAction::Install => "導入",
            LspInstallAction::Update => "更新",
            LspInstallAction::Remove => "削除",
        };
        cx.spawn(async move |view, cx| {
            let sid = server_id.clone();
            let src = source.clone();
            let res: Result<String, String> = cx
                .background_executor()
                .spawn(async move {
                    match src {
                        LspPanelSource::Local { location, .. } => match action {
                            LspInstallAction::Install => manager::install_server(&sid, &home, &location)
                                .map(|p| format!("{sid} を導入しました ({})", p.display()))
                                .map_err(|e| e.to_string()),
                            LspInstallAction::Update => manager::update_server(&sid, &home, &location)
                                .map(|p| format!("{sid} を更新しました ({})", p.display()))
                                .map_err(|e| e.to_string()),
                            LspInstallAction::Remove => {
                                manager::remove_managed_server(&sid, &home, &location)
                                    .map(|()| format!("{sid} を削除しました"))
                                    .map_err(|e| e.to_string())
                            }
                        },
                        LspPanelSource::Remote { location, .. } => {
                            let agent = remote_agent
                                .ok_or_else(|| "接続先が見つかりません".to_owned())?;
                            agent.lsp_install(&location, &sid, action)
                        }
                    }
                })
                .await;
            let _ = view.update(cx, |root, cx| {
                let panel = &mut root.right_panel.lsp;
                panel.busy_servers.remove(&server_id);
                match res {
                    Ok(msg) => {
                        panel.note = Some(msg);
                        panel.checked_at = None;
                    }
                    Err(err) => {
                        panel.error = Some(format!("{server_id} を{verb}できませんでした: {err}"));
                    }
                }
                root.sync_lsp_panel(cx);
                root.notify_right_panel(cx);
                if root.file_preview_visible() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn render_lsp_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut body = panel_scroll("right-panel-lsp-scroll")
            .debug_selector(|| "right-panel-lsp-scroll".into())
            .gap(theme::SP_1);
        let Some(source) = self.lsp_panel_source().or_else(|| self.right_panel.lsp.source.clone())
        else {
            return body
                .child(panel_message("作業フォルダを選んでください", theme))
                .into_any_element();
        };
        let panel = &self.right_panel.lsp;
        let loc_label = source.location_label();
        let root_display = source.root().display().to_string();

        body = body.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::SP_2)
                .pt(theme::SP_2)
                .pb(theme::SP_1)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .flex_1()
                        .child(
                            theme::single_line(loc_label)
                                .text_size(theme::TEXT_XS)
                                .text_color(rgb(theme.fg[1])),
                        )
                        .child(
                            theme::single_line(root_display.clone())
                                .id("lsp-panel-root")
                                .text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[2]))
                                .tooltip(theme::tooltip(root_display)),
                        ),
                )
                .child(
                    ui::icon_button(
                        "lsp-panel-refresh",
                        Icon::RefreshCw,
                        "更新",
                        ButtonVariant::Ghost,
                        false,
                        !panel.loading,
                        theme,
                    )
                    .debug_selector(|| "lsp-panel-refresh".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.force_refresh_lsp_panel(cx);
                        root.notify_right_panel(cx);
                    })),
                ),
        );

        if let Some(error) = &panel.error {
            body = body.child(
                div()
                    .py(theme::SP_1)
                    .child(ui::error_banner_shell(theme).child(error.clone())),
            );
        }
        if let Some(note) = &panel.note {
            body = body.child(
                div()
                    .px(theme::SP_2)
                    .py(theme::SP_1)
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(note.clone()),
            );
        }

        // Collect all servers known from statuses or detection, sorted cleanly.
        let mut by_id: BTreeMap<String, (Option<&ServerStatusSnapshot>, Option<&ServerDetection>)> =
            BTreeMap::new();
        for det in &panel.detected {
            by_id.entry(det.server_id.clone()).or_default().1 = Some(det);
        }
        for snap in &panel.statuses {
            by_id.entry(snap.server_id.clone()).or_default().0 = Some(snap);
        }

        if by_id.is_empty() {
            if panel.loading {
                body = body.child(panel_message("確認中…", theme));
            } else {
                body = body.child(panel_message("対象の言語サーバーがありません", theme));
            }
            return body.into_any_element();
        }

        let is_local = matches!(source, LspPanelSource::Local { .. });
        let root_path = source.root().to_path_buf();
        let home = self.lsp_home();
        let catalog_specs = if is_local {
            catalog::load_catalog(&home, Some(&root_path))
        } else {
            Vec::new()
        };
        let expand_thread_key = self
            .panel_key()
            .unwrap_or_else(|| ThreadKey("lsp-panel".into()));

        let mut primary_rows = Vec::new();
        let mut other_rows = Vec::new();

        for (server_id, (snap, det)) in by_id {
            let matches_marker = catalog_specs.iter().any(|spec| {
                spec.id == server_id
                    && spec
                        .root_markers
                        .iter()
                        .any(|marker| root_path.join(marker).exists())
            });
            let is_relevant = snap.is_some()
                || matches_marker
                || det.is_some_and(|d| d.installed)
                || !is_local;
            let row = self.render_lsp_server_row(
                &server_id,
                snap,
                det,
                &expand_thread_key,
                theme,
                cx,
            );
            if is_relevant {
                primary_rows.push(row);
            } else {
                other_rows.push(row);
            }
        }

        if !primary_rows.is_empty() {
            body = body.child(panel_heading("このフォルダの言語サーバー", theme));
            for row in primary_rows {
                body = body.child(row);
            }
        } else {
            body = body.child(panel_message("起動中・一致するサーバーはありません", theme));
        }

        if !other_rows.is_empty() {
            body = body.child(panel_heading("その他のサーバー", theme));
            for row in other_rows {
                body = body.child(row);
            }
        }

        body.into_any_element()
    }

    fn render_lsp_server_row(
        &self,
        server_id: &str,
        snap: Option<&ServerStatusSnapshot>,
        det: Option<&ServerDetection>,
        expand_thread_key: &ThreadKey,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let display_name = snap
            .map(|s| s.display_name.clone())
            .or_else(|| det.map(|d| d.display_name.clone()))
            .unwrap_or_else(|| server_id.to_owned());
        let state = snap.map_or(ServerState::Stopped, |s| s.state);
        let progress_percent = snap.and_then(|s| s.progress_percent);
        let rss_bytes = snap.and_then(|s| s.rss_bytes);
        let source_kind = snap
            .map(|s| s.source_kind)
            .or_else(|| det.map(|d| d.source))
            .unwrap_or(ServerSourceKind::NotFound);
        let resolved_path = snap
            .and_then(|s| s.resolved_path.as_ref())
            .or_else(|| det.and_then(|d| d.resolved_path.as_ref()));
        let installed = det
            .map(|d| d.installed)
            .unwrap_or(source_kind != ServerSourceKind::NotFound);
        let can_install = det.is_some_and(|d| d.can_install);
        let busy = self.right_panel.lsp.busy_servers.contains(server_id);
        let running = matches!(
            state,
            ServerState::Starting | ServerState::Indexing | ServerState::Ready
        );
        let tone = server_state_tone(state, installed);
        let state_label = server_state_label(state, progress_percent, installed);
        let source_label = source_kind_label(source_kind);
        let path_tip = resolved_path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "見つかりませんでした".into());

        let has_stderr = snap.is_some_and(|s| s.last_error.is_some() || !s.stderr_tail.is_empty());
        let expand_key = (expand_thread_key.clone(), format!("lsp-stderr:{server_id}"));
        let stderr_open = has_stderr && self.right_panel.expanded.contains(&expand_key);

        let sid = server_id.to_owned();
        let selector_name = format!("lsp-server-{server_id}");
        let selector_dot = format!("lsp-dot-{server_id}");
        let selector_rss = format!("lsp-rss-{server_id}");
        let selector_stderr = format!("lsp-stderr-body-{server_id}");

        let header = div()
            .flex()
            .items_center()
            .gap(theme::SP_2)
            .w_full()
            .min_w_0()
            .child(
                div()
                    .debug_selector(move || selector_dot.clone())
                    .flex_shrink_0()
                    .child(theme::dot(theme.status_bar(tone))),
            )
            .child(
                theme::single_line(display_name)
                    .flex_1()
                    .min_w_0()
                    .text_size(theme::TEXT_SM)
                    .text_color(rgb(theme.fg[0])),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(if state == ServerState::Failed {
                        theme.danger
                    } else {
                        theme.fg[1]
                    }))
                    .child(state_label),
            );

        let meta_row = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(theme::SP_2)
            .text_size(theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[2]))
            .child(
                div()
                    .id(SharedString::from(format!("lsp-src-{server_id}")))
                    .tooltip(theme::tooltip(path_tip))
                    .child(source_label),
            )
            .when_some(rss_bytes, |row, bytes| {
                row.child(
                    div()
                        .debug_selector(move || selector_rss.clone())
                        .text_color(rgb(theme.fg[1]))
                        .child(format_rss_mib(bytes)),
                )
            })
            .when_some(snap.and_then(|s| s.progress_title.as_ref()), |row, title| {
                row.child(theme::single_line(title.clone()).min_w_0())
            });

        let mut actions = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(theme::SP_1)
            .flex_shrink_0();
        if running {
            let sid_restart = sid.clone();
            let sid_stop = sid.clone();
            actions = actions
                .child(
                    ui::compact_button(
                        SharedString::from(format!("lsp-restart-{server_id}")),
                        "再起動",
                        ButtonVariant::Secondary,
                        false,
                        !busy,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.control_lsp_server(sid_restart.clone(), ServerAction::Restart, cx);
                    })),
                )
                .child(
                    ui::compact_button(
                        SharedString::from(format!("lsp-stop-{server_id}")),
                        "停止",
                        ButtonVariant::Ghost,
                        false,
                        !busy,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.control_lsp_server(sid_stop.clone(), ServerAction::Stop, cx);
                    })),
                );
        } else if installed {
            let sid_start = sid.clone();
            actions = actions.child(
                ui::compact_button(
                    SharedString::from(format!("lsp-start-{server_id}")),
                    "起動",
                    ButtonVariant::Secondary,
                    false,
                    !busy,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.control_lsp_server(sid_start.clone(), ServerAction::Start, cx);
                })),
            );
        } else if can_install {
            let sid_install = sid.clone();
            actions = actions.child(
                ui::compact_button(
                    SharedString::from(format!("lsp-install-{server_id}")),
                    "導入",
                    ButtonVariant::Secondary,
                    false,
                    !busy,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.install_lsp_server_action(sid_install.clone(), LspInstallAction::Install, cx);
                })),
            );
        }
        if source_kind == ServerSourceKind::Managed && can_install {
            let sid_update = sid.clone();
            actions = actions.child(
                ui::compact_button(
                    SharedString::from(format!("lsp-update-{server_id}")),
                    "更新",
                    ButtonVariant::Ghost,
                    false,
                    !busy,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.install_lsp_server_action(sid_update.clone(), LspInstallAction::Update, cx);
                })),
            );
        }

        let stderr_toggle = has_stderr.then(|| {
            let toggle = ui::button_shell(
                SharedString::from(format!("lsp-stderr-toggle-{server_id}")),
                ButtonVariant::Ghost,
                false,
                true,
                theme,
            )
            .debug_selector({
                let sid = server_id.to_owned();
                move || format!("lsp-stderr-toggle-{sid}")
            })
            .h(theme::CONTROL_SM_H)
            .gap(theme::SP_1)
            .child(ui::animated_disclosure_icon(
                stderr_open,
                px(12.),
                theme.fg[1],
            ))
            .child(
                div()
                    .text_size(theme::TEXT_MICRO)
                    .text_color(rgb(theme.fg[1]))
                    .child("ログ"),
            );
            expandable_panel_row(toggle, expand_key.clone(), cx)
        });

        let stderr_body = (stderr_open).then(|| {
            let mut lines = Vec::new();
            if let Some(err) = snap.and_then(|s| s.last_error.as_ref()) {
                lines.push(err.clone());
            }
            if let Some(tail) = snap.map(|s| &s.stderr_tail) {
                lines.extend(tail.iter().cloned());
            }
            div()
                .debug_selector(move || selector_stderr.clone())
                .w_full()
                .min_w_0()
                .p(theme::SP_2)
                .rounded(theme::R_MD)
                .bg(rgb(theme.bg[2]))
                .font_family(theme::font_mono())
                .text_size(theme::TEXT_MICRO)
                .text_color(rgb(theme.fg[1]))
                .children(lines.into_iter().map(|line| div().min_w_0().child(line)))
        });

        div()
            .id(SharedString::from(format!("lsp-row-{server_id}")))
            .debug_selector(move || selector_name.clone())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(theme::SP_1)
            .px(theme::SP_2)
            .py(theme::SP_2)
            .rounded(theme::R_MD)
            .border_1()
            .border_color(rgb(theme.line))
            .bg(rgb(theme.card))
            .child(header)
            .child(meta_row)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::SP_2)
                    .child(actions)
                    .children(stderr_toggle),
            )
            .children(stderr_body)
            .into_any_element()
    }
}

/// Keep `RightPanel` helper free of unused import warnings.
#[allow(dead_code)]
fn _touch_right_panel(_: &RightPanel) {}
