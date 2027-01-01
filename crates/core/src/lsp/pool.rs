//! Shared multi-server LSP pool running on a dedicated lightweight Tokio runtime thread.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{Notify, mpsc, oneshot};

use crate::agent::location::Location;
use crate::project::project_files;
use crate::terminal::ProjectDirectory;
use crate::text::file_view;
use crate::ui_prefs::{LspPrefs, LspStartMode};
use crate::watch::ProjectWatcher;

use super::LspError;
use super::catalog::{self, ServerSpec};
use super::client::{CancelToken, ClientStartArgs, DEFAULT_REQUEST_TIMEOUT, LspClient};
use super::manager::{self, InstallProgress, InstallStage, LspProvenance};
use super::protocol::{
    LspHover, LspLocation, LspSymbol, ServerSourceKind, ServerState, ServerStatusSnapshot,
};
use super::transport::SpawnSpec;

const CRASH_WINDOW: Duration = Duration::from_secs(3 * 60);
const MAX_CRASHES_IN_WINDOW: usize = 3;
const DEFAULT_CRASH_BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];
const CRASH_LOOP_MESSAGE: &str = "繰り返し終了したため自動再起動を停止しました";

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
    StopAll,
}

#[derive(Debug, Clone)]
pub struct LspPoolConfig {
    pub start_mode: LspStartMode,
    pub idle_timeout: Duration,
    pub max_running: usize,
    pub request_timeout: Duration,
    pub disabled_servers: Vec<String>,
    pub auto_install: bool,
    pub prefer_managed: bool,
    pub disabled_project_servers: BTreeMap<String, Vec<String>>,
    pub approved_project_commands: BTreeMap<String, Vec<String>>,
}

impl Default for LspPoolConfig {
    fn default() -> Self {
        Self {
            start_mode: LspStartMode::OnDemand,
            idle_timeout: Duration::from_secs(10 * 60),
            max_running: 3,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            disabled_servers: Vec::new(),
            auto_install: true,
            prefer_managed: false,
            disabled_project_servers: BTreeMap::new(),
            approved_project_commands: BTreeMap::new(),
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
            auto_install: prefs.auto_install,
            prefer_managed: prefs.prefer_managed,
            disabled_project_servers: prefs.disabled_project_servers.clone(),
            approved_project_commands: prefs.approved_project_commands.clone(),
        }
    }
}

#[cfg(test)]
pub(crate) type TestInstallerFn = Arc<
    dyn Fn(
            &str,
            &Path,
            &Location,
            bool,
            Option<&async_channel::Sender<InstallProgress>>,
            Option<&CancelToken>,
        ) -> Result<PathBuf, LspError>
        + Send
        + Sync,
>;

