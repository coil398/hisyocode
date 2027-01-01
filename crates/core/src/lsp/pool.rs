//! Shared multi-server LSP pool running on a dedicated lightweight Tokio runtime thread.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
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

type ClientAcquireReply = (
    PathBuf,
    Arc<LspClient>,
    Arc<AtomicUsize>,
    Arc<AtomicU64>,
);

struct ReadySlot {
    client: Arc<LspClient>,
    active_requests: Arc<AtomicUsize>,
    last_used_ms: Arc<AtomicU64>,
    root_markers: Vec<String>,
}

enum PrepOutcome {
    Ready {
        spec: ServerSpec,
        bin_path: PathBuf,
        source_kind: ServerSourceKind,
        provenance: Option<LspProvenance>,
    },
    ApprovalRequired {
        project_root: PathBuf,
        display_name: String,
        server_id: String,
        command: String,
    },
    Missing {
        spec: ServerSpec,
        has_proj_cmd: bool,
        is_official: bool,
        has_runtime_override: bool,
    },
    Err(LspError),
}

enum StartWaiter {
    GetClient {
        reply: oneshot::Sender<Result<ClientAcquireReply, LspError>>,
    },
    EnsureOpen {
        path: PathBuf,
        text: Arc<str>,
        language_id: String,
        reply: oneshot::Sender<Result<bool, LspError>>,
    },
    ReloadOpen {
        path: PathBuf,
        text: String,
        language_id: String,
        reply: oneshot::Sender<Result<(), LspError>>,
    },
    Control {
        reply: oneshot::Sender<Result<(), LspError>>,
        restore_files: Vec<(PathBuf, String)>,
    },
    AutoRestart {
        files: Vec<(PathBuf, String)>,
    },
    InstallDone,
}

struct StartingJob {
    generation: u64,
    workspace_root: PathBuf,
    location: Location,
    from_auto_restart: bool,
    waiters: Vec<StartWaiter>,
}

