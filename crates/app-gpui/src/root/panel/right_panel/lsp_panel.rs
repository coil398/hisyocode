//! Right-panel LSP status/control tab and shared lazy `LspPool` backend.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{AnyElement, App, ClickEvent, ClipboardItem, Context, SharedString, div, rgb};
use hisyocode_core::agent::location::Location;
use hisyocode_core::lsp::{
    LspPool, LspPoolConfig, LspProvenance, ServerAction, ServerDetection, ServerSourceKind,
    ServerState, ServerStatusSnapshot, catalog, manager,
};
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::ui_prefs::LspPrefs;

use crate::remote::{LspInstallAction, RemoteAgent, RemoteThread};
use crate::root::RootView;
use crate::root::preview::code_reader::lsp_ui::{LspBadgeInfo, LspCatalogCache, LspQueryContext};
use crate::theme::{self, StatusTone, Theme};
use crate::ui::{self, ButtonVariant, Icon};

use super::rows::{expandable_panel_row, panel_heading, panel_message, panel_scroll};
use super::{PanelTab, RightPanel};

const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// One background `refresh_lsp_status` result. `detected` is `None` when the cached
/// detection was still valid; `generation` is the pool generation read before the snapshot.
struct LspRefresh {
    statuses: Vec<ServerStatusSnapshot>,
    detected: Option<Vec<ServerDetection>>,
    generation: Option<u64>,
}

/// Cloneable handle to the lazy per-window `LspPool`.
/// `pool` stays uninitialized until a server actually needs to start or handle a query.
#[derive(Clone, Default)]
pub(in crate::root) struct LspBackend {
    pub(in crate::root) pool: Arc<OnceLock<LspPool>>,
    pub(in crate::root) prefs: Arc<Mutex<LspPrefs>>,
    pub(in crate::root) home: Arc<Mutex<Option<PathBuf>>>,
    /// Catalog snapshot computed off the UI thread; render paths only read it.
    pub(in crate::root) catalog: Arc<Mutex<Option<Arc<LspCatalogCache>>>>,
}

impl LspBackend {
    /// In-memory catalog snapshot for `root`, or `None` until the background refresh lands.
    pub(in crate::root) fn catalog_cache(&self, root: Option<&Path>) -> Option<Arc<LspCatalogCache>> {
        self.catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|cache| cache.is_for_root(root))
            .cloned()
    }

    pub(in crate::root) fn set_catalog_cache(&self, cache: Arc<LspCatalogCache>) {
        *self.catalog.lock().unwrap_or_else(|e| e.into_inner()) = Some(cache);
    }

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
    pub(in crate::root) fn root(&self) -> &Path {
        match self {
            Self::Local { root, .. } => root,
            Self::Remote { cwd, .. } => cwd,
        }
    }

    /// Key for the cached local `detect_servers_with_prefs` result. Remote sources return
    /// detections with every status RPC, so they have no separate cache key.
    fn detect_key(&self) -> Option<(Location, PathBuf)> {
        match self {
            Self::Local { root, location } => Some((location.clone(), root.clone())),
            Self::Remote { .. } => None,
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
    /// `(location, root)` that `detected` was computed for; `None` forces a re-detect.
    pub(in crate::root) detected_key: Option<(Location, PathBuf)>,
    /// Recompute the catalog snapshot on the next refresh (prefs / toml / focus changes).
    pub(in crate::root) catalog_dirty: bool,
    /// Last `LspPool::status_generation` mirrored into `statuses`.
    pub(in crate::root) status_generation: Option<u64>,
    /// Incremented per refresh; stale background results are dropped.
    pub(in crate::root) refresh_seq: u64,
    pub(in crate::root) last_selection_revision: Option<u64>,
    pub(in crate::root) loading: bool,
    pub(in crate::root) busy_servers: BTreeSet<String>,
    pub(in crate::root) checked_at: Option<Instant>,
    pub(in crate::root) error: Option<String>,
    pub(in crate::root) note: Option<String>,
    pub(in crate::root) badge_menu_open: bool,
    pub(in crate::root) was_window_active: bool,
    pub(in crate::root) last_project_root: Option<PathBuf>,
    pub(in crate::root) pending_command: Option<&'static str>,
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
        let root_path = self.source.as_ref().map(|s| s.root().to_path_buf());
        let cache = self.backend.catalog_cache(root_path.as_deref());
        let unapproved_command = |server_id: &str| {
            cache
                .as_ref()
                .and_then(|c| c.unapproved_commands.get(server_id).cloned())
        };
        let mut out = BTreeMap::new();
        for det in &self.detected {
            let project_cmd = unapproved_command(&det.server_id);
            let unapproved = project_cmd.is_some();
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
                    stderr_tail: Vec::new(),
                    skip_reason: det.skip_reason.clone(),
                    project_command_unapproved: unapproved,
                    project_command: project_cmd,
                    approval_root: unapproved.then(|| root_path.clone()).flatten(),
                },
            );
        }
        for snap in &self.statuses {
            let det = self.detected_for(&snap.server_id);
            let installed = det
                .map(|d| d.installed)
                .unwrap_or(snap.source_kind != ServerSourceKind::NotFound);
            let can_install = det.is_some_and(|d| d.can_install);
            let project_command = snap
                .project_command_unapproved
                .then(|| unapproved_command(&snap.server_id))
                .flatten();
            let approval_root = snap
                .project_command_unapproved
                .then(|| snap.root.clone());
            out.insert(
                snap.server_id.clone(),
                LspBadgeInfo {
                    server_id: snap.server_id.clone(),
                    display_name: snap.display_name.clone(),
                    state: snap.state,
                    progress_percent: snap
                        .install_progress
                        .as_ref()
                        .and_then(|p| p.percent.map(u32::from))
                        .or(snap.progress_percent),
                    installed,
                    can_install,
                    source: snap.source_kind,
                    last_error: snap.last_error.clone(),
                    stderr_tail: snap.stderr_tail.clone(),
                    skip_reason: snap
                        .skip_reason
                        .clone()
                        .or_else(|| det.and_then(|d| d.skip_reason.clone())),
                    project_command_unapproved: snap.project_command_unapproved,
                    project_command,
                    approval_root,
                },
            );
        }
        out
    }

    pub(in crate::root) fn running_count(&self) -> usize {
        self.statuses
            .iter()
            .filter(|s| {
                matches!(
                    s.state,
                    ServerState::Starting | ServerState::Indexing | ServerState::Ready
                )
            })
            .count()
    }

    pub(in crate::root) fn total_rss_bytes(&self) -> u64 {
        self.statuses
            .iter()
            .filter(|s| {
                matches!(
                    s.state,
                    ServerState::Starting | ServerState::Indexing | ServerState::Ready
                )
            })
            .filter_map(|s| s.rss_bytes)
            .sum()
    }

    pub(in crate::root) fn has_installing(&self) -> bool {
        self.statuses
            .iter()
            .any(|s| s.state == ServerState::Installing)
    }
}