enum PoolCommand {
    EnsureOpen {
        workspace_root: PathBuf,
        location: Location,
        server_id: String,
        path: PathBuf,
        text: String,
        language_id: String,
        reply: oneshot::Sender<Result<(), LspError>>,
    },
    ReloadOpen {
        workspace_root: PathBuf,
        location: Location,
        server_id: String,
        path: PathBuf,
        text: String,
        language_id: String,
        reply: oneshot::Sender<Result<(), LspError>>,
    },
    CloseDocument {
        workspace_root: PathBuf,
        location: Location,
        server_id: String,
        path: PathBuf,
    },
    GetClient {
        workspace_root: PathBuf,
        file_path: Option<PathBuf>,
        location: Location,
        server_id: String,
        allow_start: bool,
        reply: oneshot::Sender<Result<(PathBuf, Arc<LspClient>), LspError>>,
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
    StopAll {
        reply: oneshot::Sender<()>,
    },
    CancelInstall {
        location: Location,
        server_id: String,
    },
    ClearInstallFailure {
        location: Location,
        server_id: String,
    },
    InstallProgress {
        job_id: u64,
        progress: InstallProgress,
    },
    InstallFinished {
        job_id: u64,
        loc_key: LocationKey,
        server_id: String,
        result: Result<PathBuf, LspError>,
    },
    HotSwapUpdate {
        location: Location,
        server_id: String,
        progress_tx: Option<async_channel::Sender<InstallProgress>>,
        cancel: Option<CancelToken>,
        reply: oneshot::Sender<Result<PathBuf, LspError>>,
    },
    HotSwapProgress {
        loc_key: LocationKey,
        server_id: String,
        progress: InstallProgress,
    },
    HotSwapFinished {
        location: Location,
        server_id: String,
        saved: Vec<(PoolKey, Vec<(PathBuf, String)>)>,
        result: Result<PathBuf, LspError>,
        reply: oneshot::Sender<Result<PathBuf, LspError>>,
    },
    UpdateConfig(LspPoolConfig),
    RegisterOverride(ServerSpec),
    RefreshMtime {
        reply: oneshot::Sender<usize>,
    },
    ShutdownAll {
        reply: oneshot::Sender<()>,
    },
    #[cfg(test)]
    SetTestHooks {
        crash_backoff: Option<[Duration; 2]>,
        installer: Option<TestInstallerFn>,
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
    provenance: Option<LspProvenance>,
    last_used: Instant,
    active_requests: usize,
    open_files: HashMap<PathBuf, OpenFileMeta>,
}

struct CrashRecord {
    location: Location,
    timestamps: VecDeque<Instant>,
    suppressed: bool,
    next_retry_at: Option<Instant>,
    pending_restart_files: Vec<(PathBuf, String)>,
}

struct InstallWaiter {
    key: PoolKey,
    location: Location,
    workspace_root: PathBuf,
}

struct InstallJob {
    loc_key: LocationKey,
    location: Location,
    server_id: String,
    waiters: Vec<InstallWaiter>,
}

struct ActiveInstall {
    job_id: u64,
    loc_key: LocationKey,
    server_id: String,
    cancel: CancelToken,
    waiters: Vec<InstallWaiter>,
}

struct LspPoolInner {
    home: PathBuf,
    tx: mpsc::UnboundedSender<PoolCommand>,
    statuses: Arc<Mutex<HashMap<PoolKey, ServerStatusSnapshot>>>,
    clients: Arc<Mutex<HashMap<PoolKey, Weak<LspClient>>>>,
    failed_installs: Arc<Mutex<HashMap<(LocationKey, String), String>>>,
    config: Arc<Mutex<LspPoolConfig>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for LspPoolInner {
    fn drop(&mut self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        let sent = self
            .tx
            .send(PoolCommand::ShutdownAll { reply: reply_tx })
            .is_ok();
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
        let loop_tx = tx.clone();
        let statuses = Arc::new(Mutex::new(HashMap::new()));
        let clients = Arc::new(Mutex::new(HashMap::new()));
        let failed_installs = Arc::new(Mutex::new(HashMap::new()));
        let shared_config = Arc::new(Mutex::new(config));
        let wake = Arc::new(Notify::new());

        let rt_home = home.clone();
        let rt_statuses = Arc::clone(&statuses);
        let rt_clients = Arc::clone(&clients);
        let rt_failed = Arc::clone(&failed_installs);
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
                rt.block_on(pool_loop(
                    rt_home,
                    loop_tx,
                    rx,
                    rt_statuses,
                    rt_clients,
                    rt_failed,
                    rt_config,
                    rt_wake,
                ));
            })
            .expect("spawn hisyocode-lsp-rt thread");

        Self {
            inner: Arc::new(LspPoolInner {
                home,
                tx,
                statuses,
                clients,
                failed_installs,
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

    #[cfg(test)]
    pub(crate) async fn set_test_hooks(
        &self,
        crash_backoff: Option<[Duration; 2]>,
        installer: Option<TestInstallerFn>,
    ) {
        let (reply, rx) = oneshot::channel();
        if self
            .inner
            .tx
            .send(PoolCommand::SetTestHooks {
                crash_backoff,
                installer,
                reply,
            })
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    pub fn status_for_project(&self, root: &Path, location: &Location) -> Vec<ServerStatusSnapshot> {
        let target_loc = LocationKey::from(location);
        let map = self.inner.statuses.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = map
            .iter()
            .filter(|(key, _)| {
                key.location == target_loc && (key.root == root || key.root.starts_with(root))
            })
            .map(|(_, snap)| snap.clone())
            .collect();
        out.sort_by(|a, b| a.root.cmp(&b.root).then_with(|| a.server_id.cmp(&b.server_id)));
        out
    }

    /// Snapshot server statuses and populate `rss_bytes` on the calling thread.
    /// Call only from background threads when LSP status UI or `lsp.status` RPC is requested.
    pub fn status_for_project_with_rss(
        &self,
        root: &Path,
        location: &Location,
    ) -> Vec<ServerStatusSnapshot> {
        let target_loc = LocationKey::from(location);
        let mut out = self.status_for_project(root, location);
        let clients: Vec<(PathBuf, String, Arc<LspClient>)> = {
            let map = self.inner.clients.lock().unwrap_or_else(|e| e.into_inner());
            map.iter()
                .filter(|(key, _)| {
                    key.location == target_loc && (key.root == root || key.root.starts_with(root))
                })
                .filter_map(|(key, weak)| {
                    weak.upgrade()
                        .map(|client| (key.root.clone(), key.server_id.clone(), client))
                })
                .collect()
        };
        for snap in &mut out {
            if !matches!(
                snap.state,
                ServerState::Starting | ServerState::Indexing | ServerState::Ready
            ) {
                continue;
            }
            if let Some((_, _, client)) = clients
                .iter()
                .find(|(r, sid, _)| r == &snap.root && sid == &snap.server_id)
            {
                snap.rss_bytes = client.fetch_rss_bytes();
            }
        }
        out
    }

    pub fn failed_install_reason(&self, location: &Location, server_id: &str) -> Option<String> {
        self.inner
            .failed_installs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(LocationKey::from(location), server_id.to_owned()))
            .cloned()
    }

    pub fn cancel_install(&self, location: &Location, server_id: &str) {
        let _ = self.inner.tx.send(PoolCommand::CancelInstall {
            location: location.clone(),
            server_id: server_id.to_owned(),
        });
    }

    pub fn clear_install_failure(&self, location: &Location, server_id: &str) {
        self.inner
            .failed_installs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(LocationKey::from(location), server_id.to_owned()));
        let _ = self.inner.tx.send(PoolCommand::ClearInstallFailure {
            location: location.clone(),
            server_id: server_id.to_owned(),
        });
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

    /// Stop all running language servers and cancel active/queued installs without shutting down
    /// the pool runtime thread.
    pub async fn stop_all(&self) {
        let (reply, rx) = oneshot::channel();
        if self.inner.tx.send(PoolCommand::StopAll { reply }).is_ok() {
            let _ = rx.await;
        }
    }

    /// Shut down running instances of `server_id` on `location`, update its managed binary,
    /// restart the previously running instances, and restore `didOpen` for their open files.
    pub async fn hot_swap_update(
        &self,
        location: Location,
        server_id: String,
        progress_tx: Option<async_channel::Sender<InstallProgress>>,
        cancel: Option<CancelToken>,
    ) -> Result<PathBuf, LspError> {
        let (reply, rx) = oneshot::channel();
        self.inner
            .tx
            .send(PoolCommand::HotSwapUpdate {
                location,
                server_id,
                progress_tx,
                cancel,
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
                workspace_root: root.to_path_buf(),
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
                workspace_root: root.to_path_buf(),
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
            workspace_root: root.to_path_buf(),
            location: location.clone(),
            server_id: server_id.to_owned(),
            path: path.to_path_buf(),
        });
    }

    async fn acquire_client(
        &self,
        root: &Path,
        file_path: Option<&Path>,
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
                workspace_root: root.to_path_buf(),
                file_path: file_path.map(Path::to_path_buf),
                location: location.clone(),
                server_id: server_id.to_owned(),
                allow_start,
                reply,
            })
            .map_err(|_| LspError::Closed)?;
        let (resolved_root, client) = rx.await.unwrap_or(Err(LspError::Closed))?;
        Ok((
            PoolKey::new(resolved_root, location, server_id.to_owned()),
            client,
        ))
    }

    fn release_client(&self, key: PoolKey) {
        let _ = self.inner.tx.send(PoolCommand::FinishRequest { key });
    }

    async fn acquire_guard(
        &self,
        root: &Path,
        file_path: Option<&Path>,
        location: &Location,
        server_id: &str,
    ) -> Result<(ActiveGuard<'_>, Arc<LspClient>), LspError> {
        let (key, client) = self
            .acquire_client(root, file_path, location, server_id)
            .await?;
        Ok((
            ActiveGuard {
                pool: self,
                key: Some(key),
            },
            client,
        ))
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
        let (_guard, client) = self
            .acquire_guard(root, Some(path), location, server_id)
            .await?;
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
        let (_guard, client) = self
            .acquire_guard(root, Some(path), location, server_id)
            .await?;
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
        let (_guard, client) = self
            .acquire_guard(root, Some(path), location, server_id)
            .await?;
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
        let (_guard, client) = self
            .acquire_guard(root, Some(path), location, server_id)
            .await?;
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
        let (_guard, client) = self
            .acquire_guard(root, Some(path), location, server_id)
            .await?;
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
        let (_guard, client) = self
            .acquire_guard(root, Some(path), location, server_id)
            .await?;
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
        let (_guard, client) = self.acquire_guard(root, None, location, server_id).await?;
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
        if self
            .inner
            .tx
            .send(PoolCommand::ShutdownAll { reply })
            .is_ok()
        {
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
    loop_tx: mpsc::UnboundedSender<PoolCommand>,
    config: LspPoolConfig,
    overrides: HashMap<String, ServerSpec>,
    entries: HashMap<PoolKey, PoolEntry>,
    statuses: Arc<Mutex<HashMap<PoolKey, ServerStatusSnapshot>>>,
    clients: Arc<Mutex<HashMap<PoolKey, Weak<LspClient>>>>,
    failed_installs: Arc<Mutex<HashMap<(LocationKey, String), String>>>,
    crashes: HashMap<PoolKey, CrashRecord>,
    crash_backoff: [Duration; 2],
    next_install_job_id: u64,
    install_queue: VecDeque<InstallJob>,
    active_install: Option<ActiveInstall>,
    #[cfg(test)]
    test_installer: Option<TestInstallerFn>,
    watcher: Option<ProjectWatcher>,
}

impl PoolRuntime {
    fn resolve_spec(&self, project_root: &Path, server_id: &str) -> Result<ServerSpec, LspError> {
        if let Some(ov) = self.overrides.get(server_id) {
            return Ok(ov.clone());
        }
        let specs = catalog::load_catalog(&self.home, Some(project_root));
        specs
            .into_iter()
            .find(|s| s.id == server_id)
            .ok_or_else(|| LspError::NotFound(server_id.to_owned()))
    }

    fn resolved_root_for(
        &self,
        workspace_root: &Path,
        server_id: &str,
        file_path: Option<&Path>,
    ) -> PathBuf {
        let Some(file_path) = file_path else {
            return workspace_root.to_path_buf();
        };
        let Ok(spec) = self.resolve_spec(workspace_root, server_id) else {
            return workspace_root.to_path_buf();
        };
        catalog::resolve_project_root(file_path, workspace_root, &spec.root_markers)
    }

    fn is_server_disabled(
        &self,
        workspace_root: &Path,
        resolved_root: &Path,
        server_id: &str,
    ) -> bool {
        if self.config.disabled_servers.iter().any(|id| id == server_id) {
            return true;
        }
        for root in [workspace_root, resolved_root] {
            let key = root.to_string_lossy();
            if self
                .config
                .disabled_project_servers
                .get(key.as_ref())
                .is_some_and(|list| list.iter().any(|id| id == server_id))
            {
                return true;
            }
        }
        false
    }

    fn check_project_command_approval(
        &self,
        workspace_root: &Path,
        resolved_root: &Path,
        spec: &ServerSpec,
        location: &Location,
    ) -> Result<(), LspError> {
        let mut check_roots = vec![resolved_root];
        if workspace_root != resolved_root {
            check_roots.push(workspace_root);
        }
        for dir in check_roots {
            if let Some(command) = catalog::project_command_override(dir, &spec.id) {
                if catalog::project_command_requires_approval(
                    dir,
                    spec,
                    &self.config.approved_project_commands,
                ) {
                    let err = LspError::ApprovalRequired {
                        project_root: dir.to_path_buf(),
                        server_id: spec.id.clone(),
                        command: command.clone(),
                    };
                    let key = PoolKey::new(resolved_root.to_path_buf(), location, spec.id.clone());
                    let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
                    map.insert(
                        key,
                        ServerStatusSnapshot {
                            server_id: spec.id.clone(),
                            display_name: spec.display_name.clone(),
                            root: resolved_root.to_path_buf(),
                            location: location.clone(),
                            state: ServerState::Stopped,
                            progress_title: None,
                            progress_percent: None,
                            rss_bytes: None,
                            resolved_path: None,
                            source_kind: ServerSourceKind::NotFound,
                            stderr_tail: Vec::new(),
                            last_error: Some(err.to_string()),
                            install_progress: None,
                            provenance: None,
                            skip_reason: None,
                            project_command_unapproved: true,
                        },
                    );
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    fn sync_statuses(&mut self) {
        let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        for (key, entry) in &self.entries {
            let mut snap = entry.client.status_snapshot(None);
            snap.provenance = entry.provenance.clone();
            map.insert(key.clone(), snap);
        }
    }

    fn set_install_snapshot(
        &self,
        key: &PoolKey,
        display_name: String,
        location: &Location,
        progress: InstallProgress,
    ) {
        let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key.clone()).or_insert_with(|| ServerStatusSnapshot {
            server_id: key.server_id.clone(),
            display_name,
            root: key.root.clone(),
            location: location.clone(),
            state: ServerState::Installing,
            progress_title: None,
            progress_percent: None,
            rss_bytes: None,
            resolved_path: None,
            source_kind: ServerSourceKind::NotFound,
            stderr_tail: Vec::new(),
            last_error: None,
            install_progress: None,
            provenance: None,
            skip_reason: None,
            project_command_unapproved: false,
        });
        entry.state = ServerState::Installing;
        entry.progress_title = progress.message.clone();
        entry.progress_percent = progress.percent.map(u32::from);
        entry.install_progress = Some(progress);
        entry.skip_reason = None;
        entry.project_command_unapproved = false;
    }

    fn set_failed_snapshot(
        &self,
        key: &PoolKey,
        display_name: String,
        location: &Location,
        message: String,
    ) {
        let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key.clone()).or_insert_with(|| ServerStatusSnapshot {
            server_id: key.server_id.clone(),
            display_name,
            root: key.root.clone(),
            location: location.clone(),
            state: ServerState::Failed,
            progress_title: None,
            progress_percent: None,
            rss_bytes: None,
            resolved_path: None,
            source_kind: ServerSourceKind::NotFound,
            stderr_tail: Vec::new(),
            last_error: None,
            install_progress: None,
            provenance: None,
            skip_reason: None,
            project_command_unapproved: false,
        });
        entry.state = ServerState::Failed;
        entry.progress_title = None;
        entry.progress_percent = None;
        entry.rss_bytes = None;
        entry.last_error = Some(message);
    }

    fn mark_stopped(
        &self,
        key: &PoolKey,
        display_name: String,
        root: PathBuf,
        location: Location,
    ) {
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
                    install_progress: None,
                    provenance: None,
                    skip_reason: None,
                    project_command_unapproved: false,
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

    fn record_crash(
        &mut self,
        key: PoolKey,
        location: Location,
        display_name: String,
        error_msg: String,
        open_files: Vec<(PathBuf, String)>,
    ) -> bool {
        let now = Instant::now();
        let record = self.crashes.entry(key.clone()).or_insert_with(|| CrashRecord {
            location: location.clone(),
            timestamps: VecDeque::new(),
            suppressed: false,
            next_retry_at: None,
            pending_restart_files: Vec::new(),
        });
        record.location = location.clone();
        while let Some(&front) = record.timestamps.front() {
            if now.duration_since(front) > CRASH_WINDOW {
                record.timestamps.pop_front();
            } else {
                break;
            }
        }
        record.timestamps.push_back(now);
        let count = record.timestamps.len();
        if count >= MAX_CRASHES_IN_WINDOW {
            record.suppressed = true;
            record.next_retry_at = None;
            record.pending_restart_files.clear();
            self.set_failed_snapshot(&key, display_name, &location, CRASH_LOOP_MESSAGE.into());
            true
        } else {
            let backoff = self.crash_backoff[(count - 1).min(self.crash_backoff.len() - 1)];
            record.suppressed = false;
            record.next_retry_at = Some(now + backoff);
            if !open_files.is_empty() {
                record.pending_restart_files = open_files;
            }
            self.set_failed_snapshot(&key, display_name, &location, error_msg);
            false
        }
    }

    async fn check_crashes(&mut self) {
        let crashed_keys: Vec<PoolKey> = self
            .entries
            .iter()
            .filter(|(_, e)| e.client.state() == ServerState::Failed)
            .map(|(k, _)| k.clone())
            .collect();
        for key in crashed_keys {
            self.handle_failed_entry(&key).await;
        }

        let now = Instant::now();
        let due_restarts: Vec<(PoolKey, Location, Vec<(PathBuf, String)>)> = self
            .crashes
            .iter_mut()
            .filter_map(|(key, rec)| {
                if rec.suppressed {
                    return None;
                }
                let retry_at = rec.next_retry_at?;
                if now >= retry_at {
                    rec.next_retry_at = None;
                    let files = std::mem::take(&mut rec.pending_restart_files);
                    Some((key.clone(), rec.location.clone(), files))
                } else {
                    None
                }
            })
            .collect();

        for (key, location, files) in due_restarts {
            if self.config.start_mode == LspStartMode::Manual
                || self.is_server_disabled(&key.root, &key.root, &key.server_id)
            {
                continue;
            }
            match self
                .ensure_started(&key.root, &key.root, &location, &key.server_id, true, true)
                .await
            {
                Ok(client) => {
                    self.restore_open_files(&key, &client, files);
                }
                Err(LspError::Disabled(_) | LspError::Installing(_) | LspError::ApprovalRequired { .. }) => {}
                Err(err) => {
                    let display = self
                        .resolve_spec(&key.root, &key.server_id)
                        .map(|s| s.display_name)
                        .unwrap_or_else(|_| key.server_id.clone());
                    self.record_crash(key, location, display, err.to_string(), files);
                }
            }
        }
    }

    async fn handle_failed_entry(&mut self, key: &PoolKey) -> bool {
        let Some(entry) = self.entries.remove(key) else {
            return false;
        };
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        let display = entry.client.display_name().to_owned();
        let location = entry.client.location().clone();
        let last_error = entry
            .client
            .status_snapshot(None)
            .last_error
            .unwrap_or_else(|| "プロセスが終了しました".into());
        let open_files: Vec<(PathBuf, String)> = entry
            .open_files
            .into_iter()
            .map(|(p, m)| (p, m.language_id))
            .collect();
        entry.client.shutdown().await;
        self.sync_watcher();
        self.record_crash(key.clone(), location, display, last_error, open_files)
    }

    fn restore_open_files(
        &mut self,
        key: &PoolKey,
        client: &Arc<LspClient>,
        files: Vec<(PathBuf, String)>,
    ) {
        if files.is_empty() {
            return;
        }
        let mut restored = Vec::new();
        for (path, lang) in files {
            let Ok(file) = file_view::load_limited(&path, file_view::MAX_BYTES) else {
                continue;
            };
            if client.ensure_open(&path, &file.text, &lang).is_ok() {
                let meta = std::fs::metadata(&path).ok();
                restored.push((
                    path,
                    OpenFileMeta {
                        language_id: lang,
                        mtime: meta.as_ref().and_then(|m| m.modified().ok()),
                        len: meta.as_ref().map_or(file.text.len() as u64, |m| m.len()),
                    },
                ));
            }
        }
        if !restored.is_empty() {
            if let Some(entry) = self.entries.get_mut(key) {
                for (path, meta) in restored {
                    entry.open_files.insert(path, meta);
                }
            }
            self.sync_watcher();
        }
    }

    fn next_crash_wake_delay(&self) -> Option<Duration> {
        let now = Instant::now();
        self.crashes
            .values()
            .filter(|r| !r.suppressed)
            .filter_map(|r| r.next_retry_at)
            .map(|t| t.saturating_duration_since(now))
            .min()
    }

    fn enqueue_auto_install(
        &mut self,
        workspace_root: &Path,
        key: PoolKey,
        location: &Location,
        display_name: String,
    ) {
        let loc_key = LocationKey::from(location);
        if let Some(active) = &mut self.active_install {
            if active.loc_key == loc_key && active.server_id == key.server_id {
                if !active.waiters.iter().any(|w| w.key == key) {
                    active.waiters.push(InstallWaiter {
                        key: key.clone(),
                        location: location.clone(),
                        workspace_root: workspace_root.to_path_buf(),
                    });
                }
                self.set_install_snapshot(
                    &key,
                    display_name,
                    location,
                    InstallProgress {
                        server_id: key.server_id.clone(),
                        stage: InstallStage::Checking,
                        percent: None,
                        message: Some("インストール中".into()),
                    },
                );
                return;
            }
        }

        if let Some(queued) = self
            .install_queue
            .iter_mut()
            .find(|j| j.loc_key == loc_key && j.server_id == key.server_id)
        {
            if !queued.waiters.iter().any(|w| w.key == key) {
                queued.waiters.push(InstallWaiter {
                    key: key.clone(),
                    location: location.clone(),
                    workspace_root: workspace_root.to_path_buf(),
                });
            }
        } else {
            self.install_queue.push_back(InstallJob {
                loc_key,
                location: location.clone(),
                server_id: key.server_id.clone(),
                waiters: vec![InstallWaiter {
                    key: key.clone(),
                    location: location.clone(),
                    workspace_root: workspace_root.to_path_buf(),
                }],
            });
        }

        self.set_install_snapshot(
            &key,
            display_name,
            location,
            InstallProgress {
                server_id: key.server_id.clone(),
                stage: InstallStage::Checking,
                percent: None,
                message: Some("インストール待機中".into()),
            },
        );
        self.maybe_start_next_install();
    }

    fn maybe_start_next_install(&mut self) {
        if self.active_install.is_some() {
            return;
        }
        let Some(job) = self.install_queue.pop_front() else {
            return;
        };
        self.next_install_job_id = self.next_install_job_id.wrapping_add(1);
        let job_id = self.next_install_job_id;
        let cancel = CancelToken::new();
        let active = ActiveInstall {
            job_id,
            loc_key: job.loc_key.clone(),
            server_id: job.server_id.clone(),
            cancel: cancel.clone(),
            waiters: job.waiters,
        };
        for waiter in &active.waiters {
            self.set_install_snapshot(
                &waiter.key,
                waiter.key.server_id.clone(),
                &waiter.location,
                InstallProgress {
                    server_id: job.server_id.clone(),
                    stage: InstallStage::Checking,
                    percent: None,
                    message: Some("自動インストール開始".into()),
                },
            );
        }
        self.active_install = Some(active);

        let home = self.home.clone();
        let server_id = job.server_id.clone();
        let location = job.location.clone();
        let loc_key = job.loc_key.clone();
        let loop_tx = self.loop_tx.clone();
        let progress_tx_loop = self.loop_tx.clone();
        let (prog_tx, prog_rx) = async_channel::unbounded::<InstallProgress>();
        #[cfg(test)]
        let test_installer = self.test_installer.clone();

        tokio::spawn(async move {
            while let Ok(progress) = prog_rx.recv().await {
                if progress_tx_loop
                    .send(PoolCommand::InstallProgress { job_id, progress })
                    .is_err()
                {
                    break;
                }
            }
        });

        std::thread::Builder::new()
            .name(format!("hisyocode-lsp-install-{}", job.server_id))
            .spawn(move || {
                #[cfg(test)]
                let result = if let Some(hook) = test_installer {
                    hook(&server_id, &home, &location, false, Some(&prog_tx), Some(&cancel))
                } else {
                    manager::install_server_with_progress(
                        &server_id,
                        &home,
                        &location,
                        Some(&prog_tx),
                        Some(&cancel),
                    )
                };
                #[cfg(not(test))]
                let result = manager::install_server_with_progress(
                    &server_id,
                    &home,
                    &location,
                    Some(&prog_tx),
                    Some(&cancel),
                );
                drop(prog_tx);
                let _ = loop_tx.send(PoolCommand::InstallFinished {
                    job_id,
                    loc_key,
                    server_id,
                    result,
                });
            })
            .ok();
    }

    fn cancel_install(&mut self, location: &Location, server_id: &str) {
        let loc_key = LocationKey::from(location);
        if let Some(active) = &self.active_install {
            if active.loc_key == loc_key && active.server_id == server_id {
                active.cancel.cancel();
                return;
            }
        }
        let mut removed_waiters = Vec::new();
        self.install_queue.retain_mut(|job| {
            if job.loc_key == loc_key && job.server_id == server_id {
                removed_waiters.append(&mut job.waiters);
                false
            } else {
                true
            }
        });
        if !removed_waiters.is_empty() {
            let reason = "インストールをキャンセルしました".to_owned();
            self.failed_installs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((loc_key, server_id.to_owned()), reason.clone());
            let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
            for waiter in removed_waiters {
                if let Some(snap) = map.get_mut(&waiter.key) {
                    snap.state = ServerState::Stopped;
                    snap.skip_reason = Some(reason.clone());
                    snap.progress_title = None;
                    snap.progress_percent = None;
                    snap.install_progress = Some(InstallProgress {
                        server_id: server_id.to_owned(),
                        stage: InstallStage::Cancelled,
                        percent: None,
                        message: Some(reason.clone()),
                    });
                }
            }
        }
    }

    fn cancel_all_installs(&mut self) {
        if let Some(active) = &self.active_install {
            active.cancel.cancel();
        }
        let queued: Vec<InstallJob> = self.install_queue.drain(..).collect();
        let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        for job in queued {
            for waiter in job.waiters {
                if let Some(snap) = map.get_mut(&waiter.key) {
                    snap.state = ServerState::Stopped;
                    snap.progress_title = None;
                    snap.progress_percent = None;
                }
            }
        }
    }

    async fn ensure_started(
        &mut self,
        workspace_root: &Path,
        resolved_root: &Path,
        location: &Location,
        server_id: &str,
        allow_start: bool,
        from_auto_restart: bool,
    ) -> Result<Arc<LspClient>, LspError> {
        if self.is_server_disabled(workspace_root, resolved_root, server_id) {
            return Err(LspError::Disabled(server_id.to_owned()));
        }
        let key = PoolKey::new(resolved_root.to_path_buf(), location, server_id.to_owned());
        if let Some(entry) = self.entries.get_mut(&key) {
            if !matches!(entry.client.state(), ServerState::Failed | ServerState::Stopped) {
                entry.last_used = Instant::now();
                return Ok(Arc::clone(&entry.client));
            }
            if entry.client.state() == ServerState::Failed {
                let suppressed = self.handle_failed_entry(&key).await;
                if suppressed {
                    return Err(LspError::NotRunning(format!(
                        "{server_id}: {CRASH_LOOP_MESSAGE}"
                    )));
                }
                if !from_auto_restart {
                    return Err(LspError::NotRunning(server_id.to_owned()));
                }
            } else {
                let dead = self.entries.remove(&key).unwrap();
                dead.client.shutdown().await;
                self.sync_watcher();
            }
        }
        if !allow_start {
            return Err(LspError::NotRunning(server_id.to_owned()));
        }
        if !from_auto_restart {
            if let Some(rec) = self.crashes.get(&key) {
                if rec.suppressed {
                    return Err(LspError::NotRunning(format!(
                        "{server_id}: {CRASH_LOOP_MESSAGE}"
                    )));
                }
                if rec.next_retry_at.is_some_and(|t| Instant::now() < t) {
                    return Err(LspError::NotRunning(server_id.to_owned()));
                }
            }
        }

        let spec_root = if resolved_root.join(".hisyocode").join("lsp.toml").exists() {
            resolved_root
        } else {
            workspace_root
        };
        let spec = self.resolve_spec(spec_root, server_id)?;
        self.check_project_command_approval(workspace_root, resolved_root, &spec, location)?;

        let resolved = manager::resolve_binary_with_provenance(
            &spec,
            Some(resolved_root),
            &self.home,
            location,
            self.config.prefer_managed,
        );
        let Some(bin_path) = resolved.path.clone() else {
            let loc_key = LocationKey::from(location);
            let is_official = catalog::is_official_preset(server_id);
            let has_proj_cmd = catalog::project_command_override(resolved_root, server_id).is_some()
                || (workspace_root != resolved_root
                    && catalog::project_command_override(workspace_root, server_id).is_some());
            let already_failed = self
                .failed_installs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&(loc_key, server_id.to_owned()));
            let has_runtime_override = self.overrides.contains_key(server_id);
            if self.config.auto_install
                && is_official
                && !has_proj_cmd
                && !has_runtime_override
                && spec.can_install()
                && !already_failed
            {
                self.enqueue_auto_install(
                    workspace_root,
                    key,
                    location,
                    spec.display_name.clone(),
                );
                return Err(LspError::Installing(server_id.to_owned()));
            }
            return Err(LspError::NotFound(spec.command));
        };

        self.evict_for_limit(&key).await;

        let client = Arc::new(
            LspClient::start(ClientStartArgs {
                server_id: spec.id.clone(),
                display_name: spec.display_name.clone(),
                root: resolved_root.to_path_buf(),
                location: location.clone(),
                resolved_path: resolved.path.clone(),
                source_kind: resolved.source,
                spawn: SpawnSpec {
                    program: bin_path.to_string_lossy().into_owned(),
                    args: spec.args.clone(),
                    cwd: resolved_root.to_path_buf(),
                    location: location.clone(),
                    env: Vec::new(),
                },
                initialization_options: spec.initialization_options.clone(),
                request_timeout: self.config.request_timeout,
            })
            .await?,
        );

        let now = Instant::now();
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), Arc::downgrade(&client));
        self.entries.insert(
            key.clone(),
            PoolEntry {
                client: Arc::clone(&client),
                provenance: resolved.provenance,
                last_used: now,
                active_requests: 0,
                open_files: HashMap::new(),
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
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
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

    async fn stop_all(&mut self) {
        self.cancel_all_installs();
        for rec in self.crashes.values_mut() {
            rec.next_retry_at = None;
            rec.pending_restart_files.clear();
        }
        let keys: Vec<PoolKey> = self.entries.keys().cloned().collect();
        for key in keys {
            self.stop_key(&key).await;
        }
    }

    async fn shutdown_all(&mut self) {
        self.stop_all().await;
    }

    async fn start_hot_swap_update(
        &mut self,
        location: Location,
        server_id: String,
        progress_tx: Option<async_channel::Sender<InstallProgress>>,
        cancel: Option<CancelToken>,
        reply: oneshot::Sender<Result<PathBuf, LspError>>,
    ) {
        let loc_key = LocationKey::from(&location);
        let matching_keys: Vec<PoolKey> = self
            .entries
            .keys()
            .filter(|k| k.location == loc_key && k.server_id == server_id)
            .cloned()
            .collect();
        let mut saved = Vec::with_capacity(matching_keys.len());
        for key in matching_keys {
            let files = self
                .entries
                .get(&key)
                .map(|entry| {
                    entry
                        .open_files
                        .iter()
                        .map(|(p, m)| (p.clone(), m.language_id.clone()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            self.stop_key(&key).await;
            self.crashes.remove(&key);
            self.set_install_snapshot(
                &key,
                server_id.clone(),
                &location,
                InstallProgress {
                    server_id: server_id.clone(),
                    stage: InstallStage::Checking,
                    percent: None,
                    message: Some("更新中".into()),
                },
            );
            saved.push((key, files));
        }

        self.failed_installs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(loc_key.clone(), server_id.clone()));

        let home = self.home.clone();
        let loop_tx = self.loop_tx.clone();
        let prog_loop_tx = self.loop_tx.clone();
        let (bridge_tx, bridge_rx) = async_channel::unbounded::<InstallProgress>();
        let bridge_loc_key = loc_key.clone();
        let bridge_server_id = server_id.clone();

        tokio::spawn(async move {
            while let Ok(progress) = bridge_rx.recv().await {
                if let Some(caller_tx) = &progress_tx {
                    let _ = caller_tx.try_send(progress.clone());
                }
                if prog_loop_tx
                    .send(PoolCommand::HotSwapProgress {
                        loc_key: bridge_loc_key.clone(),
                        server_id: bridge_server_id.clone(),
                        progress,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        #[cfg(test)]
        let test_installer = self.test_installer.clone();

        std::thread::Builder::new()
            .name(format!("hisyocode-lsp-hotswap-{server_id}"))
            .spawn(move || {
                #[cfg(test)]
                let result = if let Some(hook) = test_installer {
                    hook(
                        &server_id,
                        &home,
                        &location,
                        true,
                        Some(&bridge_tx),
                        cancel.as_ref(),
                    )
                } else {
                    manager::update_server_with_progress(
                        &server_id,
                        &home,
                        &location,
                        Some(&bridge_tx),
                        cancel.as_ref(),
                    )
                };
                #[cfg(not(test))]
                let result = manager::update_server_with_progress(
                    &server_id,
                    &home,
                    &location,
                    Some(&bridge_tx),
                    cancel.as_ref(),
                );
                drop(bridge_tx);
                let _ = loop_tx.send(PoolCommand::HotSwapFinished {
                    location,
                    server_id,
                    saved,
                    result,
                    reply,
                });
            })
            .ok();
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
    loop_tx: mpsc::UnboundedSender<PoolCommand>,
    mut rx: mpsc::UnboundedReceiver<PoolCommand>,
    statuses: Arc<Mutex<HashMap<PoolKey, ServerStatusSnapshot>>>,
    clients: Arc<Mutex<HashMap<PoolKey, Weak<LspClient>>>>,
    failed_installs: Arc<Mutex<HashMap<(LocationKey, String), String>>>,
    config: Arc<Mutex<LspPoolConfig>>,
    wake: Arc<Notify>,
) {
    let watcher = ProjectWatcher::new().ok();
    let initial_cfg = config.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut rt = PoolRuntime {
        home,
        loop_tx,
        config: initial_cfg,
        overrides: HashMap::new(),
        entries: HashMap::new(),
        statuses,
        clients,
        failed_installs,
        crashes: HashMap::new(),
        crash_backoff: DEFAULT_CRASH_BACKOFF,
        next_install_job_id: 0,
        install_queue: VecDeque::new(),
        active_install: None,
        #[cfg(test)]
        test_installer: None,
        watcher,
    };

    loop {
        let mut step = tick_interval(&rt.config);
        if let Some(delay) = rt.next_crash_wake_delay() {
            step = step.min(delay.max(Duration::from_millis(10)));
        }
        tokio::select! {
            maybe_cmd = rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    rt.shutdown_all().await;
                    return;
                };
                match cmd {
                    PoolCommand::EnsureOpen { workspace_root, location, server_id, path, text, language_id, reply } => {
                        let allow_start = rt.config.start_mode != LspStartMode::Manual;
                        let resolved_root = rt.resolved_root_for(&workspace_root, &server_id, Some(&path));
                        let key = PoolKey::new(resolved_root.clone(), &location, server_id.clone());
                        let res = match rt.ensure_started(&workspace_root, &resolved_root, &location, &server_id, allow_start, false).await {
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
                    PoolCommand::ReloadOpen { workspace_root, location, server_id, path, text, language_id, reply } => {
                        let allow_start = rt.config.start_mode != LspStartMode::Manual;
                        let resolved_root = rt.resolved_root_for(&workspace_root, &server_id, Some(&path));
                        let key = PoolKey::new(resolved_root.clone(), &location, server_id.clone());
                        let res = match rt.ensure_started(&workspace_root, &resolved_root, &location, &server_id, allow_start, false).await {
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
                    PoolCommand::CloseDocument { workspace_root, location, server_id, path } => {
                        let resolved_root = rt.resolved_root_for(&workspace_root, &server_id, Some(&path));
                        let key = PoolKey::new(resolved_root, &location, server_id);
                        if let Some(entry) = rt.entries.get_mut(&key) {
                            let _ = entry.client.close_document(&path);
                            entry.open_files.remove(&path);
                            rt.sync_watcher();
                        }
                    }
                    PoolCommand::GetClient { workspace_root, file_path, location, server_id, allow_start, reply } => {
                        let resolved_root = rt.resolved_root_for(&workspace_root, &server_id, file_path.as_deref());
                        let key = PoolKey::new(resolved_root.clone(), &location, server_id.clone());
                        let res = rt
                            .ensure_started(&workspace_root, &resolved_root, &location, &server_id, allow_start, false)
                            .await
                            .map(|client| (resolved_root.clone(), client));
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
                        let loc_key = LocationKey::from(&location);
                        let key = PoolKey::new(root.clone(), &location, server_id.clone());
                        let matching_keys = |rt: &PoolRuntime| -> Vec<PoolKey> {
                            let mut set = HashSet::new();
                            for k in rt.entries.keys().chain(rt.crashes.keys()) {
                                if k.location == loc_key
                                    && k.server_id == server_id
                                    && (k.root == root || k.root.starts_with(&root))
                                {
                                    set.insert(k.clone());
                                }
                            }
                            let mut keys: Vec<_> = set.into_iter().collect();
                            keys.sort_by(|a, b| a.root.cmp(&b.root));
                            keys
                        };
                        let res = match action {
                            ServerAction::Stop => {
                                let keys = matching_keys(&rt);
                                for k in keys {
                                    if let Some(rec) = rt.crashes.get_mut(&k) {
                                        rec.next_retry_at = None;
                                        rec.pending_restart_files.clear();
                                    }
                                    rt.stop_key(&k).await;
                                }
                                Ok(())
                            }
                            ServerAction::StopAll => {
                                rt.stop_all().await;
                                Ok(())
                            }
                            ServerAction::Start => {
                                rt.crashes.remove(&key);
                                rt.ensure_started(&root, &root, &location, &server_id, true, true)
                                    .await
                                    .map(|_| ())
                            }
                            ServerAction::Restart => {
                                let keys = matching_keys(&rt);
                                if keys.is_empty() {
                                    rt.crashes.remove(&key);
                                    rt.ensure_started(&root, &root, &location, &server_id, true, true)
                                        .await
                                        .map(|_| ())
                                } else {
                                    let mut saved = Vec::with_capacity(keys.len());
                                    for k in keys {
                                        let files = rt
                                            .entries
                                            .get(&k)
                                            .map(|entry| {
                                                entry
                                                    .open_files
                                                    .iter()
                                                    .map(|(p, m)| (p.clone(), m.language_id.clone()))
                                                    .collect::<Vec<_>>()
                                            })
                                            .or_else(|| {
                                                rt.crashes
                                                    .get(&k)
                                                    .map(|rec| rec.pending_restart_files.clone())
                                            })
                                            .unwrap_or_default();
                                        rt.crashes.remove(&k);
                                        rt.stop_key(&k).await;
                                        saved.push((k, files));
                                    }
                                    let mut first_err: Option<LspError> = None;
                                    for (k, files) in saved {
                                        match rt
                                            .ensure_started(
                                                &root,
                                                &k.root,
                                                &location,
                                                &server_id,
                                                true,
                                                true,
                                            )
                                            .await
                                        {
                                            Ok(client) => rt.restore_open_files(&k, &client, files),
                                            Err(err) => {
                                                if first_err.is_none() {
                                                    first_err = Some(err);
                                                }
                                            }
                                        }
                                    }
                                    first_err.map_or(Ok(()), Err)
                                }
                            }
                        };
                        let _ = reply.send(res);
                    }
                    PoolCommand::StopAll { reply } => {
                        rt.stop_all().await;
                        let _ = reply.send(());
                    }
                    PoolCommand::CancelInstall { location, server_id } => {
                        rt.cancel_install(&location, &server_id);
                    }
                    PoolCommand::ClearInstallFailure { location, server_id } => {
                        rt.failed_installs
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&(LocationKey::from(&location), server_id));
                    }
                    PoolCommand::InstallProgress { job_id, progress } => {
                        let waiter_keys: Vec<(PoolKey, Location)> = rt
                            .active_install
                            .as_ref()
                            .filter(|a| a.job_id == job_id)
                            .map(|a| a.waiters.iter().map(|w| (w.key.clone(), w.location.clone())).collect())
                            .unwrap_or_default();
                        for (key, loc) in waiter_keys {
                            rt.set_install_snapshot(&key, key.server_id.clone(), &loc, progress.clone());
                        }
                    }
                    PoolCommand::InstallFinished { job_id, loc_key, server_id, result } => {
                        let active = match rt.active_install.take() {
                            Some(a) if a.job_id == job_id => a,
                            other => {
                                rt.active_install = other;
                                continue;
                            }
                        };
                        match result {
                            Ok(_path) => {
                                rt.failed_installs
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&(loc_key, server_id.clone()));
                                for waiter in active.waiters {
                                    let _ = rt
                                        .ensure_started(
                                            &waiter.workspace_root,
                                            &waiter.key.root,
                                            &waiter.location,
                                            &waiter.key.server_id,
                                            true,
                                            false,
                                        )
                                        .await;
                                }
                            }
                            Err(err) => {
                                let is_cancelled = matches!(err, LspError::Cancelled);
                                let reason = if is_cancelled {
                                    "インストールをキャンセルしました".to_owned()
                                } else {
                                    err.to_string()
                                };
                                rt.failed_installs
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert((loc_key, server_id.clone()), reason.clone());
                                let stage = if is_cancelled {
                                    InstallStage::Cancelled
                                } else {
                                    InstallStage::Failed
                                };
                                let mut map = rt.statuses.lock().unwrap_or_else(|e| e.into_inner());
                                for waiter in active.waiters {
                                    if let Some(snap) = map.get_mut(&waiter.key) {
                                        snap.state = ServerState::Stopped;
                                        snap.progress_title = None;
                                        snap.progress_percent = None;
                                        snap.skip_reason = Some(reason.clone());
                                        snap.last_error = (!is_cancelled).then(|| reason.clone());
                                        snap.install_progress = Some(InstallProgress {
                                            server_id: server_id.clone(),
                                            stage,
                                            percent: None,
                                            message: Some(reason.clone()),
                                        });
                                    }
                                }
                            }
                        }
                        rt.maybe_start_next_install();
                    }
                    PoolCommand::HotSwapUpdate { location, server_id, progress_tx, cancel, reply } => {
                        rt.start_hot_swap_update(location, server_id, progress_tx, cancel, reply).await;
                    }
                    PoolCommand::HotSwapProgress { loc_key, server_id, progress } => {
                        let mut map = rt.statuses.lock().unwrap_or_else(|e| e.into_inner());
                        for (key, snap) in map.iter_mut() {
                            if key.location == loc_key
                                && key.server_id == server_id
                                && snap.state == ServerState::Installing
                            {
                                snap.progress_title = progress.message.clone();
                                snap.progress_percent = progress.percent.map(u32::from);
                                snap.install_progress = Some(progress.clone());
                            }
                        }
                    }
                    PoolCommand::HotSwapFinished { location, server_id, saved, result, reply } => {
                        match result {
                            Ok(new_path) => {
                                for (key, files) in saved {
                                    rt.crashes.remove(&key);
                                    if let Ok(client) = rt
                                        .ensure_started(&key.root, &key.root, &location, &server_id, true, true)
                                        .await
                                    {
                                        rt.restore_open_files(&key, &client, files);
                                    }
                                }
                                rt.sync_statuses();
                                let _ = reply.send(Ok(new_path));
                            }
                            Err(err) => {
                                let msg = err.to_string();
                                let mut map = rt.statuses.lock().unwrap_or_else(|e| e.into_inner());
                                for (key, _) in saved {
                                    if let Some(snap) = map.get_mut(&key) {
                                        snap.state = ServerState::Stopped;
                                        snap.progress_title = None;
                                        snap.progress_percent = None;
                                        snap.last_error = Some(msg.clone());
                                        snap.install_progress = Some(InstallProgress {
                                            server_id: server_id.clone(),
                                            stage: if matches!(err, LspError::Cancelled) {
                                                InstallStage::Cancelled
                                            } else {
                                                InstallStage::Failed
                                            },
                                            percent: None,
                                            message: Some(msg.clone()),
                                        });
                                    }
                                }
                                let _ = reply.send(Err(err));
                            }
                        }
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
                    #[cfg(test)]
                    PoolCommand::SetTestHooks { crash_backoff, installer, reply } => {
                        if let Some(backoff) = crash_backoff {
                            rt.crash_backoff = backoff;
                        }
                        if installer.is_some() {
                            rt.test_installer = installer;
                        }
                        let _ = reply.send(());
                    }
                }
            }
            _ = tokio::time::sleep(step) => {
                rt.poll_watcher();
                rt.check_crashes().await;
                rt.reap_idle().await;
                rt.sync_statuses();
            }
            _ = wake.notified() => {}
        }
    }
}