enum PoolCommand {
    EnsureOpen {
        workspace_root: PathBuf,
        location: Location,
        server_id: String,
        path: PathBuf,
        text: Arc<str>,
        language_id: String,
        reply: oneshot::Sender<Result<bool, LspError>>,
    },
    EnsureOpenResolved {
        workspace_root: PathBuf,
        resolved_root: PathBuf,
        location: Location,
        server_id: String,
        path: PathBuf,
        text: Arc<str>,
        language_id: String,
        reply: oneshot::Sender<Result<bool, LspError>>,
    },
    OpenFinished {
        key: PoolKey,
        path: PathBuf,
        language_id: String,
        mtime: Option<SystemTime>,
        len: u64,
        result: Result<(bool, Vec<PathBuf>), LspError>,
        reply: oneshot::Sender<Result<bool, LspError>>,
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
    ReloadOpenResolved {
        workspace_root: PathBuf,
        resolved_root: PathBuf,
        location: Location,
        server_id: String,
        path: PathBuf,
        text: String,
        language_id: String,
        reply: oneshot::Sender<Result<(), LspError>>,
    },
    ReloadFinished {
        key: PoolKey,
        path: PathBuf,
        language_id: String,
        mtime: Option<SystemTime>,
        len: u64,
        result: Result<(), LspError>,
        reply: oneshot::Sender<Result<(), LspError>>,
    },
    CloseDocument {
        workspace_root: PathBuf,
        location: Location,
        server_id: String,
        path: PathBuf,
    },
    CloseDocumentResolved {
        resolved_root: PathBuf,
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
        reply: oneshot::Sender<Result<ClientAcquireReply, LspError>>,
    },
    GetClientResolved {
        workspace_root: PathBuf,
        resolved_root: PathBuf,
        location: Location,
        server_id: String,
        allow_start: bool,
        reply: oneshot::Sender<Result<ClientAcquireReply, LspError>>,
    },
    StartPrepFinished {
        generation: u64,
        key: PoolKey,
        prep: PrepOutcome,
    },
    StartFinished {
        generation: u64,
        key: PoolKey,
        result: Result<(Arc<LspClient>, Option<LspProvenance>, Vec<String>), LspError>,
    },
    FilesRestored {
        key: PoolKey,
        files: Vec<(PathBuf, OpenFileMeta)>,
        reply: Option<oneshot::Sender<Result<(), LspError>>>,
    },
    WatcherReloadFinished {
        updates: Vec<(PoolKey, PathBuf, OpenFileMeta)>,
    },
    RefreshMtime {
        reply: oneshot::Sender<usize>,
    },
    RefreshMtimeFinished {
        updates: Vec<(PoolKey, PathBuf, OpenFileMeta)>,
        reloaded: usize,
        reply: oneshot::Sender<usize>,
    },
    Control {
        root: PathBuf,
        location: Location,
        server_id: String,
        action: ServerAction,
        reply: oneshot::Sender<Result<(), LspError>>,
    },
    InternalRestart {
        root: PathBuf,
        location: Location,
        server_id: String,
        saved: Vec<(PoolKey, Vec<(PathBuf, String)>)>,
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

struct ActiveGuard {
    epoch: Instant,
    active_requests: Arc<AtomicUsize>,
    last_used_ms: Arc<AtomicU64>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.last_used_ms
            .store(self.epoch.elapsed().as_millis() as u64, Ordering::Release);
        self.active_requests.fetch_sub(1, Ordering::AcqRel);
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
    last_used_ms: Arc<AtomicU64>,
    active_requests: Arc<AtomicUsize>,
    open_files: HashMap<PathBuf, OpenFileMeta>,
    stderr_gen: u64,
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
    epoch: Instant,
    tx: mpsc::UnboundedSender<PoolCommand>,
    rt_handle: Option<tokio::runtime::Handle>,
    statuses: Arc<Mutex<HashMap<PoolKey, ServerStatusSnapshot>>>,
    status_gen: Arc<AtomicU64>,
    clients: Arc<Mutex<HashMap<PoolKey, Weak<LspClient>>>>,
    ready: Arc<Mutex<HashMap<PoolKey, ReadySlot>>>,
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
        let epoch = Instant::now();
        let statuses = Arc::new(Mutex::new(HashMap::new()));
        let status_gen = Arc::new(AtomicU64::new(0));
        let clients = Arc::new(Mutex::new(HashMap::new()));
        let ready = Arc::new(Mutex::new(HashMap::new()));
        let failed_installs = Arc::new(Mutex::new(HashMap::new()));
        let shared_config = Arc::new(Mutex::new(config));
        let wake = Arc::new(Notify::new());
        let (rt_tx, rt_rx) = std::sync::mpsc::sync_channel(1);

        let rt_home = home.clone();
        let rt_statuses = Arc::clone(&statuses);
        let rt_status_gen = Arc::clone(&status_gen);
        let rt_clients = Arc::clone(&clients);
        let rt_ready = Arc::clone(&ready);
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
                        let _ = rt_tx.send(None);
                        crate::dlog::err("lsp.rt.build", &err.to_string());
                        return;
                    }
                };
                let _ = rt_tx.send(Some(rt.handle().clone()));
                rt.block_on(pool_loop(
                    rt_home,
                    epoch,
                    loop_tx,
                    rx,
                    rt_statuses,
                    rt_status_gen,
                    rt_clients,
                    rt_ready,
                    rt_failed,
                    rt_config,
                    rt_wake,
                ));
            })
            .expect("spawn hisyocode-lsp-rt thread");

        let rt_handle = rt_rx.recv().ok().flatten();

        Self {
            inner: Arc::new(LspPoolInner {
                home,
                epoch,
                tx,
                rt_handle,
                statuses,
                status_gen,
                clients,
                ready,
                failed_installs,
                config: shared_config,
                thread: Mutex::new(Some(handle)),
            }),
        }
    }

    pub fn home(&self) -> &Path {
        &self.inner.home
    }

    fn now_ms(&self) -> u64 {
        self.inner.epoch.elapsed().as_millis() as u64
    }

    /// Monotonically increasing counter incremented whenever server status snapshots change.
    pub fn status_generation(&self) -> u64 {
        self.inner.status_gen.load(Ordering::Acquire)
    }

    /// Fast O(1) check whether `path` is already `didOpen` in a live client under `root`.
    pub fn is_document_open(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
    ) -> bool {
        let target_loc = LocationKey::from(location);
        let ready = self.inner.ready.lock().unwrap_or_else(|e| e.into_inner());
        ready.iter().any(|(key, slot)| {
            key.location == target_loc
                && key.server_id == server_id
                && (key.root == root || key.root.starts_with(root))
                && path.starts_with(&key.root)
                && matches!(slot.client.state(), ServerState::Ready | ServerState::Indexing)
                && slot.client.is_open(path)
        })
    }

    fn check_ready_open(
        &self,
        workspace_root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
    ) -> Option<Result<bool, LspError>> {
        let target_loc = LocationKey::from(location);
        let cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
        if is_config_disabled(&cfg, workspace_root, workspace_root, server_id) {
            return Some(Err(LspError::Disabled(server_id.to_owned())));
        }
        let ready = self.inner.ready.lock().unwrap_or_else(|e| e.into_inner());
        for (key, slot) in ready.iter() {
            if key.location == target_loc
                && key.server_id == server_id
                && (key.root == workspace_root || key.root.starts_with(workspace_root))
                && path.starts_with(&key.root)
                && matches!(slot.client.state(), ServerState::Ready | ServerState::Indexing)
                && slot.client.is_open(path)
            {
                if is_config_disabled(&cfg, workspace_root, &key.root, server_id) {
                    return Some(Err(LspError::Disabled(server_id.to_owned())));
                }
                return Some(Ok(false));
            }
        }
        None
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
    /// WSL server RSS values are fetched with one `wsl.exe` invocation per distro.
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
        let mut wsl_groups: HashMap<String, (String, Vec<(usize, u32)>)> = HashMap::new();
        for (idx, snap) in out.iter_mut().enumerate() {
            if !matches!(
                snap.state,
                ServerState::Starting | ServerState::Indexing | ServerState::Ready
            ) {
                continue;
            }
            let Some((_, _, client)) = clients
                .iter()
                .find(|(r, sid, _)| r == &snap.root && sid == &snap.server_id)
            else {
                continue;
            };
            match client.location() {
                Location::Native => {
                    snap.rss_bytes = client.pid().and_then(resources::process_rss_bytes);
                }
                Location::Wsl { distro } => {
                    if let Some(pid) = client.linux_pid() {
                        let key = distro.to_ascii_lowercase();
                        let entry = wsl_groups
                            .entry(key)
                            .or_insert_with(|| (distro.clone(), Vec::new()));
                        entry.1.push((idx, pid));
                    }
                }
            }
        }
        for (_, (distro, items)) in wsl_groups {
            let pids: Vec<u32> = items.iter().map(|(_, pid)| *pid).collect();
            let rss_map = resources::wsl_processes_rss_bytes(&distro, &pids);
            for (idx, pid) in items {
                out[idx].rss_bytes = rss_map.get(&pid).copied();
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
        if let Some(early) = self.check_ready_open(root, location, server_id, path) {
            return early.map(|_| ());
        }
        self.ensure_open_arc(root, location, server_id, path, Arc::from(text), language_id)
            .await
            .map(|_| ())
    }

    pub async fn ensure_open_arc(
        &self,
        root: &Path,
        location: &Location,
        server_id: &str,
        path: &Path,
        text: Arc<str>,
        language_id: &str,
    ) -> Result<bool, LspError> {
        if let Some(early) = self.check_ready_open(root, location, server_id, path) {
            return early;
        }
        let (reply, rx) = oneshot::channel();
        self.inner
            .tx
            .send(PoolCommand::EnsureOpen {
                workspace_root: root.to_path_buf(),
                location: location.clone(),
                server_id: server_id.to_owned(),
                path: path.to_path_buf(),
                text,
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

    fn try_fast_acquire(
        &self,
        workspace_root: &Path,
        file_path: Option<&Path>,
        location: &Location,
        server_id: &str,
    ) -> Result<Option<(ActiveGuard, Arc<LspClient>)>, LspError> {
        let target_loc = LocationKey::from(location);
        let cfg_disabled_global = {
            let cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
            if is_config_disabled(&cfg, workspace_root, workspace_root, server_id) {
                return Err(LspError::Disabled(server_id.to_owned()));
            }
            cfg.disabled_project_servers.clone()
        };

        let candidate = {
            let ready = self.inner.ready.lock().unwrap_or_else(|e| e.into_inner());
            let matched = match file_path {
                None => ready
                    .iter()
                    .find(|(k, _)| {
                        k.location == target_loc
                            && k.server_id == server_id
                            && k.root == workspace_root
                    })
                    .map(|(k, s)| (k.clone(), s.client.clone(), s.active_requests.clone(), s.last_used_ms.clone(), s.root_markers.clone())),
                Some(fp) => ready
                    .iter()
                    .filter(|(k, _)| {
                        k.location == target_loc
                            && k.server_id == server_id
                            && (k.root == workspace_root || k.root.starts_with(workspace_root))
                            && fp.starts_with(&k.root)
                    })
                    .max_by_key(|(k, _)| k.root.as_os_str().len())
                    .map(|(k, s)| (k.clone(), s.client.clone(), s.active_requests.clone(), s.last_used_ms.clone(), s.root_markers.clone())),
            };
            let Some((key, client, active, last_used, markers)) = matched else {
                return Ok(None);
            };
            if !matches!(client.state(), ServerState::Ready | ServerState::Indexing) {
                return Ok(None);
            }
            let key_str = key.root.to_string_lossy();
            if cfg_disabled_global
                .get(key_str.as_ref())
                .is_some_and(|list| list.iter().any(|id| id == server_id))
            {
                return Err(LspError::Disabled(server_id.to_owned()));
            }
            let needs_marker_check =
                file_path.is_some_and(|fp| !client.is_open(fp) && !markers.is_empty());
            if !needs_marker_check {
                active.fetch_add(1, Ordering::AcqRel);
                last_used.store(self.now_ms(), Ordering::Release);
                return Ok(Some((
                    ActiveGuard {
                        epoch: self.inner.epoch,
                        active_requests: active,
                        last_used_ms: last_used,
                    },
                    client,
                )));
            }
            (key, markers)
        };

        // File is not yet open in this client; verify no nearer subcrate root marker exists
        // outside the `ready` lock.
        let (key, markers) = candidate;
        if let Some(fp) = file_path {
            if catalog::resolve_project_root(fp, &key.root, &markers) != key.root {
                return Ok(None);
            }
        }
        let ready = self.inner.ready.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = ready.get(&key) else {
            return Ok(None);
        };
        if !matches!(slot.client.state(), ServerState::Ready | ServerState::Indexing) {
            return Ok(None);
        }
        slot.active_requests.fetch_add(1, Ordering::AcqRel);
        slot.last_used_ms.store(self.now_ms(), Ordering::Release);
        Ok(Some((
            ActiveGuard {
                epoch: self.inner.epoch,
                active_requests: Arc::clone(&slot.active_requests),
                last_used_ms: Arc::clone(&slot.last_used_ms),
            },
            Arc::clone(&slot.client),
        )))
    }

    async fn acquire_guard(
        &self,
        root: &Path,
        file_path: Option<&Path>,
        location: &Location,
        server_id: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<(ActiveGuard, Arc<LspClient>), LspError> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(LspError::Cancelled);
        }
        if let Some(hit) = self.try_fast_acquire(root, file_path, location, server_id)? {
            return Ok(hit);
        }
        let (allow_start, request_timeout) = {
            let cfg = self.inner.config.lock().unwrap_or_else(|e| e.into_inner());
            (cfg.start_mode != LspStartMode::Manual, cfg.request_timeout)
        };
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

        let cancel_fut = async {
            match cancel {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let sleep_fut = self.inner.rt_handle.as_ref().map(|handle| {
            let _enter = handle.enter();
            tokio::time::sleep(request_timeout)
        });
        let (_, client, active_requests, last_used_ms) = tokio::select! {
            res = rx => res.unwrap_or(Err(LspError::Closed))?,
            _ = async {
                match sleep_fut {
                    Some(s) => s.await,
                    None => std::future::pending::<()>().await,
                }
            } => return Err(LspError::Timeout),
            _ = cancel_fut => return Err(LspError::Cancelled),
        };
        active_requests.fetch_add(1, Ordering::AcqRel);
        last_used_ms.store(self.now_ms(), Ordering::Release);
        Ok((
            ActiveGuard {
                epoch: self.inner.epoch,
                active_requests,
                last_used_ms,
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
            .acquire_guard(root, Some(path), location, server_id, cancel.as_ref())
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
            .acquire_guard(root, Some(path), location, server_id, cancel.as_ref())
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
            .acquire_guard(root, Some(path), location, server_id, cancel.as_ref())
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
            .acquire_guard(root, Some(path), location, server_id, cancel.as_ref())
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
            .acquire_guard(root, Some(path), location, server_id, cancel.as_ref())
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
            .acquire_guard(root, Some(path), location, server_id, cancel.as_ref())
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
        let (_guard, client) = self
            .acquire_guard(root, None, location, server_id, cancel.as_ref())
            .await?;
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

fn is_config_disabled(
    cfg: &LspPoolConfig,
    workspace_root: &Path,
    resolved_root: &Path,
    server_id: &str,
) -> bool {
    if cfg.disabled_servers.iter().any(|id| id == server_id) {
        return true;
    }
    for root in [workspace_root, resolved_root] {
        let key = root.to_string_lossy();
        if cfg
            .disabled_project_servers
            .get(key.as_ref())
            .is_some_and(|list| list.iter().any(|id| id == server_id))
        {
            return true;
        }
    }
    false
}

fn resolve_spec_with_overrides(
    home: &Path,
    overrides: &HashMap<String, ServerSpec>,
    project_root: &Path,
    server_id: &str,
) -> Result<ServerSpec, LspError> {
    if let Some(ov) = overrides.get(server_id) {
        return Ok(ov.clone());
    }
    catalog::load_catalog(home, Some(project_root))
        .into_iter()
        .find(|s| s.id == server_id)
        .ok_or_else(|| LspError::NotFound(server_id.to_owned()))
}

fn resolve_root_blocking(
    home: &Path,
    overrides: &HashMap<String, ServerSpec>,
    workspace_root: &Path,
    server_id: &str,
    file_path: Option<&Path>,
) -> PathBuf {
    let Some(file_path) = file_path else {
        return workspace_root.to_path_buf();
    };
    let Ok(spec) = resolve_spec_with_overrides(home, overrides, workspace_root, server_id) else {
        return workspace_root.to_path_buf();
    };
    catalog::resolve_project_root(file_path, workspace_root, &spec.root_markers)
}

fn prepare_start_blocking(
    home: &Path,
    overrides: &HashMap<String, ServerSpec>,
    config: &LspPoolConfig,
    workspace_root: &Path,
    resolved_root: &Path,
    location: &Location,
    server_id: &str,
) -> PrepOutcome {
    let spec_root = if resolved_root.join(".hisyocode").join("lsp.toml").exists() {
        resolved_root
    } else {
        workspace_root
    };
    let spec = match resolve_spec_with_overrides(home, overrides, spec_root, server_id) {
        Ok(s) => s,
        Err(err) => return PrepOutcome::Err(err),
    };

    // Single TOML lookup per root, reused for both approval check and auto-install guard.
    let mut check_roots = vec![resolved_root];
    if workspace_root != resolved_root {
        check_roots.push(workspace_root);
    }
    let mut has_proj_cmd = false;
    for dir in check_roots {
        if let Some(command) = catalog::project_command_override(dir, &spec.id) {
            has_proj_cmd = true;
            let root_key = dir.to_string_lossy();
            let expected = catalog::project_command_approval_key(&spec.id, &command);
            let approved = config
                .approved_project_commands
                .get(root_key.as_ref())
                .is_some_and(|list| list.iter().any(|entry| entry == &expected));
            if !approved {
                return PrepOutcome::ApprovalRequired {
                    project_root: dir.to_path_buf(),
                    display_name: spec.display_name.clone(),
                    server_id: spec.id.clone(),
                    command,
                };
            }
        }
    }

    let resolved = manager::resolve_binary_with_provenance(
        &spec,
        Some(resolved_root),
        home,
        location,
        config.prefer_managed,
    );
    match resolved.path {
        Some(bin_path) => PrepOutcome::Ready {
            spec,
            bin_path,
            source_kind: resolved.source,
            provenance: resolved.provenance,
        },
        None => PrepOutcome::Missing {
            spec,
            has_proj_cmd,
            is_official: catalog::is_official_preset(server_id),
            has_runtime_override: overrides.contains_key(server_id),
        },
    }
}

fn spawn_shutdown(client: Arc<LspClient>) {
    tokio::spawn(async move {
        client.shutdown().await;
    });
}

fn spawn_ensure_open(
    loop_tx: mpsc::UnboundedSender<PoolCommand>,
    key: PoolKey,
    client: Arc<LspClient>,
    path: PathBuf,
    text: Arc<str>,
    language_id: String,
    reply: oneshot::Sender<Result<bool, LspError>>,
) {
    tokio::task::spawn_blocking(move || {
        let result = client.ensure_open_with_evictions(&path, Arc::clone(&text), &language_id);
        let (mtime, len) = if matches!(&result, Ok((true, _))) {
            let meta = std::fs::metadata(&path).ok();
            (
                meta.as_ref().and_then(|m| m.modified().ok()),
                meta.as_ref().map_or(text.len() as u64, |m| m.len()),
            )
        } else {
            (None, 0)
        };
        let _ = loop_tx.send(PoolCommand::OpenFinished {
            key,
            path,
            language_id,
            mtime,
            len,
            result,
            reply,
        });
    });
}

fn spawn_reload_open(
    loop_tx: mpsc::UnboundedSender<PoolCommand>,
    key: PoolKey,
    client: Arc<LspClient>,
    path: PathBuf,
    text: String,
    language_id: String,
    reply: oneshot::Sender<Result<(), LspError>>,
) {
    tokio::task::spawn_blocking(move || {
        let result = client.reload_open(&path, &text, &language_id);
        let (mtime, len) = if result.is_ok() {
            let meta = std::fs::metadata(&path).ok();
            (
                meta.as_ref().and_then(|m| m.modified().ok()),
                meta.as_ref().map_or(text.len() as u64, |m| m.len()),
            )
        } else {
            (None, 0)
        };
        let _ = loop_tx.send(PoolCommand::ReloadFinished {
            key,
            path,
            language_id,
            mtime,
            len,
            result,
            reply,
        });
    });
}

fn spawn_restore_open_files(
    loop_tx: mpsc::UnboundedSender<PoolCommand>,
    key: PoolKey,
    client: Arc<LspClient>,
    files: Vec<(PathBuf, String)>,
    reply: Option<oneshot::Sender<Result<(), LspError>>>,
) {
    if files.is_empty() {
        if let Some(reply) = reply {
            let _ = reply.send(Ok(()));
        }
        return;
    }
    tokio::task::spawn_blocking(move || {
        let mut restored = Vec::new();
        for (path, lang) in files {
            let Ok(file) = file_view::load_limited(&path, file_view::MAX_BYTES) else {
                continue;
            };
            let text_len = file.text.len() as u64;
            if matches!(client.ensure_open(&path, &file.text, &lang), Ok(true)) {
                let meta = std::fs::metadata(&path).ok();
                restored.push((
                    path,
                    OpenFileMeta {
                        language_id: lang,
                        mtime: meta.as_ref().and_then(|m| m.modified().ok()),
                        len: meta.as_ref().map_or(text_len, |m| m.len()),
                    },
                ));
            }
        }
        let _ = loop_tx.send(PoolCommand::FilesRestored {
            key,
            files: restored,
            reply,
        });
    });
}

fn spawn_hot_swap_worker(
    home: PathBuf,
    loop_tx: mpsc::UnboundedSender<PoolCommand>,
    location: Location,
    loc_key: LocationKey,
    server_id: String,
    saved: Vec<(PoolKey, Vec<(PathBuf, String)>)>,
    progress_tx: Option<async_channel::Sender<InstallProgress>>,
    cancel: Option<CancelToken>,
    reply: oneshot::Sender<Result<PathBuf, LspError>>,
    #[cfg(test)] test_installer: Option<TestInstallerFn>,
) {
    let prog_loop_tx = loop_tx.clone();
    let (bridge_tx, bridge_rx) = async_channel::unbounded::<InstallProgress>();
    let bridge_loc_key = loc_key;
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

struct PoolRuntime {
    home: PathBuf,
    epoch: Instant,
    loop_tx: mpsc::UnboundedSender<PoolCommand>,
    config: LspPoolConfig,
    overrides: HashMap<String, ServerSpec>,
    entries: HashMap<PoolKey, PoolEntry>,
    starting: HashMap<PoolKey, StartingJob>,
    next_start_gen: u64,
    statuses: Arc<Mutex<HashMap<PoolKey, ServerStatusSnapshot>>>,
    status_gen: Arc<AtomicU64>,
    clients: Arc<Mutex<HashMap<PoolKey, Weak<LspClient>>>>,
    ready: Arc<Mutex<HashMap<PoolKey, ReadySlot>>>,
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
    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn bump_status_gen(&self) {
        self.status_gen.fetch_add(1, Ordering::Release);
    }

    fn known_root_for_file(
        &self,
        workspace_root: &Path,
        location: &Location,
        server_id: &str,
        file_path: &Path,
    ) -> Option<PathBuf> {
        let target_loc = LocationKey::from(location);
        self.entries
            .iter()
            .find(|(k, e)| {
                k.location == target_loc
                    && k.server_id == server_id
                    && (k.root == workspace_root || k.root.starts_with(workspace_root))
                    && e.open_files.contains_key(file_path)
            })
            .map(|(k, _)| k.root.clone())
    }

    fn is_server_disabled(
        &self,
        workspace_root: &Path,
        resolved_root: &Path,
        server_id: &str,
    ) -> bool {
        is_config_disabled(&self.config, workspace_root, resolved_root, server_id)
    }

    fn sync_statuses(&mut self) {
        let mut changed = false;
        {
            let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
            for (key, entry) in &mut self.entries {
                let stderr_gen = entry.client.stderr_generation();
                let refresh_stderr = stderr_gen != entry.stderr_gen;
                if let Some(snap) = map.get_mut(key) {
                    let prev_state = snap.state;
                    let prev_title = snap.progress_title.clone();
                    let prev_pct = snap.progress_percent;
                    let prev_err = snap.last_error.clone();
                    let prev_prov = snap.provenance.clone();
                    entry.client.apply_status_fields(snap, refresh_stderr);
                    snap.provenance = entry.provenance.clone();
                    if refresh_stderr {
                        entry.stderr_gen = stderr_gen;
                    }
                    if refresh_stderr
                        || snap.state != prev_state
                        || snap.progress_title != prev_title
                        || snap.progress_percent != prev_pct
                        || snap.last_error != prev_err
                        || snap.provenance != prev_prov
                    {
                        changed = true;
                    }
                } else {
                    let mut snap = entry.client.status_snapshot(None);
                    snap.provenance = entry.provenance.clone();
                    entry.stderr_gen = stderr_gen;
                    map.insert(key.clone(), snap);
                    changed = true;
                }
            }
        }
        if changed {
            self.bump_status_gen();
        }
    }

    fn set_starting_snapshot(&self, key: &PoolKey, display_name: String, location: &Location) {
        let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key.clone()).or_insert_with(|| ServerStatusSnapshot {
            server_id: key.server_id.clone(),
            display_name,
            root: key.root.clone(),
            location: location.clone(),
            state: ServerState::Starting,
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
        entry.state = ServerState::Starting;
        entry.last_error = None;
        entry.install_progress = None;
        entry.skip_reason = None;
        entry.project_command_unapproved = false;
        drop(map);
        self.bump_status_gen();
    }

    fn set_approval_required_snapshot(
        &self,
        key: &PoolKey,
        display_name: String,
        location: &Location,
        err: &LspError,
    ) {
        let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            key.clone(),
            ServerStatusSnapshot {
                server_id: key.server_id.clone(),
                display_name,
                root: key.root.clone(),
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
        drop(map);
        self.bump_status_gen();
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
        drop(map);
        self.bump_status_gen();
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
        drop(map);
        self.bump_status_gen();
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
            existing.stderr_tail = Vec::new();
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
        drop(map);
        self.bump_status_gen();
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

    fn check_crashes(&mut self) {
        let crashed_keys: Vec<PoolKey> = self
            .entries
            .iter()
            .filter(|(_, e)| e.client.state() == ServerState::Failed)
            .map(|(k, _)| k.clone())
            .collect();
        for key in crashed_keys {
            self.handle_failed_entry(&key);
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
            self.begin_or_join_start(
                &key.root,
                &key.root,
                &location,
                &key.server_id,
                true,
                true,
                StartWaiter::AutoRestart { files },
            );
        }
    }

    fn handle_failed_entry(&mut self, key: &PoolKey) -> bool {
        let Some(entry) = self.entries.remove(key) else {
            return false;
        };
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        self.ready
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
        spawn_shutdown(entry.client);
        self.sync_watcher();
        self.record_crash(key.clone(), location, display, last_error, open_files)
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

    fn fail_waiters(waiters: Vec<StartWaiter>, err: LspError) {
        for waiter in waiters {
            match waiter {
                StartWaiter::GetClient { reply } => {
                    let _ = reply.send(Err(err.clone()));
                }
                StartWaiter::EnsureOpen { reply, .. } => {
                    let _ = reply.send(Err(err.clone()));
                }
                StartWaiter::ReloadOpen { reply, .. } => {
                    let _ = reply.send(Err(err.clone()));
                }
                StartWaiter::Control { reply, .. } => {
                    let _ = reply.send(Err(err.clone()));
                }
                StartWaiter::AutoRestart { .. } | StartWaiter::InstallDone => {}
            }
        }
    }

    fn fulfill_waiters(
        &self,
        key: &PoolKey,
        client: &Arc<LspClient>,
        active_requests: &Arc<AtomicUsize>,
        last_used_ms: &Arc<AtomicU64>,
        waiters: Vec<StartWaiter>,
    ) {
        for waiter in waiters {
            match waiter {
                StartWaiter::GetClient { reply } => {
                    let _ = reply.send(Ok((
                        key.root.clone(),
                        Arc::clone(client),
                        Arc::clone(active_requests),
                        Arc::clone(last_used_ms),
                    )));
                }
                StartWaiter::EnsureOpen {
                    path,
                    text,
                    language_id,
                    reply,
                } => {
                    spawn_ensure_open(
                        self.loop_tx.clone(),
                        key.clone(),
                        Arc::clone(client),
                        path,
                        text,
                        language_id,
                        reply,
                    );
                }
                StartWaiter::ReloadOpen {
                    path,
                    text,
                    language_id,
                    reply,
                } => {
                    spawn_reload_open(
                        self.loop_tx.clone(),
                        key.clone(),
                        Arc::clone(client),
                        path,
                        text,
                        language_id,
                        reply,
                    );
                }
                StartWaiter::Control {
                    reply,
                    restore_files,
                } => {
                    spawn_restore_open_files(
                        self.loop_tx.clone(),
                        key.clone(),
                        Arc::clone(client),
                        restore_files,
                        Some(reply),
                    );
                }
                StartWaiter::AutoRestart { files } => {
                    spawn_restore_open_files(
                        self.loop_tx.clone(),
                        key.clone(),
                        Arc::clone(client),
                        files,
                        None,
                    );
                }
                StartWaiter::InstallDone => {}
            }
        }
    }

    fn begin_or_join_start(
        &mut self,
        workspace_root: &Path,
        resolved_root: &Path,
        location: &Location,
        server_id: &str,
        allow_start: bool,
        from_auto_restart: bool,
        waiter: StartWaiter,
    ) {
        if self.is_server_disabled(workspace_root, resolved_root, server_id) {
            Self::fail_waiters(vec![waiter], LspError::Disabled(server_id.to_owned()));
            return;
        }
        let key = PoolKey::new(resolved_root.to_path_buf(), location, server_id.to_owned());
        if let Some(entry) = self.entries.get(&key) {
            let state = entry.client.state();
            if !matches!(state, ServerState::Failed | ServerState::Stopped) {
                entry.last_used_ms.store(self.now_ms(), Ordering::Release);
                let client = Arc::clone(&entry.client);
                let active_requests = Arc::clone(&entry.active_requests);
                let last_used_ms = Arc::clone(&entry.last_used_ms);
                self.fulfill_waiters(&key, &client, &active_requests, &last_used_ms, vec![waiter]);
                return;
            }
            if state == ServerState::Failed {
                let suppressed = self.handle_failed_entry(&key);
                if suppressed {
                    Self::fail_waiters(
                        vec![waiter],
                        LspError::NotRunning(format!("{server_id}: {CRASH_LOOP_MESSAGE}")),
                    );
                    return;
                }
                if !from_auto_restart {
                    Self::fail_waiters(vec![waiter], LspError::NotRunning(server_id.to_owned()));
                    return;
                }
            } else if let Some(dead) = self.stop_key(&key) {
                spawn_shutdown(dead);
            }
        }
        if !allow_start {
            Self::fail_waiters(vec![waiter], LspError::NotRunning(server_id.to_owned()));
            return;
        }
        if !from_auto_restart {
            if let Some(rec) = self.crashes.get(&key) {
                if rec.suppressed {
                    Self::fail_waiters(
                        vec![waiter],
                        LspError::NotRunning(format!("{server_id}: {CRASH_LOOP_MESSAGE}")),
                    );
                    return;
                }
                if rec.next_retry_at.is_some_and(|t| Instant::now() < t) {
                    Self::fail_waiters(vec![waiter], LspError::NotRunning(server_id.to_owned()));
                    return;
                }
            }
        }
        if let Some(job) = self.starting.get_mut(&key) {
            job.waiters.push(waiter);
            return;
        }

        self.next_start_gen = self.next_start_gen.wrapping_add(1);
        let generation = self.next_start_gen;
        self.starting.insert(
            key.clone(),
            StartingJob {
                generation,
                workspace_root: workspace_root.to_path_buf(),
                location: location.clone(),
                from_auto_restart,
                waiters: vec![waiter],
            },
        );

        let home = self.home.clone();
        let overrides = self.overrides.clone();
        let config = self.config.clone();
        let ws_root = workspace_root.to_path_buf();
        let res_root = resolved_root.to_path_buf();
        let loc = location.clone();
        let sid = server_id.to_owned();
        let loop_tx = self.loop_tx.clone();
        tokio::task::spawn_blocking(move || {
            let prep = prepare_start_blocking(&home, &overrides, &config, &ws_root, &res_root, &loc, &sid);
            let _ = loop_tx.send(PoolCommand::StartPrepFinished {
                generation,
                key,
                prep,
            });
        });
    }

    fn handle_start_prep_finished(&mut self, generation: u64, key: PoolKey, prep: PrepOutcome) {
        let Some(job) = self.starting.get(&key) else {
            return;
        };
        if job.generation != generation {
            return;
        }
        let workspace_root = job.workspace_root.clone();
        let location = job.location.clone();
        let from_auto_restart = job.from_auto_restart;

        match prep {
            PrepOutcome::Ready {
                spec,
                bin_path,
                source_kind,
                provenance,
            } => {
                self.evict_for_limit(&key);
                self.set_starting_snapshot(&key, spec.display_name.clone(), &location);
                let request_timeout = self.config.request_timeout;
                let root_markers = spec.root_markers.clone();
                let loop_tx = self.loop_tx.clone();
                let key_clone = key.clone();
                tokio::spawn(async move {
                    let res = LspClient::start(ClientStartArgs {
                        server_id: spec.id,
                        display_name: spec.display_name,
                        root: key_clone.root.clone(),
                        location: location.clone(),
                        resolved_path: Some(bin_path.clone()),
                        source_kind,
                        spawn: SpawnSpec {
                            program: bin_path.to_string_lossy().into_owned(),
                            args: spec.args,
                            cwd: key_clone.root.clone(),
                            location,
                            env: Vec::new(),
                        },
                        initialization_options: spec.initialization_options,
                        request_timeout,
                    })
                    .await
                    .map(|client| (Arc::new(client), provenance, root_markers));
                    let _ = loop_tx.send(PoolCommand::StartFinished {
                        generation,
                        key: key_clone,
                        result: res,
                    });
                });
            }
            PrepOutcome::ApprovalRequired {
                project_root,
                display_name,
                server_id,
                command,
            } => {
                let err = LspError::ApprovalRequired {
                    project_root,
                    server_id,
                    command,
                };
                self.set_approval_required_snapshot(&key, display_name, &location, &err);
                if let Some(job) = self.starting.remove(&key) {
                    Self::fail_waiters(job.waiters, err);
                }
            }
            PrepOutcome::Missing {
                spec,
                has_proj_cmd,
                is_official,
                has_runtime_override,
            } => {
                let loc_key = LocationKey::from(&location);
                let already_failed = self
                    .failed_installs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains_key(&(loc_key, key.server_id.clone()));
                let err = if self.config.auto_install
                    && is_official
                    && !has_proj_cmd
                    && !has_runtime_override
                    && spec.can_install()
                    && !already_failed
                {
                    let server_id = key.server_id.clone();
                    self.enqueue_auto_install(
                        &workspace_root,
                        key.clone(),
                        &location,
                        spec.display_name,
                    );
                    LspError::Installing(server_id)
                } else {
                    LspError::NotFound(spec.command)
                };
                if let Some(job) = self.starting.remove(&key) {
                    if from_auto_restart {
                        let files: Vec<_> = job
                            .waiters
                            .into_iter()
                            .flat_map(|w| match w {
                                StartWaiter::AutoRestart { files } => files,
                                _ => Vec::new(),
                            })
                            .collect();
                        if !matches!(err, LspError::Installing(_)) {
                            self.record_crash(
                                key,
                                location,
                                spec_fallback_name(&err),
                                err.to_string(),
                                files,
                            );
                        }
                    } else {
                        Self::fail_waiters(job.waiters, err);
                    }
                }
            }
            PrepOutcome::Err(err) => {
                if let Some(job) = self.starting.remove(&key) {
                    Self::fail_waiters(job.waiters, err);
                }
            }
        }
    }

    fn handle_start_finished(
        &mut self,
        generation: u64,
        key: PoolKey,
        result: Result<(Arc<LspClient>, Option<LspProvenance>, Vec<String>), LspError>,
    ) {
        let is_current = self
            .starting
            .get(&key)
            .is_some_and(|j| j.generation == generation);
        if !is_current {
            if let Ok((client, _, _)) = result {
                spawn_shutdown(client);
            }
            return;
        }
        let job = self.starting.remove(&key).unwrap();
        match result {
            Ok((client, provenance, root_markers)) => {
                self.evict_for_limit(&key);
                let now_ms = self.now_ms();
                let active_requests = Arc::new(AtomicUsize::new(0));
                let last_used_ms = Arc::new(AtomicU64::new(now_ms));
                self.clients
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key.clone(), Arc::downgrade(&client));
                self.ready.lock().unwrap_or_else(|e| e.into_inner()).insert(
                    key.clone(),
                    ReadySlot {
                        client: Arc::clone(&client),
                        active_requests: Arc::clone(&active_requests),
                        last_used_ms: Arc::clone(&last_used_ms),
                        root_markers: root_markers.clone(),
                    },
                );
                self.entries.insert(
                    key.clone(),
                    PoolEntry {
                        client: Arc::clone(&client),
                        provenance,
                        last_used_ms: Arc::clone(&last_used_ms),
                        active_requests: Arc::clone(&active_requests),
                        open_files: HashMap::new(),
                        stderr_gen: u64::MAX,
                    },
                );
                self.sync_statuses();
                self.fulfill_waiters(&key, &client, &active_requests, &last_used_ms, job.waiters);
            }
            Err(err) => {
                if job.from_auto_restart {
                    let files: Vec<_> = job
                        .waiters
                        .iter()
                        .flat_map(|w| match w {
                            StartWaiter::AutoRestart { files } => files.clone(),
                            _ => Vec::new(),
                        })
                        .collect();
                    let display = key.server_id.clone();
                    self.record_crash(key, job.location, display, err.to_string(), files);
                }
                Self::fail_waiters(job.waiters, err);
            }
        }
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
                    snap.stderr_tail = Vec::new();
                    snap.install_progress = Some(InstallProgress {
                        server_id: server_id.to_owned(),
                        stage: InstallStage::Cancelled,
                        percent: None,
                        message: Some(reason.clone()),
                    });
                }
            }
            drop(map);
            self.bump_status_gen();
        }
    }

    fn cancel_all_installs(&mut self) {
        if let Some(active) = &self.active_install {
            active.cancel.cancel();
        }
        let queued: Vec<InstallJob> = self.install_queue.drain(..).collect();
        if !queued.is_empty() {
            let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
            for job in queued {
                for waiter in job.waiters {
                    if let Some(snap) = map.get_mut(&waiter.key) {
                        snap.state = ServerState::Stopped;
                        snap.progress_title = None;
                        snap.progress_percent = None;
                        snap.stderr_tail = Vec::new();
                    }
                }
            }
            drop(map);
            self.bump_status_gen();
        }
    }

    fn cancel_starting(&mut self, key: &PoolKey) {
        if let Some(job) = self.starting.remove(key) {
            Self::fail_waiters(job.waiters, LspError::Closed);
        }
    }

    fn evict_for_limit(&mut self, incoming: &PoolKey) {
        let limit = self.config.max_running;
        if limit == 0 {
            return;
        }
        while self.entries.len() >= limit {
            let victim = {
                let mut ready = self.ready.lock().unwrap_or_else(|e| e.into_inner());
                let chosen = self
                    .entries
                    .iter()
                    .filter(|(k, _)| *k != incoming)
                    .min_by_key(|(_, e)| {
                        (
                            e.active_requests.load(Ordering::Acquire) > 0,
                            e.last_used_ms.load(Ordering::Acquire),
                        )
                    })
                    .map(|(k, _)| k.clone());
                if let Some(ref k) = chosen {
                    ready.remove(k);
                }
                chosen
            };
            let Some(victim_key) = victim else {
                break;
            };
            if let Some(client) = self.stop_key(&victim_key) {
                spawn_shutdown(client);
            }
        }
    }

    fn stop_key(&mut self, key: &PoolKey) -> Option<Arc<LspClient>> {
        self.ready
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        let entry = self.entries.remove(key)?;
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        let display_name = entry.client.display_name().to_owned();
        let root = entry.client.root().to_path_buf();
        let location = entry.client.location().clone();
        self.mark_stopped(key, display_name, root, location);
        self.sync_watcher();
        Some(entry.client)
    }

    fn reap_idle(&mut self) {
        let timeout = self.config.idle_timeout;
        if timeout.is_zero() {
            return;
        }
        let now_ms = self.now_ms();
        let timeout_ms = timeout.as_millis() as u64;
        let victims: Vec<PoolKey> = {
            let mut ready = self.ready.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<PoolKey> = self
                .entries
                .iter()
                .filter_map(|(k, e)| {
                    let active = e.active_requests.load(Ordering::Acquire);
                    let last = e.last_used_ms.load(Ordering::Acquire);
                    (active == 0 && now_ms.saturating_sub(last) >= timeout_ms)
                        .then(|| k.clone())
                })
                .collect();
            for k in &keys {
                ready.remove(k);
            }
            keys
        };
        for key in victims {
            if let Some(client) = self.stop_key(&key) {
                spawn_shutdown(client);
            }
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
            self.spawn_refresh_all_mtime(None);
            return;
        }
        let path_set: HashSet<PathBuf> = changed.paths.iter().cloned().collect();
        let jobs: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(key, entry)| {
                let matching_open: Vec<(PathBuf, String)> = entry
                    .open_files
                    .iter()
                    .filter(|(open_path, _)| path_set.contains(*open_path))
                    .map(|(p, meta)| (p.clone(), meta.language_id.clone()))
                    .collect();
                let root = entry.client.root();
                let watched: Vec<PathBuf> = changed
                    .paths
                    .iter()
                    .filter(|p| p.starts_with(root))
                    .cloned()
                    .collect();
                if matching_open.is_empty() && watched.is_empty() {
                    None
                } else {
                    Some((key.clone(), Arc::clone(&entry.client), matching_open, watched))
                }
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let loop_tx = self.loop_tx.clone();
        tokio::task::spawn_blocking(move || {
            let mut updates = Vec::new();
            for (key, client, matching_open, watched) in jobs {
                for (path, lang) in matching_open {
                    if let Some(meta) = reload_client_file(&client, &path, &lang) {
                        updates.push((key.clone(), path, meta));
                    }
                }
                if !watched.is_empty() {
                    let _ = client.did_change_watched_files(&watched);
                }
            }
            if !updates.is_empty() {
                let _ = loop_tx.send(PoolCommand::WatcherReloadFinished { updates });
            }
        });
    }

    fn spawn_refresh_all_mtime(&self, reply: Option<oneshot::Sender<usize>>) {
        let jobs: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(key, entry)| {
                if entry.open_files.is_empty() {
                    return None;
                }
                let files: Vec<(PathBuf, String, Option<SystemTime>, u64)> = entry
                    .open_files
                    .iter()
                    .map(|(p, m)| (p.clone(), m.language_id.clone(), m.mtime, m.len))
                    .collect();
                Some((key.clone(), Arc::clone(&entry.client), files))
            })
            .collect();
        if jobs.is_empty() {
            if let Some(reply) = reply {
                let _ = reply.send(0);
            }
            return;
        }
        let loop_tx = self.loop_tx.clone();
        tokio::task::spawn_blocking(move || {
            let mut updates = Vec::new();
            let mut reloaded = 0usize;
            for (key, client, files) in jobs {
                let mut changed_paths = Vec::new();
                for (path, lang, prev_mtime, prev_len) in files {
                    let Ok(fs_meta) = std::fs::metadata(&path) else {
                        continue;
                    };
                    let mtime = fs_meta.modified().ok();
                    let len = fs_meta.len();
                    if mtime == prev_mtime && len == prev_len {
                        continue;
                    }
                    if let Some(meta) = reload_client_file(&client, &path, &lang) {
                        reloaded += 1;
                        changed_paths.push(path.clone());
                        updates.push((key.clone(), path, meta));
                    }
                }
                if !changed_paths.is_empty() {
                    let _ = client.did_change_watched_files(&changed_paths);
                }
            }
            if let Some(reply) = reply {
                let _ = loop_tx.send(PoolCommand::RefreshMtimeFinished {
                    updates,
                    reloaded,
                    reply,
                });
            } else if !updates.is_empty() {
                let _ = loop_tx.send(PoolCommand::WatcherReloadFinished { updates });
            }
        });
    }

    fn take_all_clients(&mut self) -> Vec<Arc<LspClient>> {
        self.cancel_all_installs();
        let starting_keys: Vec<PoolKey> = self.starting.keys().cloned().collect();
        for key in starting_keys {
            self.cancel_starting(&key);
        }
        for rec in self.crashes.values_mut() {
            rec.next_retry_at = None;
            rec.pending_restart_files.clear();
        }
        let keys: Vec<PoolKey> = self.entries.keys().cloned().collect();
        let mut clients = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(client) = self.stop_key(&key) {
                clients.push(client);
            }
        }
        clients
    }

    fn start_hot_swap_update(
        &mut self,
        location: Location,
        server_id: String,
        progress_tx: Option<async_channel::Sender<InstallProgress>>,
        cancel: Option<CancelToken>,
        reply: oneshot::Sender<Result<PathBuf, LspError>>,
    ) {
        let loc_key = LocationKey::from(&location);
        let starting_matches: Vec<PoolKey> = self
            .starting
            .keys()
            .filter(|k| k.location == loc_key && k.server_id == server_id)
            .cloned()
            .collect();
        for key in starting_matches {
            self.cancel_starting(&key);
        }
        let matching_keys: Vec<PoolKey> = self
            .entries
            .keys()
            .filter(|k| k.location == loc_key && k.server_id == server_id)
            .cloned()
            .collect();
        let mut saved = Vec::with_capacity(matching_keys.len());
        let mut to_stop = Vec::with_capacity(matching_keys.len());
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
            if let Some(client) = self.stop_key(&key) {
                to_stop.push(client);
            }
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
        #[cfg(test)]
        let test_installer = self.test_installer.clone();

        if to_stop.is_empty() {
            spawn_hot_swap_worker(
                home,
                loop_tx,
                location,
                loc_key,
                server_id,
                saved,
                progress_tx,
                cancel,
                reply,
                #[cfg(test)]
                test_installer,
            );
        } else {
            tokio::spawn(async move {
                for client in to_stop {
                    client.shutdown().await;
                }
                spawn_hot_swap_worker(
                    home,
                    loop_tx,
                    location,
                    loc_key,
                    server_id,
                    saved,
                    progress_tx,
                    cancel,
                    reply,
                    #[cfg(test)]
                    test_installer,
                );
            });
        }
    }
}

fn spec_fallback_name(err: &LspError) -> String {
    match err {
        LspError::NotFound(name) | LspError::Installing(name) | LspError::Disabled(name) => {
            name.clone()
        }
        _ => String::new(),
    }
}

fn reload_client_file(client: &LspClient, path: &Path, lang: &str) -> Option<OpenFileMeta> {
    let file = file_view::load_limited(path, file_view::MAX_BYTES).ok()?;
    let meta = std::fs::metadata(path).ok();
    let mtime = meta.as_ref().and_then(|m| m.modified().ok());
    let len = meta.as_ref().map_or(file.text.len() as u64, |m| m.len());
    client.reload_open(path, &file.text, lang).ok()?;
    Some(OpenFileMeta {
        language_id: lang.to_owned(),
        mtime,
        len,
    })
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

#[allow(clippy::too_many_arguments)]
async fn pool_loop(
    home: PathBuf,
    epoch: Instant,
    loop_tx: mpsc::UnboundedSender<PoolCommand>,
    mut rx: mpsc::UnboundedReceiver<PoolCommand>,
    statuses: Arc<Mutex<HashMap<PoolKey, ServerStatusSnapshot>>>,
    status_gen: Arc<AtomicU64>,
    clients: Arc<Mutex<HashMap<PoolKey, Weak<LspClient>>>>,
    ready: Arc<Mutex<HashMap<PoolKey, ReadySlot>>>,
    failed_installs: Arc<Mutex<HashMap<(LocationKey, String), String>>>,
    config: Arc<Mutex<LspPoolConfig>>,
    wake: Arc<Notify>,
) {
    let watcher = ProjectWatcher::new().ok();
    let initial_cfg = config.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut rt = PoolRuntime {
        home,
        epoch,
        loop_tx,
        config: initial_cfg,
        overrides: HashMap::new(),
        entries: HashMap::new(),
        starting: HashMap::new(),
        next_start_gen: 0,
        statuses,
        status_gen,
        clients,
        ready,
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
        let has_periodic_work = !rt.entries.is_empty() || rt.next_crash_wake_delay().is_some();
        let sleep_fut = async {
            if has_periodic_work {
                let mut step = tick_interval(&rt.config);
                if let Some(delay) = rt.next_crash_wake_delay() {
                    step = step.min(delay.max(Duration::from_millis(10)));
                }
                tokio::time::sleep(step).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            maybe_cmd = rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    let clients = rt.take_all_clients();
                    for client in clients {
                        client.shutdown().await;
                    }
                    return;
                };
                match cmd {
                    PoolCommand::EnsureOpen { workspace_root, location, server_id, path, text, language_id, reply } => {
                        if let Some(resolved_root) = rt.known_root_for_file(&workspace_root, &location, &server_id, &path) {
                            let _ = rt.loop_tx.send(PoolCommand::EnsureOpenResolved {
                                workspace_root, resolved_root, location, server_id, path, text, language_id, reply,
                            });
                        } else {
                            let home = rt.home.clone();
                            let overrides = rt.overrides.clone();
                            let loop_tx = rt.loop_tx.clone();
                            tokio::task::spawn_blocking(move || {
                                let resolved_root = resolve_root_blocking(&home, &overrides, &workspace_root, &server_id, Some(&path));
                                let _ = loop_tx.send(PoolCommand::EnsureOpenResolved {
                                    workspace_root, resolved_root, location, server_id, path, text, language_id, reply,
                                });
                            });
                        }
                    }
                    PoolCommand::EnsureOpenResolved { workspace_root, resolved_root, location, server_id, path, text, language_id, reply } => {
                        let allow_start = rt.config.start_mode != LspStartMode::Manual;
                        rt.begin_or_join_start(
                            &workspace_root,
                            &resolved_root,
                            &location,
                            &server_id,
                            allow_start,
                            false,
                            StartWaiter::EnsureOpen { path, text, language_id, reply },
                        );
                    }
                    PoolCommand::OpenFinished { key, path, language_id, mtime, len, result, reply } => {
                        match result {
                            Ok((opened, evicted)) => {
                                let mut watcher_dirty = false;
                                let now_ms = rt.now_ms();
                                if let Some(entry) = rt.entries.get_mut(&key) {
                                    entry.last_used_ms.store(now_ms, Ordering::Release);
                                    for old in evicted {
                                        if entry.open_files.remove(&old).is_some() {
                                            watcher_dirty = true;
                                        }
                                    }
                                    if opened {
                                        entry.open_files.insert(path, OpenFileMeta { language_id, mtime, len });
                                        watcher_dirty = true;
                                    }
                                }
                                if watcher_dirty {
                                    rt.sync_watcher();
                                }
                                let _ = reply.send(Ok(opened));
                            }
                            Err(err) => {
                                let _ = reply.send(Err(err));
                            }
                        }
                    }
                    PoolCommand::ReloadOpen { workspace_root, location, server_id, path, text, language_id, reply } => {
                        if let Some(resolved_root) = rt.known_root_for_file(&workspace_root, &location, &server_id, &path) {
                            let _ = rt.loop_tx.send(PoolCommand::ReloadOpenResolved {
                                workspace_root, resolved_root, location, server_id, path, text, language_id, reply,
                            });
                        } else {
                            let home = rt.home.clone();
                            let overrides = rt.overrides.clone();
                            let loop_tx = rt.loop_tx.clone();
                            tokio::task::spawn_blocking(move || {
                                let resolved_root = resolve_root_blocking(&home, &overrides, &workspace_root, &server_id, Some(&path));
                                let _ = loop_tx.send(PoolCommand::ReloadOpenResolved {
                                    workspace_root, resolved_root, location, server_id, path, text, language_id, reply,
                                });
                            });
                        }
                    }
                    PoolCommand::ReloadOpenResolved { workspace_root, resolved_root, location, server_id, path, text, language_id, reply } => {
                        let allow_start = rt.config.start_mode != LspStartMode::Manual;
                        rt.begin_or_join_start(
                            &workspace_root,
                            &resolved_root,
                            &location,
                            &server_id,
                            allow_start,
                            false,
                            StartWaiter::ReloadOpen { path, text, language_id, reply },
                        );
                    }
                    PoolCommand::ReloadFinished { key, path, language_id, mtime, len, result, reply } => {
                        if result.is_ok() {
                            let now_ms = rt.now_ms();
                            if let Some(entry) = rt.entries.get_mut(&key) {
                                entry.last_used_ms.store(now_ms, Ordering::Release);
                                entry.open_files.insert(path, OpenFileMeta { language_id, mtime, len });
                            }
                            rt.sync_watcher();
                        }
                        let _ = reply.send(result);
                    }
                    PoolCommand::CloseDocument { workspace_root, location, server_id, path } => {
                        if let Some(resolved_root) = rt.known_root_for_file(&workspace_root, &location, &server_id, &path) {
                            let _ = rt.loop_tx.send(PoolCommand::CloseDocumentResolved {
                                resolved_root, location, server_id, path,
                            });
                        } else {
                            let home = rt.home.clone();
                            let overrides = rt.overrides.clone();
                            let loop_tx = rt.loop_tx.clone();
                            tokio::task::spawn_blocking(move || {
                                let resolved_root = resolve_root_blocking(&home, &overrides, &workspace_root, &server_id, Some(&path));
                                let _ = loop_tx.send(PoolCommand::CloseDocumentResolved {
                                    resolved_root, location, server_id, path,
                                });
                            });
                        }
                    }
                    PoolCommand::CloseDocumentResolved { resolved_root, location, server_id, path } => {
                        let key = PoolKey::new(resolved_root, &location, server_id);
                        if let Some(entry) = rt.entries.get_mut(&key) {
                            let _ = entry.client.close_document(&path);
                            entry.open_files.remove(&path);
                            rt.sync_watcher();
                        }
                    }
                    PoolCommand::GetClient { workspace_root, file_path, location, server_id, allow_start, reply } => {
                        match file_path {
                            None => {
                                let _ = rt.loop_tx.send(PoolCommand::GetClientResolved {
                                    resolved_root: workspace_root.clone(),
                                    workspace_root, location, server_id, allow_start, reply,
                                });
                            }
                            Some(fp) => {
                                if let Some(resolved_root) = rt.known_root_for_file(&workspace_root, &location, &server_id, &fp) {
                                    let _ = rt.loop_tx.send(PoolCommand::GetClientResolved {
                                        workspace_root, resolved_root, location, server_id, allow_start, reply,
                                    });
                                } else {
                                    let home = rt.home.clone();
                                    let overrides = rt.overrides.clone();
                                    let loop_tx = rt.loop_tx.clone();
                                    tokio::task::spawn_blocking(move || {
                                        let resolved_root = resolve_root_blocking(&home, &overrides, &workspace_root, &server_id, Some(&fp));
                                        let _ = loop_tx.send(PoolCommand::GetClientResolved {
                                            workspace_root, resolved_root, location, server_id, allow_start, reply,
                                        });
                                    });
                                }
                            }
                        }
                    }
                    PoolCommand::GetClientResolved { workspace_root, resolved_root, location, server_id, allow_start, reply } => {
                        rt.begin_or_join_start(
                            &workspace_root,
                            &resolved_root,
                            &location,
                            &server_id,
                            allow_start,
                            false,
                            StartWaiter::GetClient { reply },
                        );
                    }
                    PoolCommand::StartPrepFinished { generation, key, prep } => {
                        rt.handle_start_prep_finished(generation, key, prep);
                    }
                    PoolCommand::StartFinished { generation, key, result } => {
                        rt.handle_start_finished(generation, key, result);
                    }
                    PoolCommand::FilesRestored { key, files, reply } => {
                        if !files.is_empty() {
                            if let Some(entry) = rt.entries.get_mut(&key) {
                                for (path, meta) in files {
                                    entry.open_files.insert(path, meta);
                                }
                            }
                            rt.sync_watcher();
                        }
                        if let Some(reply) = reply {
                            let _ = reply.send(Ok(()));
                        }
                    }
                    PoolCommand::WatcherReloadFinished { updates } => {
                        for (key, path, meta) in updates {
                            if let Some(entry) = rt.entries.get_mut(&key) {
                                entry.open_files.insert(path, meta);
                            }
                        }
                    }
                    PoolCommand::RefreshMtime { reply } => {
                        rt.spawn_refresh_all_mtime(Some(reply));
                    }
                    PoolCommand::RefreshMtimeFinished { updates, reloaded, reply } => {
                        for (key, path, meta) in updates {
                            if let Some(entry) = rt.entries.get_mut(&key) {
                                entry.open_files.insert(path, meta);
                            }
                        }
                        let _ = reply.send(reloaded);
                    }
                    PoolCommand::Control { root, location, server_id, action, reply } => {
                        let loc_key = LocationKey::from(&location);
                        let key = PoolKey::new(root.clone(), &location, server_id.clone());
                        let matching_keys = |rt: &PoolRuntime| -> Vec<PoolKey> {
                            let mut set = HashSet::new();
                            for k in rt.entries.keys().chain(rt.crashes.keys()).chain(rt.starting.keys()) {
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
                        match action {
                            ServerAction::Stop => {
                                let keys = matching_keys(&rt);
                                let mut to_stop = Vec::new();
                                for k in keys {
                                    rt.cancel_starting(&k);
                                    if let Some(rec) = rt.crashes.get_mut(&k) {
                                        rec.next_retry_at = None;
                                        rec.pending_restart_files.clear();
                                    }
                                    if let Some(client) = rt.stop_key(&k) {
                                        to_stop.push(client);
                                    }
                                }
                                if to_stop.is_empty() {
                                    let _ = reply.send(Ok(()));
                                } else {
                                    tokio::spawn(async move {
                                        for c in to_stop {
                                            c.shutdown().await;
                                        }
                                        let _ = reply.send(Ok(()));
                                    });
                                }
                            }
                            ServerAction::StopAll => {
                                let to_stop = rt.take_all_clients();
                                if to_stop.is_empty() {
                                    let _ = reply.send(Ok(()));
                                } else {
                                    tokio::spawn(async move {
                                        for c in to_stop {
                                            c.shutdown().await;
                                        }
                                        let _ = reply.send(Ok(()));
                                    });
                                }
                            }
                            ServerAction::Start => {
                                rt.crashes.remove(&key);
                                rt.handle_control_start(root, location, server_id, Vec::new(), reply);
                            }
                            ServerAction::Restart => {
                                let keys = matching_keys(&rt);
                                if keys.is_empty() {
                                    rt.crashes.remove(&key);
                                    rt.handle_control_start(root, location, server_id, Vec::new(), reply);
                                } else {
                                    let mut saved = Vec::with_capacity(keys.len());
                                    let mut to_stop = Vec::new();
                                    for k in keys {
                                        rt.cancel_starting(&k);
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
                                        if let Some(client) = rt.stop_key(&k) {
                                            to_stop.push(client);
                                        }
                                        saved.push((k, files));
                                    }
                                    let loop_tx = rt.loop_tx.clone();
                                    tokio::spawn(async move {
                                        for c in to_stop {
                                            c.shutdown().await;
                                        }
                                        let _ = loop_tx.send(PoolCommand::InternalRestart {
                                            root, location, server_id, saved, reply,
                                        });
                                    });
                                }
                            }
                        }
                    }
                    PoolCommand::InternalRestart { root, location, server_id, saved, reply } => {
                        let mut receivers = Vec::with_capacity(saved.len());
                        for (k, files) in saved {
                            let (tx, rx) = oneshot::channel();
                            rt.crashes.remove(&k);
                            rt.handle_control_start_key(&root, k, location.clone(), server_id.clone(), files, tx);
                            receivers.push(rx);
                        }
                        tokio::spawn(async move {
                            let mut first_err: Option<LspError> = None;
                            for rx in receivers {
                                if let Ok(Err(err)) = rx.await {
                                    if first_err.is_none() {
                                        first_err = Some(err);
                                    }
                                }
                            }
                            let _ = reply.send(first_err.map_or(Ok(()), Err));
                        });
                    }
                    PoolCommand::StopAll { reply } => {
                        let to_stop = rt.take_all_clients();
                        if to_stop.is_empty() {
                            let _ = reply.send(());
                        } else {
                            tokio::spawn(async move {
                                for c in to_stop {
                                    c.shutdown().await;
                                }
                                let _ = reply.send(());
                            });
                        }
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
                                    rt.begin_or_join_start(
                                        &waiter.workspace_root,
                                        &waiter.key.root,
                                        &waiter.location,
                                        &waiter.key.server_id,
                                        true,
                                        false,
                                        StartWaiter::InstallDone,
                                    );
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
                                        snap.stderr_tail = Vec::new();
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
                                drop(map);
                                rt.bump_status_gen();
                            }
                        }
                        rt.maybe_start_next_install();
                    }
                    PoolCommand::HotSwapUpdate { location, server_id, progress_tx, cancel, reply } => {
                        rt.start_hot_swap_update(location, server_id, progress_tx, cancel, reply);
                    }
                    PoolCommand::HotSwapProgress { loc_key, server_id, progress } => {
                        let mut changed = false;
                        let mut map = rt.statuses.lock().unwrap_or_else(|e| e.into_inner());
                        for (key, snap) in map.iter_mut() {
                            if key.location == loc_key
                                && key.server_id == server_id
                                && snap.state == ServerState::Installing
                            {
                                snap.progress_title = progress.message.clone();
                                snap.progress_percent = progress.percent.map(u32::from);
                                snap.install_progress = Some(progress.clone());
                                changed = true;
                            }
                        }
                        drop(map);
                        if changed {
                            rt.bump_status_gen();
                        }
                    }
                    PoolCommand::HotSwapFinished { location, server_id, saved, result, reply } => {
                        match result {
                            Ok(new_path) => {
                                for (key, files) in saved {
                                    rt.crashes.remove(&key);
                                    rt.begin_or_join_start(
                                        &key.root,
                                        &key.root,
                                        &location,
                                        &server_id,
                                        true,
                                        true,
                                        StartWaiter::AutoRestart { files },
                                    );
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
                                        snap.stderr_tail = Vec::new();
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
                                drop(map);
                                rt.bump_status_gen();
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
                    PoolCommand::ShutdownAll { reply } => {
                        let clients = rt.take_all_clients();
                        for client in clients {
                            client.shutdown().await;
                        }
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
            _ = sleep_fut => {
                rt.poll_watcher();
                rt.check_crashes();
                rt.reap_idle();
                rt.sync_statuses();
            }
            _ = wake.notified() => {}
        }
    }
}

impl PoolRuntime {
    fn handle_control_start(
        &mut self,
        root: PathBuf,
        location: Location,
        server_id: String,
        restore_files: Vec<(PathBuf, String)>,
        reply: oneshot::Sender<Result<(), LspError>>,
    ) {
        let key = PoolKey::new(root.clone(), &location, server_id.clone());
        self.handle_control_start_key(&root, key, location, server_id, restore_files, reply);
    }

    fn handle_control_start_key(
        &mut self,
        workspace_root: &Path,
        key: PoolKey,
        location: Location,
        server_id: String,
        restore_files: Vec<(PathBuf, String)>,
        reply: oneshot::Sender<Result<(), LspError>>,
    ) {
        self.begin_or_join_start(
            workspace_root,
            &key.root,
            &location,
            &server_id,
            true,
            true,
            StartWaiter::Control {
                reply,
                restore_files,
            },
        );
    }
}