pub(in crate::root) fn server_state_tone(state: ServerState, installed: bool) -> StatusTone {
    if !installed && state == ServerState::Stopped {
        return StatusTone::Idle;
    }
    match state {
        ServerState::Ready => StatusTone::Running,
        ServerState::Installing | ServerState::Starting | ServerState::Indexing => {
            StatusTone::Watching
        }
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
        ServerState::Installing => match progress_percent {
            Some(pct) => format!("導入中 {pct}%"),
            None => "導入中".into(),
        },
        ServerState::Starting => "起動中".into(),
        ServerState::Indexing => match progress_percent {
            Some(pct) => format!("読込中 {pct}%"),
            None => "読込中".into(),
        },
        ServerState::Failed => "失敗".into(),
        ServerState::Stopped => {
            if installed {
                "待機".into()
            } else {
                "未導入".into()
            }
        }
    }
}

pub(crate) fn source_kind_label(source: ServerSourceKind) -> &'static str {
    match source {
        ServerSourceKind::ProjectLocal => "プロジェクト",
        ServerSourceKind::SystemPath => "PATH",
        ServerSourceKind::Managed => "管理",
        ServerSourceKind::NotFound => "未導入",
    }
}

fn path_origin_hint(path: &Path) -> Option<&'static str> {
    let norm = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    if norm.contains("/.venv/") || norm.contains("/venv/") {
        Some(".venv")
    } else if norm.contains("/node_modules/") {
        Some("node_modules")
    } else {
        None
    }
}

