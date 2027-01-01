//! Shared multi-server LSP pool running on a dedicated lightweight Tokio runtime thread.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{Notify, mpsc, oneshot};

use crate::agent::location::Location;
use crate::desktop::resources;
use crate::project::project_files;
use crate::terminal::ProjectDirectory;
use crate::text::file_view;
use crate::ui_prefs::{LspPrefs, LspStartMode};
use crate::watch::ProjectWatcher;

use super::LspError;
use super::catalog::{self, ServerSpec};
use super::client::{CancelToken, ClientStartArgs, DEFAULT_REQUEST_TIMEOUT, LspClient};
use super::manager;
use super::protocol::{LspHover, LspLocation, LspSymbol, ServerSourceKind, ServerState, ServerStatusSnapshot};
use super::transport::SpawnSpec;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LocationKey {
    Native,
    Wsl(String),
}

impl From<&Location> for LocationKey {
    fn from(loc: &Location) -> Self {
        match loc {
            Location::Native => Self::Native,
            Location::Wsl { distro } => Self::Wsl(distro.to_ascii_lowercase()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    root: PathBuf,
    location: LocationKey,
    server_id: String,
}

impl PoolKey {
    fn new(root: PathBuf, location: &Location, server_id: String) -> Self {
        Self {
            root,
            location: LocationKey::from(location),
            server_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerAction {
    Start,
    Restart,
    Stop,
}

#[derive(Debug, Clone)]
pub struct LspPoolConfig {
    pub start_mode: LspStartMode,
    pub idle_timeout: Duration,
    pub max_running: usize,
    pub request_timeout: Duration,
    pub disabled_servers: Vec<String>,
}

impl Default for LspPoolConfig {
    fn default() -> Self {
        Self {
            start_mode: LspStartMode::OnDemand,
            idle_timeout: Duration::from_secs(10 * 60),
            max_running: 3,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            disabled_servers: Vec::new(),
        }
    }
}

impl From<&LspPrefs> for LspPoolConfig {
    fn from(prefs: &LspPrefs) -> Self {
        Self {
            start_mode: prefs.start_mode,
            idle_timeout: Duration::from_secs(u64::from(prefs.idle_timeout_minutes) * 60),
            max_running: prefs.max_running,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            disabled_servers: prefs.disabled_servers.clone(),
        }
    }
}

enum PoolCommand {
    EnsureOpen {
        root: PathBuf,
        location: Location,
        server_id: String,
        path: PathBuf,
        text: String,
        language_id: String,
        reply: oneshot::Sender<Result<(), LspError>>,
    },
    ReloadOpen {
        root: PathBuf,
        location: Location,
        server_id: String,
        path: PathBuf,
        text: String,
        language_id: String,
        reply: oneshot::Sender<Result<(), LspError>>,
    },
    CloseDocument {
        root: PathBuf,
        location: Location,
        server_id: String,
        path: PathBuf,
    },
    GetClient {
        root: PathBuf,
        location: Location,
        server_id: String,
        allow_start: bool,
        reply: oneshot::Sender<Result<Arc<LspClient>, LspError>>,
    },
    FinishRequest {
        key: PoolKey,
    },
    Control {
        root: PathBuf,
        location: Location,
        server_id: String,
        action: ServerAction,
        reply: oneshot::Sender<Result<(), LspError>>,
    },
    UpdateConfig(LspPoolConfig),
    RegisterOverride(ServerSpec),
    RefreshMtime {
        reply: oneshot::Sender<usize>,
    },
    ShutdownAll {
        reply: oneshot::Sender<()>,
    },
}

struct ActiveGuard<'a> {
    pool: &'a LspPool,
    key: Option<PoolKey>,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.pool.release_client(key);
        }
    }
}

struct OpenFileMeta {
    language_id: String,
    mtime: Option<SystemTime>,
    len: u64,
}

struct PoolEntry {
    client: Arc<LspClient>,
    last_used: Instant,
    active_requests: usize,
    open_files: HashMap<PathBuf, OpenFileMeta>,
    wsl_rss: Option<u64>,
    last_rss_poll: Instant,
}

struct LspPoolInner {
    home: PathBuf,
    tx: mpsc::UnboundedSender<PoolCommand>,
    statuses: Arc<Mutex<HashMap<PoolKey, ServerStatusSnapshot>>>,
    config: Arc<Mutex<LspPoolConfig>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for LspPoolInner {
    fn drop(&mut self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        let sent = self.tx.send(PoolCommand::ShutdownAll { reply: reply_tx }).is_ok();
        // Avoid blocking_recv() panics when the last handle drops inside a Tokio runtime.
        if tokio::runtime::Handle::try_current().is_err() {
            if sent {
                let _ = reply_rx.blocking_recv();
            }
            if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = handle.join();
            }
        }
    }
}

/// Cloneable handle to the shared LSP pool. Safe to use from GPUI and `hisyocode-server`.
#[derive(Clone)]
pub struct LspPool {
    inner: Arc<LspPoolInner>,
}

impl LspPool {
    pub fn new(home: PathBuf, config: LspPoolConfig) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let statuses = Arc::new(Mutex::new(HashMap::new()));
        let shared_config = Arc::new(Mutex::new(config));
        let wake = Arc::new(Notify::new());

        let rt_home = home.clone();
        let rt_statuses = Arc::clone(&statuses);
        let rt_config = Arc::clone(&shared_config);
        let rt_wake = Arc::clone(&wake);
        let handle = std::thread::Builder::new()
            .name("hisyocode-lsp-rt".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        crate::dlog::err("lsp.rt.build", &err.to_string());
                        return;
                    }
                };
                rt.block_on(pool_loop(rt_home, rx, rt_statuses, rt_config, rt_wake));
            })
            .expect("spawn hisyocode-lsp-rt thread");