/// Return `(badge_label, tooltip_path)` from `LspProvenance`, falling back to `ServerSourceKind`.
pub(crate) fn provenance_badge(
    provenance: Option<&LspProvenance>,
    fallback_source: ServerSourceKind,
    fallback_path: Option<&Path>,
) -> (String, String) {
    match provenance {
        Some(LspProvenance::Managed { path, .. }) => {
            ("管理".to_owned(), path.display().to_string())
        }
        Some(LspProvenance::ProjectLocal { path }) => {
            let label = path_origin_hint(path).unwrap_or("プロジェクト");
            (label.to_owned(), path.display().to_string())
        }
        Some(LspProvenance::External { path, manager, .. }) => {
            let label = if let Some(hint) = path_origin_hint(path) {
                hint.to_owned()
            } else {
                match manager.as_deref() {
                    Some("OS 標準 PATH") | None => "PATH".to_owned(),
                    Some(name) => name.to_owned(),
                }
            };
            (label, path.display().to_string())
        }
        None => {
            let label = fallback_path
                .and_then(path_origin_hint)
                .unwrap_or_else(|| source_kind_label(fallback_source));
            let tip = fallback_path
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "見つかりませんでした".into());
            (label.to_owned(), tip)
        }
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

    pub(crate) fn request_lsp_command(&mut self, command: &'static str) {
        self.right_panel.lsp.pending_command = Some(command);
    }

    pub(crate) fn lsp_project_root(&self) -> Option<PathBuf> {
        self.lsp_panel_source().map(|s| s.root().to_path_buf())
    }

    pub(crate) fn lsp_running_pool(&self) -> Option<LspPool> {
        self.right_panel.lsp.backend.pool_if_running().cloned()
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

    pub(in crate::root) fn approve_project_command_callback(
        &self,
        cx: &mut Context<Self>,
    ) -> Rc<dyn Fn(PathBuf, String, String, &mut App)> {
        let weak = cx.weak_entity();
        Rc::new(move |root_path, server_id, command, cx: &mut App| {
            let _ = weak.update(cx, |root, cx| {
                root.approve_project_lsp_command(root_path, server_id, command, cx);
            });
        })
    }

    pub(in crate::root) fn lsp_badge_for_path(&self, path: &Path) -> Option<LspBadgeInfo> {
        let panel = &self.right_panel.lsp;
        let project_root = self.lsp_panel_source().map(|s| s.root().to_path_buf());
        // Only the off-thread catalog snapshot is read here; no filesystem access.
        let cache = panel.backend.catalog_cache(project_root.as_deref())?;
        let spec = cache.spec_for_path(path)?.clone();
        let resolved_root = cache.root.as_deref();
        let project_cmd = cache.unapproved_commands.get(&spec.id).cloned();
        let cmd_unapproved = project_cmd.is_some();
        if let Some(snap) = panel.status_for(&spec.id) {
            let det = panel.detected_for(&spec.id);
            let installed = det
                .map(|d| d.installed)
                .unwrap_or(snap.source_kind != ServerSourceKind::NotFound);
            let can_install = det.map_or_else(|| spec.can_install(), |d| d.can_install);
            let unapproved = snap.project_command_unapproved || cmd_unapproved;
            return Some(LspBadgeInfo {
                server_id: spec.id,
                display_name: snap.display_name.clone(),
                state: snap.state,
                progress_percent: snap
                    .install_progress
                    .as_ref()
                    .and_then(|p| p.percent.map(u32::from))
                    .or(snap.progress_percent),
                installed,
                can_install,
                source: snap.source_kind,
                last_error: snap.last_error.clone(),
                stderr_tail: snap.stderr_tail.clone(),
                skip_reason: snap
                    .skip_reason
                    .clone()
                    .or_else(|| det.and_then(|d| d.skip_reason.clone())),
                project_command_unapproved: unapproved,
                project_command: unapproved.then_some(project_cmd).flatten(),
                approval_root: unapproved
                    .then(|| resolved_root.map(Path::to_path_buf).unwrap_or_else(|| snap.root.clone())),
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
                stderr_tail: Vec::new(),
                skip_reason: det.skip_reason.clone(),
                project_command_unapproved: cmd_unapproved,
                project_command: cmd_unapproved.then_some(project_cmd).flatten(),
                approval_root: cmd_unapproved
                    .then(|| resolved_root.map(Path::to_path_buf))
                    .flatten(),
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
            stderr_tail: Vec::new(),
            skip_reason: None,
            project_command_unapproved: cmd_unapproved,
            project_command: cmd_unapproved.then_some(project_cmd).flatten(),
            approval_root: cmd_unapproved
                .then(|| resolved_root.map(Path::to_path_buf))
                .flatten(),
        })
    }

    /// Runs every frame, so it only compares integers unless the selection or focus changed.
    pub(in crate::root) fn refresh_lsp_on_focus_or_project_change(
        &mut self,
        active: bool,
        cx: &mut Context<Self>,
    ) {
        let panel = &mut self.right_panel.lsp;
        let focus_changed = active != panel.was_window_active;
        let revision_changed = panel.last_selection_revision != Some(self.selection_revision);
        if !focus_changed && !revision_changed {
            return;
        }
        panel.last_selection_revision = Some(self.selection_revision);
        let became_active = active && !panel.was_window_active;
        panel.was_window_active = active;
        if became_active {
            // `.hisyocode/lsp.toml` may have been edited outside the app.
            panel.catalog_dirty = true;
        }
        let project_root = self.lsp_panel_source().map(|s| s.root().to_path_buf());
        let project_changed = self.note_lsp_project_root(project_root, cx);
        if became_active || project_changed {
            self.sync_lsp_config();
            if self.right_panel.lsp.backend.pool_if_running().is_some() {
                self.right_panel.lsp.backend.refresh_open_files_mtime(cx);
            }
        }
    }

    /// Record the LSP project root and hand the new query context to Pop-out when it changed.
    fn note_lsp_project_root(&mut self, project_root: Option<PathBuf>, cx: &mut Context<Self>) -> bool {
        if project_root == self.right_panel.lsp.last_project_root {
            return false;
        }
        self.right_panel.lsp.last_project_root = project_root;
        self.right_panel.lsp.badge_menu_open = false;
        if self.popout_open() {
            let ctx = self.lsp_query_context();
            if let Some(handle) = self.right_panel.popout.active.as_ref() {
                handle.reader.update(cx, |store, _| {
                    store.set_lsp_context(ctx);
                });
            }
        }
        true
    }

    pub(in crate::root) fn notify_lsp_on_open(
        &mut self,
        path: &Path,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        self.sync_lsp_config();
        let backend = self.right_panel.lsp.backend.clone();
        let prefs = backend.current_prefs();
        if prefs.start_mode != hisyocode_core::ui_prefs::LspStartMode::OnOpen {
            return;
        }
        let Some(LspPanelSource::Local { root, location }) = self.lsp_panel_source() else {
            return;
        };
        let cached = backend.catalog_cache(Some(&root));
        let home = self.lsp_home();
        let file_path = path.to_path_buf();
        let text = text.to_owned();
        cx.background_executor()
            .spawn(async move {
                let catalog = cached.unwrap_or_else(|| {
                    Arc::new(LspCatalogCache::compute(&home, Some(&root), &prefs))
                });
                let Some((spec, language_id)) = catalog.enabled_server_for_path(&file_path, &prefs)
                else {
                    return;
                };
                let server_id = spec.id.clone();
                let pool = backend.get_or_init_pool();
                let _ = pool
                    .ensure_open(
                        &root,
                        &location,
                        &server_id,
                        &file_path,
                        &text,
                        &language_id,
                    )
                    .await;
            })
            .detach();
    }

    pub(in crate::root) fn sync_lsp_panel(&mut self, cx: &mut Context<Self>) {
        if let Some(command) = self.right_panel.lsp.pending_command.take() {
            match command {
                "lsp.restart" => self.restart_active_or_project_lsp(cx),
                "lsp.stopAll" => self.stop_all_lsp_servers(cx),
                _ => {}
            }
        }
        #[cfg(test)]
        if self.right_panel.lsp.test_override {
            return;
        }
        // The settings page reads LSP state on its own, so the panel stays idle behind it.
        let overlay_open = self.settings.open || self.usage_page.open;
        let tab_open = !overlay_open && self.panel_tab() == Some(PanelTab::Lsp);
        let popout_open = self.popout_open();
        let want_badge = !overlay_open && (self.file_preview_visible() || popout_open);
        if !tab_open && !want_badge {
            return;
        }
        let source = self.lsp_panel_source();
        if self.right_panel.lsp.source != source {
            let panel = &mut self.right_panel.lsp;
            panel.source = source.clone();
            panel.statuses.clear();
            panel.detected.clear();
            panel.detected_key = None;
            panel.status_generation = None;
            panel.checked_at = None;
            panel.error = None;
            panel.note = None;
            panel.badge_menu_open = false;
            // Drop any in-flight result for the previous source.
            panel.refresh_seq += 1;
            panel.loading = false;
            self.note_lsp_project_root(source.as_ref().map(|s| s.root().to_path_buf()), cx);
        }
        let Some(source) = source else {
            return;
        };
        let panel = &mut self.right_panel.lsp;
        if panel.loading {
            return;
        }
        let detect_missing = source
            .detect_key()
            .is_some_and(|key| panel.detected_key.as_ref() != Some(&key));
        if panel.checked_at.is_none()
            || panel.catalog_dirty
            || detect_missing
            || panel.backend.catalog_cache(Some(source.root())).is_none()
        {
            let remote_agent = self.lsp_remote_agent(&source);
            self.refresh_lsp_status(source, remote_agent, false, tab_open, cx);
            return;
        }
        // Mirror in-memory pool transitions only when the pool reports a new generation.
        if let LspPanelSource::Local { root, location } = &source {
            if let Some(pool) = panel.backend.pool_if_running() {
                let generation = pool.status_generation();
                if panel.status_generation != Some(generation) {
                    panel.status_generation = Some(generation);
                    let mut statuses = pool.status_for_project(root, location);
                    for snap in &mut statuses {
                        if snap.rss_bytes.is_none() {
                            snap.rss_bytes = panel
                                .statuses
                                .iter()
                                .find(|prev| {
                                    prev.root == snap.root
                                        && prev.server_id == snap.server_id
                                        && prev.state == snap.state
                                })
                                .and_then(|prev| prev.rss_bytes);
                        }
                    }
                    if panel.statuses != statuses {
                        panel.statuses = statuses;
                        self.publish_lsp_badges(cx);
                    }
                }
            }
        }
        // RSS is shown only in the tab, and only running or installing servers change it.
        let panel = &self.right_panel.lsp;
        if tab_open
            && (panel.running_count() > 0 || panel.has_installing())
            && panel.checked_at.is_some_and(|at| at.elapsed() >= POLL_INTERVAL)
        {
            let remote_agent = self.lsp_remote_agent(&source);
            self.refresh_lsp_status(source, remote_agent, false, true, cx);
        }
    }

    fn lsp_remote_agent(&self, source: &LspPanelSource) -> Option<RemoteAgent> {
        match source {
            LspPanelSource::Remote { thread, .. } => self.panel_remote_agent(thread),
            LspPanelSource::Local { .. } => None,
        }
    }

    /// Push the current badges to Pop-out and repaint whichever view shows LSP state.
    fn publish_lsp_badges(&mut self, cx: &mut Context<Self>) {
        if self.popout_open() {
            if let Some(handle) = self.right_panel.popout.active.as_ref() {
                let reader = handle.reader.clone();
                let badges = self.right_panel.lsp.badge_map();
                reader.update(cx, |store, cx| {
                    store.set_lsp_badges(badges, cx);
                });
            }
        }
        if self.panel_tab() == Some(PanelTab::Lsp) {
            self.notify_right_panel(cx);
        } else if self.file_preview_visible() {
            cx.notify();
        }
    }

    /// Drop cached detection and catalog so the next visible sync recomputes them off-thread.
    /// Call after installs, prefs changes, approvals, and `servers.toml` / `lsp.toml` edits.
    pub(crate) fn invalidate_lsp_cache(&mut self) {
        let panel = &mut self.right_panel.lsp;
        panel.detected_key = None;
        panel.catalog_dirty = true;
        panel.checked_at = None;
        if panel.loading {
            panel.refresh_seq += 1;
            panel.loading = false;
        }
    }

    /// `(detection cached, catalog dirty, loading)` for tests outside `crate::root`.
    #[cfg(test)]
    pub(crate) fn lsp_cache_state_for_test(&self) -> (bool, bool, bool) {
        let panel = &self.right_panel.lsp;
        (panel.detected_key.is_some(), panel.catalog_dirty, panel.loading)
    }

    #[cfg(test)]
    pub(crate) fn seed_lsp_detection_for_test(&mut self, root: PathBuf) {
        let panel = &mut self.right_panel.lsp;
        panel.detected_key = Some((Location::Native, root));
        panel.catalog_dirty = false;
        panel.checked_at = Some(Instant::now());
    }

    pub(in crate::root) fn force_refresh_lsp_panel(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.lsp_panel_source() else {
            return;
        };
        let remote_agent = self.lsp_remote_agent(&source);
        let include_rss = self.panel_tab() == Some(PanelTab::Lsp)
            || (self.settings.open && self.settings.page() == crate::settings::Page::Lsp);
        self.invalidate_lsp_cache();
        self.refresh_lsp_status(source, remote_agent, false, include_rss, cx);
    }

    fn refresh_lsp_status(
        &mut self,
        source: LspPanelSource,
        remote_agent: Option<RemoteAgent>,
        include_versions: bool,
        include_rss: bool,
        cx: &mut Context<Self>,
    ) {
        self.sync_lsp_config();
        let home = self.lsp_home();
        let prefs = self.fill.prefs.lsp.clone();
        let panel = &mut self.right_panel.lsp;
        let pool_opt = panel.backend.pool_if_running().cloned();
        let detect_key = source.detect_key();
        let need_detect = detect_key.is_some() && panel.detected_key != detect_key;
        let need_catalog =
            panel.catalog_dirty || panel.backend.catalog_cache(Some(source.root())).is_none();
        panel.catalog_dirty = false;
        panel.refresh_seq += 1;
        let seq = panel.refresh_seq;
        panel.loading = true;
        cx.spawn(async move |view, cx| {
            let query_source = source.clone();
            let (catalog, result) = cx
                .background_executor()
                .spawn(async move {
                    let catalog = need_catalog.then(|| {
                        Arc::new(LspCatalogCache::compute(
                            &home,
                            Some(query_source.root()),
                            &prefs,
                        ))
                    });
                    let result: Result<LspRefresh, String> = match query_source {
                        LspPanelSource::Local { root, location } => {
                            let generation = pool_opt.as_ref().map(LspPool::status_generation);
                            let statuses = pool_opt
                                .map(|pool| {
                                    if include_rss {
                                        pool.status_for_project_with_rss(&root, &location)
                                    } else {
                                        pool.status_for_project(&root, &location)
                                    }
                                })
                                .unwrap_or_default();
                            let detected = need_detect.then(|| {
                                manager::detect_servers_with_prefs(
                                    &home,
                                    Some(&root),
                                    &location,
                                    &prefs,
                                    include_versions,
                                )
                            });
                            Ok(LspRefresh {
                                statuses,
                                detected,
                                generation,
                            })
                        }
                        LspPanelSource::Remote {
                            thread,
                            cwd,
                            location,
                            ..
                        } => remote_agent
                            .ok_or_else(|| "接続先が見つかりません".to_owned())
                            .and_then(|agent| {
                                agent.lsp_status(
                                    &cwd,
                                    &location,
                                    Some(thread.thread.0.as_str()),
                                    include_versions,
                                )
                            })
                            .map(|res| LspRefresh {
                                statuses: res.servers,
                                detected: Some(res.detected),
                                generation: None,
                            }),
                    };
                    (catalog, result)
                })
                .await;
            let _ = view.update(cx, |root, cx| {
                let panel = &mut root.right_panel.lsp;
                if panel.refresh_seq != seq {
                    return;
                }
                panel.loading = false;
                if panel.source.as_ref() != Some(&source) {
                    return;
                }
                panel.checked_at = Some(Instant::now());
                let mut changed = false;
                if let Some(catalog) = catalog {
                    panel.backend.set_catalog_cache(catalog);
                    changed = true;
                }
                match result {
                    Ok(refresh) => {
                        if let Some(detected) = refresh.detected {
                            changed |= panel.detected != detected;
                            panel.detected = detected;
                            panel.detected_key = detect_key;
                        }
                        if refresh.generation.is_some() {
                            panel.status_generation = refresh.generation;
                        }
                        changed |= panel.statuses != refresh.statuses || panel.error.is_some();
                        panel.statuses = refresh.statuses;
                        panel.error = None;
                    }
                    Err(err) => {
                        changed |= panel.error.as_deref() != Some(err.as_str());
                        panel.error = Some(err);
                    }
                }
                if changed {
                    root.publish_lsp_badges(cx);
                }
            });
        })
        .detach();
    }

    pub(in crate::root) fn restart_active_or_project_lsp(&mut self, cx: &mut Context<Self>) {
        if let Some(file) = self.file_view().map(|f| f.path.clone()) {
            if let Some(badge) = self.lsp_badge_for_path(&file) {
                self.control_lsp_server(badge.server_id, ServerAction::Restart, cx);
                return;
            }
        }
        let running_ids: Vec<String> = self
            .right_panel
            .lsp
            .statuses
            .iter()
            .filter(|s| {
                matches!(
                    s.state,
                    ServerState::Starting | ServerState::Indexing | ServerState::Ready
                )
            })
            .map(|s| s.server_id.clone())
            .collect();
        for sid in running_ids {
            self.control_lsp_server(sid, ServerAction::Restart, cx);
        }
    }

    pub(in crate::root) fn stop_all_lsp_servers(&mut self, cx: &mut Context<Self>) {
        let source = self.lsp_panel_source();
        let remote_agent = match &source {
            Some(LspPanelSource::Remote { thread, .. }) => self.panel_remote_agent(thread),
            _ => None,
        };
        let backend = self.right_panel.lsp.backend.clone();
        self.right_panel.lsp.error = None;
        self.right_panel.lsp.note = None;
        self.notify_right_panel(cx);
        cx.spawn(async move |view, cx| {
            let res: Result<Option<Vec<ServerStatusSnapshot>>, String> = cx
                .background_executor()
                .spawn(async move {
                    match source {
                        Some(LspPanelSource::Remote {
                            thread,
                            cwd,
                            location,
                            ..
                        }) => {
                            let agent = remote_agent
                                .ok_or_else(|| "接続先が見つかりません".to_owned())?;
                            agent
                                .lsp_control(
                                    &cwd,
                                    &location,
                                    Some(thread.thread.0.as_str()),
                                    "",
                                    ServerAction::StopAll,
                                )
                                .map(Some)
                        }
                        Some(LspPanelSource::Local { root, location }) => {
                            if let Some(pool) = backend.pool_if_running() {
                                pool.stop_all().await;
                                Ok(Some(pool.status_for_project(&root, &location)))
                            } else {
                                Ok(None)
                            }
                        }
                        None => {
                            if let Some(pool) = backend.pool_if_running() {
                                pool.stop_all().await;
                            }
                            Ok(None)
                        }
                    }
                })
                .await;
            let _ = view.update(cx, |root, cx| {
                let panel = &mut root.right_panel.lsp;
                panel.busy_servers.clear();
                match res {
                    Ok(Some(statuses)) => {
                        panel.statuses = statuses;
                        panel.note = Some("言語サーバーをすべて停止しました".into());
                        panel.checked_at = Some(Instant::now());
                    }
                    Ok(None) => {
                        panel.statuses.clear();
                        panel.note = Some("言語サーバーをすべて停止しました".into());
                    }
                    Err(err) => {
                        panel.error = Some(format!(
                            "言語サーバーを停止できませんでした: {err}"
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

    pub(in crate::root) fn cancel_lsp_install(
        &mut self,
        server_id: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(LspPanelSource::Local { location, .. }) = self.lsp_panel_source() {
            if let Some(pool) = self.right_panel.lsp.backend.pool_if_running() {
                pool.cancel_install(&location, &server_id);
            }
        }
        self.right_panel.lsp.busy_servers.remove(&server_id);
        self.right_panel.lsp.note = Some(format!("{server_id} の導入を中止しました"));
        self.right_panel.lsp.checked_at = None;
        self.notify_right_panel(cx);
        if self.file_preview_visible() {
            cx.notify();
        }
    }

    pub(in crate::root) fn toggle_project_lsp_server(
        &mut self,
        root_path: PathBuf,
        server_id: String,
        cx: &mut Context<Self>,
    ) {
        let key = root_path.to_string_lossy().into_owned();
        let entry = self
            .fill
            .prefs
            .lsp
            .disabled_project_servers
            .entry(key.clone())
            .or_default();
        let now_disabled = if let Some(pos) = entry.iter().position(|id| id == &server_id) {
            entry.remove(pos);
            false
        } else {
            entry.push(server_id.clone());
            true
        };
        if entry.is_empty() {
            self.fill.prefs.lsp.disabled_project_servers.remove(&key);
        }
        self.sync_lsp_config();
        self.last_error = self.save_ui_preferences().err();
        self.invalidate_lsp_cache();
        if now_disabled
            && self.right_panel.lsp.status_for(&server_id).is_some_and(|s| {
                matches!(
                    s.state,
                    ServerState::Starting | ServerState::Indexing | ServerState::Ready
                )
            })
        {
            self.control_lsp_server(server_id, ServerAction::Stop, cx);
        }
        self.notify_right_panel(cx);
        cx.notify();
    }

    pub(in crate::root) fn approve_project_lsp_command(
        &mut self,
        root_path: PathBuf,
        server_id: String,
        command: String,
        cx: &mut Context<Self>,
    ) {
        let root_key = root_path.to_string_lossy().into_owned();
        let approval_key = catalog::project_command_approval_key(&server_id, &command);
        let list = self
            .fill
            .prefs
            .lsp
            .approved_project_commands
            .entry(root_key)
            .or_default();
        if !list.iter().any(|entry| entry == &approval_key) {
            list.push(approval_key);
        }
        self.sync_lsp_config();
        self.last_error = self.save_ui_preferences().err();
        self.invalidate_lsp_cache();
        self.control_lsp_server(server_id, ServerAction::Restart, cx);
        self.notify_right_panel(cx);
        cx.notify();
    }

    pub(in crate::root) fn control_lsp_server(
        &mut self,
        server_id: String,
        action: ServerAction,
        cx: &mut Context<Self>,
    ) {
        if action == ServerAction::StopAll {
            self.stop_all_lsp_servers(cx);
            return;
        }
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
            ServerAction::StopAll => "すべて停止",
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
                        LspPanelSource::Remote {
                            thread,
                            cwd,
                            location,
                            ..
                        } => {
                            let agent = remote_agent
                                .ok_or_else(|| "接続先が見つかりません".to_owned())?;
                            agent
                                .lsp_control(
                                    &cwd,
                                    &location,
                                    Some(thread.thread.0.as_str()),
                                    &sid,
                                    action,
                                )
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
                if root.popout_open() {
                    if let Some(handle) = root.right_panel.popout.active.as_ref() {
                        let badges = root.right_panel.lsp.badge_map();
                        handle.reader.update(cx, |store, cx| {
                            store.set_lsp_badges(badges, cx);
                        });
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
        let backend = self.right_panel.lsp.backend.clone();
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
                            LspInstallAction::Install => {
                                if let Some(pool) = backend.pool_if_running() {
                                    pool.clear_install_failure(&location, &sid);
                                }
                                manager::install_server(&sid, &home, &location)
                                    .map(|p| format!("{sid} を導入しました ({})", p.display()))
                                    .map_err(|e| e.to_string())
                            }
                            LspInstallAction::Update => {
                                if let Some(pool) = backend.pool_if_running() {
                                    return pool
                                        .hot_swap_update(location, sid.clone(), None, None)
                                        .await
                                        .map(|p| {
                                            format!("{sid} を更新しました ({})", p.display())
                                        })
                                        .map_err(|e| e.to_string());
                                }
                                manager::update_server(&sid, &home, &location)
                                    .map(|p| format!("{sid} を更新しました ({})", p.display()))
                                    .map_err(|e| e.to_string())
                            }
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
                    }
                    Err(err) => {
                        panel.error = Some(format!("{server_id} を{verb}できませんでした: {err}"));
                    }
                }
                root.invalidate_lsp_cache();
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
        let Some(source) = self
            .lsp_panel_source()
            .or_else(|| self.right_panel.lsp.source.clone())
        else {
            return body
                .child(panel_message("作業フォルダを選んでください", theme))
                .into_any_element();
        };
        let panel = &self.right_panel.lsp;
        let loc_label = source.location_label();
        let root_display = source.root().display().to_string();
        let running_count = panel.running_count();
        let total_rss = panel.total_rss_bytes();
        let summary_text = if running_count > 0 && total_rss > 0 {
            format!("{running_count} 件稼働 · {}", format_rss_mib(total_rss))
        } else if running_count > 0 {
            format!("{running_count} 件稼働")
        } else if panel.has_installing() {
            "導入中".into()
        } else {
            "稼働中なし".into()
        };
        let can_stop_all = running_count > 0
            || panel.has_installing()
            || panel.backend.pool_if_running().is_some();

        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(theme::SP_1)
                .pt(theme::SP_2)
                .pb(theme::SP_1)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(theme::SP_2)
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
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(theme::SP_2)
                        .child(
                            div()
                                .debug_selector(|| "lsp-panel-summary".into())
                                .text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[1]))
                                .child(summary_text),
                        )
                        .child(
                            ui::compact_button(
                                "lsp-panel-stop-all",
                                "すべて停止",
                                ButtonVariant::Ghost,
                                false,
                                can_stop_all,
                                theme,
                            )
                            .debug_selector(|| "lsp-panel-stop-all".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.stop_all_lsp_servers(cx);
                            })),
                        ),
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
        let catalog = if is_local {
            panel.backend.catalog_cache(Some(&root_path))
        } else {
            None
        };
        let expand_thread_key = self
            .panel_key()
            .unwrap_or_else(|| ThreadKey("lsp-panel".into()));

        let mut primary_rows = Vec::new();
        let mut other_rows = Vec::new();

        for (server_id, (snap, det)) in by_id {
            let matches_marker = catalog
                .as_ref()
                .is_some_and(|c| c.matched_server_ids.contains(&server_id));
            let is_relevant = snap.is_some()
                || matches_marker
                || det.is_some_and(|d| d.installed)
                || !is_local;
            let row = self.render_lsp_server_row(
                &root_path,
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

    #[allow(clippy::too_many_arguments)]
    fn render_lsp_server_row(
        &self,
        root_path: &Path,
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
        let progress_percent = snap
            .and_then(|s| s.install_progress.as_ref().and_then(|p| p.percent.map(u32::from)))
            .or_else(|| snap.and_then(|s| s.progress_percent));
        let rss_bytes = snap.and_then(|s| s.rss_bytes);
        let source_kind = snap
            .map(|s| s.source_kind)
            .or_else(|| det.map(|d| d.source))
            .unwrap_or(ServerSourceKind::NotFound);
        let resolved_path = snap
            .and_then(|s| s.resolved_path.as_deref())
            .or_else(|| det.and_then(|d| d.resolved_path.as_deref()));
        let provenance = snap
            .and_then(|s| s.provenance.as_ref())
            .or_else(|| det.and_then(|d| d.provenance.as_ref()));
        let (prov_label, prov_tip) = provenance_badge(provenance, source_kind, resolved_path);
        let installed = det
            .map(|d| d.installed)
            .unwrap_or(source_kind != ServerSourceKind::NotFound);
        let can_install = det.is_some_and(|d| d.can_install);
        let skip_reason = snap
            .and_then(|s| s.skip_reason.as_deref())
            .or_else(|| det.and_then(|d| d.skip_reason.as_deref()));
        let busy = self.right_panel.lsp.busy_servers.contains(server_id);
        let running = matches!(
            state,
            ServerState::Starting | ServerState::Indexing | ServerState::Ready
        );
        let installing = state == ServerState::Installing;
        let tone = server_state_tone(state, installed);
        let state_label = server_state_label(state, progress_percent, installed);

        let root_key = root_path.to_string_lossy();
        let project_enabled = !self
            .fill
            .prefs
            .lsp
            .disabled_project_servers
            .get(root_key.as_ref())
            .is_some_and(|list| list.iter().any(|id| id == server_id));

        let mut log_lines = Vec::new();
        if let Some(err) = snap.and_then(|s| s.last_error.as_ref()) {
            log_lines.push(err.clone());
        }
        if let Some(tail) = snap.map(|s| &s.stderr_tail) {
            log_lines.extend(tail.iter().cloned());
        }
        let has_stderr = !log_lines.is_empty();
        let expand_key = (expand_thread_key.clone(), format!("lsp-stderr:{server_id}"));
        let stderr_open = has_stderr && self.right_panel.expanded.contains(&expand_key);

        let sid = server_id.to_owned();
        let selector_name = format!("lsp-server-{server_id}");
        let selector_dot = format!("lsp-dot-{server_id}");
        let selector_rss = format!("lsp-rss-{server_id}");
        let selector_prov = format!("lsp-prov-{server_id}");
        let selector_stderr = format!("lsp-stderr-body-{server_id}");
        let selector_copy = format!("lsp-stderr-copy-{server_id}");
        let selector_toggle = format!("lsp-project-toggle-{server_id}");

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
                theme::single_line(display_name.clone())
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
            )
            .child({
                let root_for_toggle = root_path.to_path_buf();
                let sid_for_toggle = sid.clone();
                ui::toggle_switch(
                    SharedString::from(selector_toggle.clone()),
                    &display_name,
                    project_enabled,
                    theme,
                )
                .debug_selector(move || selector_toggle.clone())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.toggle_project_lsp_server(
                        root_for_toggle.clone(),
                        sid_for_toggle.clone(),
                        cx,
                    );
                }))
            });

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
                    .debug_selector(move || selector_prov.clone())
                    .px(theme::SP_1)
                    .rounded(theme::R_SM)
                    .bg(rgb(theme.bg[2]))
                    .text_color(rgb(theme.fg[1]))
                    .tooltip(theme::tooltip(prov_tip))
                    .child(prov_label),
            )
            .when_some(rss_bytes, |row, bytes| {
                row.child(
                    div()
                        .debug_selector(move || selector_rss.clone())
                        .text_color(rgb(theme.fg[1]))
                        .child(format_rss_mib(bytes)),
                )
            })
            .when_some(
                snap.and_then(|s| s.progress_title.as_ref())
                    .or_else(|| {
                        snap.and_then(|s| {
                            s.install_progress.as_ref().and_then(|p| p.message.as_ref())
                        })
                    }),
                |row, title| row.child(theme::single_line(title.clone()).min_w_0()),
            );

        let skip_line = (!installed).then_some(skip_reason).flatten().map(|reason| {
            div()
                .text_size(theme::TEXT_MICRO)
                .text_color(rgb(theme.fg[2]))
                .child(reason.to_owned())
        });

        let mut actions = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(theme::SP_1)
            .flex_shrink_0();
        if installing {
            let sid_cancel = sid.clone();
            actions = actions.child(
                ui::compact_button(
                    SharedString::from(format!("lsp-cancel-{server_id}")),
                    "中止",
                    ButtonVariant::Secondary,
                    false,
                    true,
                    theme,
                )
                .debug_selector({
                    let id = server_id.to_owned();
                    move || format!("lsp-cancel-{id}")
                })
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.cancel_lsp_install(sid_cancel.clone(), cx);
                })),
            );
        } else if running {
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
                    root.install_lsp_server_action(
                        sid_install.clone(),
                        LspInstallAction::Install,
                        cx,
                    );
                })),
            );
        }
        if !installing && source_kind == ServerSourceKind::Managed && can_install {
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
                    root.install_lsp_server_action(
                        sid_update.clone(),
                        LspInstallAction::Update,
                        cx,
                    );
                })),
            );
        }
        if !installing && !running && det.is_some_and(|d| d.can_remove) {
            let sid_remove = sid.clone();
            actions = actions.child(
                ui::compact_button(
                    SharedString::from(format!("lsp-remove-{server_id}")),
                    "削除",
                    ButtonVariant::Ghost,
                    false,
                    !busy,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.install_lsp_server_action(
                        sid_remove.clone(),
                        LspInstallAction::Remove,
                        cx,
                    );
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
                gpui::px(12.),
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

        let stderr_body = stderr_open.then(|| {
            let copy_text = log_lines.join("\n");
            let sid_note = server_id.to_owned();
            div()
                .debug_selector(move || selector_stderr.clone())
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme::SP_1)
                .p(theme::SP_2)
                .rounded(theme::R_MD)
                .bg(rgb(theme.bg[2]))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .child(
                            ui::compact_button(
                                SharedString::from(selector_copy.clone()),
                                "コピー",
                                ButtonVariant::Ghost,
                                false,
                                true,
                                theme,
                            )
                            .debug_selector(move || selector_copy.clone())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                root.right_panel.lsp.note =
                                    Some(format!("{sid_note} のログをコピーしました"));
                                root.notify_right_panel(cx);
                            })),
                        ),
                )
                .child(
                    div()
                        .font_family(theme::font_mono())
                        .text_size(theme::TEXT_MICRO)
                        .text_color(rgb(theme.fg[1]))
                        .children(log_lines.into_iter().map(|line| div().min_w_0().child(line))),
                )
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
            .children(skip_line)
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