        Self {
            inner: Arc::new(LspPoolInner {
                home,
                tx,
                statuses,
                config: shared_config,
                thread: Mutex::new(Some(handle)),
            }),
        }
    }

    pub fn home(&self) -> &Path {
        &self.inner.home
    }

    pub fn update_config(&self, config: LspPoolConfig) {
        *self.inner.config.lock().unwrap_or_else(|e| e.into_inner()) = config.clone();
        let _ = self.inner.tx.send(PoolCommand::UpdateConfig(config));
    }

    pub fn update_prefs(&self, prefs: &LspPrefs) {
        self.update_config(LspPoolConfig::from(prefs));
    }

    pub fn register_override(&self, spec: ServerSpec) {
        let _ = self.inner.tx.send(PoolCommand::RegisterOverride(spec));
    }

    pub fn status_for_project(&self, root: &Path, location: &Location) -> Vec<ServerStatusSnapshot> {
        let target_loc = LocationKey::from(location);
        let map = self.inner.statuses.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = map
            .iter()
            .filter(|(key, _)| key.root == root && key.location == target_loc)
            .map(|(_, snap)| snap.clone())
            .collect();
        out.sort_by(|a, b| a.server_id.cmp(&b.server_id));
        out
    }

    pub async fn control(
        &self,
        root: PathBuf,
        location: Location,
        server_id: String,
        action: ServerAction,
    ) -> Result<(), LspError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .tx
            .send(PoolCommand::Control {
                root,
                location,
                server_id,
                action,
                reply,
            })
            .map_err(|_| LspError::Closed)?;
        rx.await.unwrap_or(Err(LspError::Closed))
    }

    pub async fn ensure_open(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
        text: &str,
        language_id: &str,
    ) -> Result<(), LspError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .tx
            .send(PoolCommand::EnsureOpen {
                root: root.to_path_buf(),
                location: location.clone(),
                server_id: server_id.to_owned(),
                path: path.to_path_buf(),
                text: text.to_owned(),
                language_id: language_id.to_owned(),
                reply,
            })
            .map_err(|_| LspError::Closed)?;
        rx.await.unwrap_or(Err(LspError::Closed))
    }

    pub async fn reload_open(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
        text: &str,
        language_id: &str,
    ) -> Result<(), LspError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .tx
            .send(PoolCommand::ReloadOpen {
                root: root.to_path_buf(),
                location: location.clone(),
                server_id: server_id.to_owned(),
                path: path.to_path_buf(),
                text: text.to_owned(),
                language_id: language_id.to_owned(),
                reply,
            })
            .map_err(|_| LspError::Closed)?;
        rx.await.unwrap_or(Err(LspError::Closed))
    }

    pub fn close_document(&self, root: &Path, location: &Location, server_id: &str, path: &Path) {
        let _ = self.inner.tx.send(PoolCommand::CloseDocument {
            root: root.to_path_buf(),
            location: location.clone(),
            server_id: server_id.to_owned(),
            path: path.to_path_buf(),
        });
    }

    async fn acquire_client(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
    ) -> Result<(PoolKey, Arc<LspClient>), LspError> {
        let mode = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .start_mode;
        let allow_start = mode != LspStartMode::Manual;
        let (reply, rx) = oneshot::channel();
        self.inner
            .tx
            .send(PoolCommand::GetClient {
                root: root.to_path_buf(),
                location: location.clone(),
                server_id: server_id.to_owned(),
                allow_start,
                reply,
            })
            .map_err(|_| LspError::Closed)?;
        let client = rx.await.unwrap_or(Err(LspError::Closed))?;
        Ok((PoolKey::new(root.to_path_buf(), location, server_id.to_owned()), client))
    }

    fn release_client(&self, key: PoolKey) {
        let _ = self.inner.tx.send(PoolCommand::FinishRequest { key });
    }

    async fn acquire_guard(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
    ) -> Result<(ActiveGuard<'_>, Arc<LspClient>), LspError> {
        let (key, client) = self.acquire_client(root, location, server_id).await?;
        Ok((ActiveGuard { pool: self, key: Some(key) }, client))
    }

    pub async fn definition(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
        line: u32,
        byte_col: u32,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspLocation>, LspError> {
        let (_guard, client) = self.acquire_guard(root, location, server_id).await?;
        client.definition(path, line, byte_col, cancel).await
    }

    pub async fn type_definition(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
        line: u32,
        byte_col: u32,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspLocation>, LspError> {
        let (_guard, client) = self.acquire_guard(root, location, server_id).await?;
        client.type_definition(path, line, byte_col, cancel).await
    }

    pub async fn implementation(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
        line: u32,
        byte_col: u32,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspLocation>, LspError> {
        let (_guard, client) = self.acquire_guard(root, location, server_id).await?;
        client.implementation(path, line, byte_col, cancel).await
    }

    pub async fn references(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
        line: u32,
        byte_col: u32,
        include_declaration: bool,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspLocation>, LspError> {
        let (_guard, client) = self.acquire_guard(root, location, server_id).await?;
        client
            .references(path, line, byte_col, include_declaration, cancel)
            .await
    }

    pub async fn hover(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
        line: u32,
        byte_col: u32,
        cancel: Option<CancelToken>,
    ) -> Result<Option<LspHover>, LspError> {
        let (_guard, client) = self.acquire_guard(root, location, server_id).await?;
        client.hover(path, line, byte_col, cancel).await
    }

    pub async fn document_symbol(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspSymbol>, LspError> {
        let (_guard, client) = self.acquire_guard(root, location, server_id).await?;
        client.document_symbol(path, cancel).await
    }

    pub async fn workspace_symbol(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        query: &str,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspLocation>, LspError> {
        let (_guard, client) = self.acquire_guard(root, location, server_id).await?;
        client.workspace_symbol(query, cancel).await
    }

    /// Re-check `mtime` and byte length of all `didOpen` files and reload modified ones.
    /// Useful as a fallback for WSL UNC paths where OS file watchers do not fire reliably.
    pub async fn refresh_open_files_mtime(&self) -> Result<usize, LspError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .tx
            .send(PoolCommand::RefreshMtime { reply })
            .map_err(|_| LspError::Closed)?;
        rx.await.map_err(|_| LspError::Closed)
    }

    pub async fn shutdown_all(&self) {
        let (reply, rx) = oneshot::channel();
        if self.inner.tx.send(PoolCommand::ShutdownAll { reply }).is_ok() {
            let _ = rx.await;
        }
    }
}

/// Text-search fallback when a language server is missing, still indexing, or timed out.
pub fn fallback_symbol_search(root: &Path, symbol: &str, location: &Location) -> Vec<LspLocation> {
    let trimmed = symbol.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let fs_root = ProjectDirectory::new(root, location.clone())
        .ok()
        .and_then(|dir| project_files::filesystem_root(&dir).ok())
        .unwrap_or_else(|| root.to_path_buf());
    let lower = trimmed.to_ascii_lowercase();
    let search = project_files::search_content(&fs_root, trimmed, false);
    search
        .hits
        .into_iter()
        .map(|hit| {
            let col = hit
                .snippet
                .to_ascii_lowercase()
                .find(&lower)
                .unwrap_or(0) as u32;
            let line = hit.line.saturating_sub(1) as u32;
            LspLocation {
                path: fs_root.join(hit.path),
                line,
                character: col,
                end_line: line,
                end_character: col.saturating_add(trimmed.len() as u32),
                preview: Some(hit.snippet),
            }
        })
        .collect()
}

struct PoolRuntime {
    home: PathBuf,
    config: LspPoolConfig,
    overrides: HashMap<String, ServerSpec>,
    entries: HashMap<PoolKey, PoolEntry>,
    statuses: Arc<Mutex<HashMap<PoolKey, ServerStatusSnapshot>>>,
    watcher: Option<ProjectWatcher>,
}

impl PoolRuntime {
    fn resolve_spec(&self, root: &Path, server_id: &str) -> Result<ServerSpec, LspError> {
        if let Some(ov) = self.overrides.get(server_id) {
            return Ok(ov.clone());
        }
        let specs = catalog::load_catalog(&self.home, Some(root));
        specs
            .into_iter()
            .find(|s| s.id == server_id)
            .ok_or_else(|| LspError::NotFound(server_id.to_owned()))
    }

    fn sync_statuses(&mut self) {
        let now = Instant::now();
        let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        for (key, entry) in &mut self.entries {
            if let Location::Wsl { distro } = entry.client.location() {
                if now.duration_since(entry.last_rss_poll) >= Duration::from_secs(5) {
                    entry.last_rss_poll = now;
                    entry.wsl_rss = entry
                        .client
                        .linux_pid()
                        .and_then(|pid| resources::wsl_process_rss_bytes(distro, pid));
                }
            }
            map.insert(key.clone(), entry.client.status_snapshot(entry.wsl_rss));
        }
    }

    fn mark_stopped(&self, key: &PoolKey, display_name: String, root: PathBuf, location: Location) {
        let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get_mut(key) {
            existing.state = ServerState::Stopped;
            existing.progress_title = None;
            existing.progress_percent = None;
            existing.rss_bytes = None;
        } else {
            map.insert(
                key.clone(),
                ServerStatusSnapshot {
                    server_id: key.server_id.clone(),
                    display_name,
                    root,
                    location,
                    state: ServerState::Stopped,
                    progress_title: None,
                    progress_percent: None,
                    rss_bytes: None,
                    resolved_path: None,
                    source_kind: ServerSourceKind::NotFound,
                    stderr_tail: Vec::new(),
                    last_error: None,
                },
            );
        }
    }

    fn sync_watcher(&mut self) {
        let Some(watcher) = &mut self.watcher else {
            return;
        };
        let mut dirs = HashSet::new();
        for entry in self.entries.values() {
            if matches!(entry.client.location(), Location::Wsl { .. }) && cfg!(windows) {
                continue;
            }
            for path in entry.open_files.keys() {
                if let Some(parent) = path.parent() {
                    if !is_unc_path(parent) {
                        dirs.insert(parent.to_path_buf());
                    }
                }
            }
        }
        watcher.sync(dirs);
    }

    async fn ensure_started(
        &mut self,
        root: &Path,
        location: &Location,
        server_id: &str,
        allow_start: bool,
    ) -> Result<Arc<LspClient>, LspError> {
        if self.config.disabled_servers.iter().any(|id| id == server_id) {
            return Err(LspError::Disabled(server_id.to_owned()));
        }
        let key = PoolKey::new(root.to_path_buf(), location, server_id.to_owned());
        if let Some(entry) = self.entries.get_mut(&key) {
            if !matches!(entry.client.state(), ServerState::Failed | ServerState::Stopped) {
                entry.last_used = Instant::now();
                return Ok(Arc::clone(&entry.client));
            }
            let dead = self.entries.remove(&key).unwrap();
            dead.client.shutdown().await;
            self.sync_watcher();
        }
        if !allow_start {
            return Err(LspError::NotRunning(server_id.to_owned()));
        }

        self.evict_for_limit(&key).await;

        let spec = self.resolve_spec(root, server_id)?;
        let resolved = manager::resolve_binary(&spec, Some(root), &self.home, location);
        let Some(bin_path) = resolved.path.clone() else {
            return Err(LspError::NotFound(spec.command));
        };

        let client = Arc::new(
            LspClient::start(ClientStartArgs {
                server_id: spec.id.clone(),
                display_name: spec.display_name.clone(),
                root: root.to_path_buf(),
                location: location.clone(),
                resolved_path: resolved.path.clone(),
                source_kind: resolved.source,
                spawn: SpawnSpec {
                    program: bin_path.to_string_lossy().into_owned(),
                    args: spec.args.clone(),
                    cwd: root.to_path_buf(),
                    location: location.clone(),
                    env: Vec::new(),
                },
                initialization_options: spec.initialization_options.clone(),
                request_timeout: self.config.request_timeout,
            })
            .await?,
        );

        let now = Instant::now();
        self.entries.insert(
            key.clone(),
            PoolEntry {
                client: Arc::clone(&client),
                last_used: now,
                active_requests: 0,
                open_files: HashMap::new(),
                wsl_rss: None,
                last_rss_poll: now,
            },
        );
        self.sync_statuses();
        Ok(client)
    }

    async fn evict_for_limit(&mut self, incoming: &PoolKey) {
        let limit = self.config.max_running;
        if limit == 0 {
            return;
        }
        while self.entries.len() >= limit {
            let victim = self
                .entries
                .iter()
                .filter(|(k, _)| *k != incoming)
                .min_by_key(|(_, e)| (e.active_requests > 0, e.last_used))
                .map(|(k, _)| k.clone());
            let Some(victim_key) = victim else {
                break;
            };
            self.stop_key(&victim_key).await;
        }
    }

    async fn stop_key(&mut self, key: &PoolKey) {
        let Some(entry) = self.entries.remove(key) else {
            return;
        };
        let display_name = entry.client.display_name().to_owned();
        let root = entry.client.root().to_path_buf();
        let location = entry.client.location().clone();
        entry.client.shutdown().await;
        self.mark_stopped(key, display_name, root, location);
        self.sync_watcher();
    }

    async fn reap_idle(&mut self) {
        let timeout = self.config.idle_timeout;
        if timeout.is_zero() {
            return;
        }
        let victims: Vec<PoolKey> = self
            .entries
            .iter()
            .filter(|(_, e)| e.active_requests == 0 && e.last_used.elapsed() >= timeout)
            .map(|(k, _)| k.clone())
            .collect();
        for key in victims {
            self.stop_key(&key).await;
        }
    }

    fn poll_watcher(&mut self) {
        let changed = self
            .watcher
            .as_ref()
            .and_then(ProjectWatcher::take_changed_paths);
        let Some(changed) = changed else {
            return;
        };
        if changed.overflowed {
            self.refresh_all_mtime();
            return;
        }
        let path_set: HashSet<PathBuf> = changed.paths.iter().cloned().collect();
        for entry in self.entries.values_mut() {
            let matching_open: Vec<(PathBuf, String)> = entry
                .open_files
                .iter()
                .filter(|(open_path, _)| path_set.contains(*open_path))
                .map(|(p, meta)| (p.clone(), meta.language_id.clone()))
                .collect();
            for (path, lang) in matching_open {
                reload_entry_file(entry, &path, &lang);
            }
            let root = entry.client.root();
            let watched: Vec<PathBuf> = changed
                .paths
                .iter()
                .filter(|p| p.starts_with(root))
                .cloned()
                .collect();
            if !watched.is_empty() {
                let _ = entry.client.did_change_watched_files(&watched);
            }
        }
    }

    fn refresh_all_mtime(&mut self) -> usize {
        let mut reloaded = 0usize;
        for entry in self.entries.values_mut() {
            let candidates: Vec<(PathBuf, String)> = entry
                .open_files
                .iter()
                .filter_map(|(path, meta)| {
                    let fs_meta = std::fs::metadata(path).ok()?;
                    let mtime = fs_meta.modified().ok();
                    let len = fs_meta.len();
                    (mtime != meta.mtime || len != meta.len)
                        .then(|| (path.clone(), meta.language_id.clone()))
                })
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let mut changed_paths = Vec::with_capacity(candidates.len());
            for (path, lang) in candidates {
                if reload_entry_file(entry, &path, &lang) {
                    reloaded += 1;
                    changed_paths.push(path);
                }
            }
            if !changed_paths.is_empty() {
                let _ = entry.client.did_change_watched_files(&changed_paths);
            }
        }
        reloaded
    }

    async fn shutdown_all(&mut self) {
        let keys: Vec<PoolKey> = self.entries.keys().cloned().collect();
        for key in keys {
            self.stop_key(&key).await;
        }
    }
}

fn reload_entry_file(entry: &mut PoolEntry, path: &Path, lang: &str) -> bool {
    let Ok(file) = file_view::load_limited(path, file_view::MAX_BYTES) else {
        return false;
    };
    let meta = std::fs::metadata(path).ok();
    let mtime = meta.as_ref().and_then(|m| m.modified().ok());
    let len = meta.as_ref().map_or(file.text.len() as u64, |m| m.len());
    if entry.client.reload_open(path, &file.text, lang).is_err() {
        return false;
    }
    entry.open_files.insert(
        path.to_path_buf(),
        OpenFileMeta {
            language_id: lang.to_owned(),
            mtime,
            len,
        },
    );
    true
}

fn is_unc_path(path: &Path) -> bool {
    #[cfg(windows)]
    return matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..))
    );
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

fn tick_interval(config: &LspPoolConfig) -> Duration {
    if config.idle_timeout.is_zero() {
        Duration::from_millis(200)
    } else {
        (config.idle_timeout / 4).clamp(Duration::from_millis(20), Duration::from_millis(250))
    }
}

async fn pool_loop(
    home: PathBuf,
    mut rx: mpsc::UnboundedReceiver<PoolCommand>,
    statuses: Arc<Mutex<HashMap<PoolKey, ServerStatusSnapshot>>>,
    config: Arc<Mutex<LspPoolConfig>>,
    wake: Arc<Notify>,
) {
    let watcher = ProjectWatcher::new().ok();
    let initial_cfg = config.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut rt = PoolRuntime {
        home,
        config: initial_cfg,
        overrides: HashMap::new(),
        entries: HashMap::new(),
        statuses,
        watcher,
    };

    loop {
        let step = tick_interval(&rt.config);
        tokio::select! {
            maybe_cmd = rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    rt.shutdown_all().await;
                    return;
                };
                match cmd {
                    PoolCommand::EnsureOpen { root, location, server_id, path, text, language_id, reply } => {
                        let allow_start = rt.config.start_mode != LspStartMode::Manual;
                        let key = PoolKey::new(root.clone(), &location, server_id.clone());
                        let res = match rt.ensure_started(&root, &location, &server_id, allow_start).await {
                            Ok(client) => {
                                let open_res = client.ensure_open(&path, &text, &language_id);
                                if open_res.is_ok() {
                                    let meta = std::fs::metadata(&path).ok();
                                    if let Some(entry) = rt.entries.get_mut(&key) {
                                        entry.last_used = Instant::now();
                                        entry.open_files.insert(
                                            path,
                                            OpenFileMeta {
                                                language_id,
                                                mtime: meta.as_ref().and_then(|m| m.modified().ok()),
                                                len: meta.as_ref().map_or(text.len() as u64, |m| m.len()),
                                            },
                                        );
                                    }
                                    rt.sync_watcher();
                                }
                                open_res
                            }
                            Err(err) => Err(err),
                        };
                        let _ = reply.send(res);
                    }
                    PoolCommand::ReloadOpen { root, location, server_id, path, text, language_id, reply } => {
                        let allow_start = rt.config.start_mode != LspStartMode::Manual;
                        let key = PoolKey::new(root.clone(), &location, server_id.clone());
                        let res = match rt.ensure_started(&root, &location, &server_id, allow_start).await {
                            Ok(client) => {
                                let open_res = client.reload_open(&path, &text, &language_id);
                                if open_res.is_ok() {
                                    let meta = std::fs::metadata(&path).ok();
                                    if let Some(entry) = rt.entries.get_mut(&key) {
                                        entry.last_used = Instant::now();
                                        entry.open_files.insert(
                                            path,
                                            OpenFileMeta {
                                                language_id,
                                                mtime: meta.as_ref().and_then(|m| m.modified().ok()),
                                                len: meta.as_ref().map_or(text.len() as u64, |m| m.len()),
                                            },
                                        );
                                    }
                                    rt.sync_watcher();
                                }
                                open_res
                            }
                            Err(err) => Err(err),
                        };
                        let _ = reply.send(res);
                    }
                    PoolCommand::CloseDocument { root, location, server_id, path } => {
                        let key = PoolKey::new(root, &location, server_id);
                        if let Some(entry) = rt.entries.get_mut(&key) {
                            let _ = entry.client.close_document(&path);
                            entry.open_files.remove(&path);
                            rt.sync_watcher();
                        }
                    }
                    PoolCommand::GetClient { root, location, server_id, allow_start, reply } => {
                        let key = PoolKey::new(root.clone(), &location, server_id.clone());
                        let res = rt.ensure_started(&root, &location, &server_id, allow_start).await;
                        if res.is_ok() {
                            if let Some(entry) = rt.entries.get_mut(&key) {
                                entry.last_used = Instant::now();
                                entry.active_requests = entry.active_requests.saturating_add(1);
                            }
                        }
                        let _ = reply.send(res);
                    }
                    PoolCommand::FinishRequest { key } => {
                        if let Some(entry) = rt.entries.get_mut(&key) {
                            entry.active_requests = entry.active_requests.saturating_sub(1);
                            entry.last_used = Instant::now();
                        }
                        rt.sync_statuses();
                    }
                    PoolCommand::Control { root, location, server_id, action, reply } => {
                        let key = PoolKey::new(root.clone(), &location, server_id.clone());
                        let res = match action {
                            ServerAction::Stop => {
                                rt.stop_key(&key).await;
                                Ok(())
                            }
                            ServerAction::Start => {
                                rt.ensure_started(&root, &location, &server_id, true).await.map(|_| ())
                            }
                            ServerAction::Restart => {
                                rt.stop_key(&key).await;
                                rt.ensure_started(&root, &location, &server_id, true).await.map(|_| ())
                            }
                        };
                        let _ = reply.send(res);
                    }
                    PoolCommand::UpdateConfig(new_cfg) => {
                        rt.config = new_cfg;
                        wake.notify_waiters();
                    }
                    PoolCommand::RegisterOverride(spec) => {
                        rt.overrides.insert(spec.id.clone(), spec);
                    }
                    PoolCommand::RefreshMtime { reply } => {
                        let count = rt.refresh_all_mtime();
                        let _ = reply.send(count);
                    }
                    PoolCommand::ShutdownAll { reply } => {
                        rt.shutdown_all().await;
                        let _ = reply.send(());
                        return;
                    }
                }
            }
            _ = tokio::time::sleep(step) => {
                rt.poll_watcher();
                rt.reap_idle().await;
                rt.sync_statuses();
            }
            _ = wake.notified() => {}
        }
    }
}
