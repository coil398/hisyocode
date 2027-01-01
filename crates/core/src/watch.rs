use crate::scan::{self, ClaudeStatuses, ScanRoot, ScanSnapshot};
use notify::event::{CreateKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::ops::ControlFlow::{self, Continue};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

const MAX_WATCHES: usize = 16_384;
const ROOT_REFRESH: Duration = Duration::from_secs(30);
const FALLBACK_INTERVAL: Duration = Duration::from_secs(60);
const DEBOUNCE: Duration = Duration::from_millis(500);

enum Message {
    Events,
    Stop,
}

pub struct ScanWatcher(Sender<Message>);

const MAX_CHANGED_PATHS: usize = 1024;
const PROJECT_DEBOUNCE: Duration = Duration::from_millis(350);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChangedPaths {
    pub paths: Vec<PathBuf>,
    pub overflowed: bool,
}

#[derive(Default)]
struct ProjectPending {
    since: Option<Instant>,
    paths: HashSet<PathBuf>,
    need_rescan: bool,
}

impl ProjectPending {
    fn record(&mut self, event: Event) {
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        self.since.get_or_insert_with(Instant::now);
        if event.need_rescan() || event.paths.is_empty() {
            self.need_rescan = true;
        }
        for path in event.paths {
            if self.paths.len() < MAX_CHANGED_PATHS || self.paths.contains(&path) {
                self.paths.insert(path);
            } else {
                self.need_rescan = true;
            }
        }
    }

    fn take_if_ready(&mut self, debounce: Duration) -> Option<ChangedPaths> {
        if self.since.is_some_and(|since| since.elapsed() >= debounce) {
            self.since = None;
            let mut paths: Vec<PathBuf> = self.paths.drain().collect();
            paths.sort();
            let overflowed = std::mem::take(&mut self.need_rescan);
            return Some(ChangedPaths { paths, overflowed });
        }
        None
    }
}

/// Watch only the directories the file panel has read. Linux recursive watches
/// would enumerate the entire tree, including directories hidden by the panel.
pub struct ProjectWatcher {
    watcher: RecommendedWatcher,
    paths: HashSet<PathBuf>,
    changed: Arc<Mutex<ProjectPending>>,
}

impl ProjectWatcher {
    pub fn new() -> notify::Result<Self> {
        let changed = Arc::new(Mutex::new(ProjectPending::default()));
        let pending = changed.clone();
        let watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            match result {
                Ok(event) => pending.lock().unwrap().record(event),
                Err(err) => crate::dlog::err("watch.project.event", &err.to_string()),
            }
        })?;
        Ok(Self { watcher, paths: HashSet::new(), changed })
    }

    pub fn sync(&mut self, paths: HashSet<PathBuf>) {
        for path in self.paths.difference(&paths) {
            let _ = self.watcher.unwatch(path);
        }
        self.paths.retain(|path| paths.contains(path));
        for path in paths {
            if self.paths.contains(&path) {
                continue;
            }
            match self.watcher.watch(&path, RecursiveMode::NonRecursive) {
                Ok(()) => { self.paths.insert(path); }
                Err(err) => crate::dlog::err("watch.project.path", &err.to_string()),
            }
        }
    }

    pub fn take_changes(&self) -> bool {
        self.take_changed_paths().is_some()
    }

    pub fn take_changed_paths(&self) -> Option<ChangedPaths> {
        self.changed.lock().unwrap().take_if_ready(PROJECT_DEBOUNCE)
    }
}

impl Drop for ScanWatcher {
    fn drop(&mut self) {
        let _ = self.0.send(Message::Stop);
    }
}

pub struct OwnedEventWatcher {
    wake: SyncSender<()>,
    stopped: Arc<AtomicBool>,
    root: PathBuf,
    pending: Arc<Mutex<OwnedChanges>>,
    recent_tx: Sender<String>,
    recent_rx: mpsc::Receiver<String>,
}

impl Drop for OwnedEventWatcher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.wake.try_send(());
    }
}

impl OwnedEventWatcher {
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The open conversation can consume these notifications even while the list is replaying.
    pub fn take_recent_ids(&self) -> BTreeSet<String> {
        self.recent_rx.try_iter().collect()
    }

    pub fn change_notifier(&self) -> impl Fn(OwnedChanges) + Send + Sync + 'static {
        let pending = self.pending.clone();
        let recent = self.recent_tx.clone();
        let wake = self.wake.clone();
        move |changes| {
            if !changes.full && changes.ids.is_empty() { return; }
            for id in &changes.ids {
                let _ = recent.send(id.clone());
            }
            let mut pending = pending.lock().unwrap();
            let was_empty = !pending.full && pending.ids.is_empty();
            pending.full |= changes.full;
            pending.ids.extend(changes.ids);
            if was_empty {
                let _ = wake.try_send(());
            }
        }
    }
}

/// Throttle batches of writes to the app's event store without polling provider roots.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OwnedChanges {
    pub ids: BTreeSet<String>,
    pub full: bool,
}

/// Publish a full refresh first, then batch changes to owned thread logs and metadata.
pub fn start_owned_changes(
    home: PathBuf,
    mut publish: impl FnMut(OwnedChanges) -> (bool, Option<Duration>) + Send + 'static,
) -> std::io::Result<OwnedEventWatcher> {
    let root = crate::events::events_dir(&home);
    std::fs::create_dir_all(&root)?;
    // Match the absolute paths reported by notify, including aliases resolved by FSEvents.
    let watched_root = root.canonicalize().unwrap_or_else(|_| root.clone());
    let event_root = watched_root.clone();
    let (wake, rx) = mpsc::sync_channel(1);
    let (recent_tx, recent_rx) = mpsc::channel();
    let handle = OwnedEventWatcher {
        wake, stopped: Arc::default(), root, pending: Arc::default(), recent_tx, recent_rx,
    };
    let events = handle.change_notifier();
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
        let mut changes = OwnedChanges::default();
        collect_owned_changes(&event_root, result, &mut changes);
        events(changes);
    }).map_err(std::io::Error::other)?;
    watcher.watch(&watched_root, RecursiveMode::Recursive).map_err(std::io::Error::other)?;
    let worker_pending = handle.pending.clone();
    let worker_stopped = handle.stopped.clone();
    std::thread::Builder::new().name("hisyocode-watch-owned".into()).spawn(move || {
        const OWNED_THROTTLE: Duration = Duration::from_millis(200);
        const OWNED_LEADING_COALESCE: Duration = Duration::from_millis(10);
        let _watcher = watcher;
        let (keep_running, first_recheck) = publish(OwnedChanges { full: true, ..OwnedChanges::default() });
        if !keep_running { return; }
        let mut recheck_at = first_recheck.map(|delay| Instant::now() + delay);
        let mut last_published: Option<Instant> = None;
        while !worker_stopped.load(Ordering::Acquire) {
            if recheck_at.is_some_and(|deadline| Instant::now() >= deadline) {
                let (keep_running, delay) = publish(OwnedChanges::default());
                if !keep_running { return; }
                recheck_at = delay.map(|delay| Instant::now() + delay);
                continue;
            }
            let received = match recheck_at {
                None => rx.recv().map(|_| ()),
                Some(deadline) => match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(()) => Ok(()),
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                },
            };
            if received.is_err() || worker_stopped.load(Ordering::Acquire) { return; }
            let wait = last_published.map_or(OWNED_LEADING_COALESCE, |at| {
                OWNED_THROTTLE.saturating_sub(at.elapsed()).max(OWNED_LEADING_COALESCE)
            });
            // The channel contains one wakeup per nonempty batch; timeout marks the end of coalescing.
            if rx.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
                return;
            }
            let changes = std::mem::take(&mut *worker_pending.lock().unwrap());
            if worker_stopped.load(Ordering::Acquire) { return; }
            let (keep_running, delay) = publish(changes);
            if !keep_running { return; }
            if delay.is_none() {
                recheck_at = None;
            } else if recheck_at.is_none() {
                recheck_at = delay.map(|delay| Instant::now() + delay);
            }
            last_published = Some(Instant::now());
        }
    })?;
    Ok(handle)
}

fn collect_owned_changes(root: &Path, result: notify::Result<Event>, pending: &mut OwnedChanges) {
    let event = match result {
        Ok(event) => event,
        Err(error) => {
            crate::dlog::err("watch.owned.event", &error.to_string());
            pending.full = true;
            return;
        }
    };
    pending.full |= event.need_rescan();
    if matches!(event.kind, EventKind::Access(_)) {
        return;
    }
    if event.paths.is_empty()
        || matches!(event.kind, EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder))
    {
        pending.full = true;
        return;
    }
    for path in &event.paths {
        if let Some(id) = owned_thread_id_from_path(root, path) {
            pending.ids.insert(id);
        } else if matches!(event.kind, EventKind::Create(_) | EventKind::Remove(_))
            && !is_owned_event_temp_file(root, path)
        {
            pending.full = true;
        }
    }
}

fn is_owned_event_temp_file(root: &Path, path: &Path) -> bool {
    // events::save_atomic writes .events.<pid>.<counter>.tmp next to the destination.
    path.strip_prefix(root).ok()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(".events.")?.strip_suffix(".tmp"))
        .and_then(|numbers| numbers.split_once('.'))
        .is_some_and(|(pid, counter)| {
            [pid, counter].into_iter().all(|field| {
                !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
}

fn owned_thread_id_from_path(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?.to_string_lossy();
    let id = relative.strip_suffix(".jsonl")
        .or_else(|| relative.strip_suffix(".meta.json"))
        .or_else(|| relative.strip_suffix(".lease"))?;
    (!id.is_empty()).then(|| id.replace('\\', "/"))
}

pub fn start_external(
    home: PathBuf, mut publish: impl FnMut(crate::subagents::external::Index) + Send + 'static,
) -> ScanWatcher {
    let mut snapshot = ScanSnapshot::default();
    spawn(home, true, move |roots, changed, claude| {
        let agents = snapshot.external_sessions(roots, changed, claude);
        publish(crate::subagents::external::Index::new(&agents));
        Continue(snapshot.status_refresh_in().map(|delay| Instant::now() + delay))
    })
}

fn spawn(
    home: PathBuf,
    watch_claude: bool,
    update: impl FnMut(&[ScanRoot], &HashSet<PathBuf>, &ClaudeStatuses) -> ControlFlow<(), Option<Instant>>
        + Send
        + 'static,
) -> ScanWatcher {
    let (tx, rx) = mpsc::channel();
    let events = tx.clone();
    let worker = std::thread::Builder::new()
        .name("hisyocode-watch".into())
        .spawn(move || {
            let pending = Arc::new(Mutex::new(Vec::new()));
            let queue = Arc::clone(&pending);
            let watcher = RecommendedWatcher::new(
                move |res| {
                    let mut queue = queue.lock().unwrap();
                    if queue.is_empty() {
                        let _ = events.send(Message::Events);
                    }
                    queue.push(res);
                },
                notify::Config::default(),
            );
            run(&home, watch_claude, rx, &pending, Monitor::new(watcher), update);
        });
    if let Err(error) = worker {
        crate::dlog::err("watch.thread", &error.to_string());
    }
    ScanWatcher(tx)
}

struct Fallback {
    next: Instant,
}

impl Fallback {
    fn new(now: Instant) -> Self {
        Self {
            next: now + FALLBACK_INTERVAL,
        }
    }

    fn is_due(&self, now: Instant) -> bool {
        now >= self.next
    }

    fn scanned(&mut self, now: Instant) {
        self.next = now + FALLBACK_INTERVAL;
    }
}

fn run(
    home: &Path,
    watch_claude: bool,
    rx: mpsc::Receiver<Message>,
    pending: &Mutex<Vec<notify::Result<Event>>>,
    mut monitor: Monitor,
    mut update: impl FnMut(&[ScanRoot], &HashSet<PathBuf>, &ClaudeStatuses) -> ControlFlow<(), Option<Instant>>,
) {
    let mut roots = monitor.refresh(home, watch_claude);
    let now = Instant::now();
    let mut next_refresh = now + ROOT_REFRESH;
    let mut claude = ClaudeStatuses::new(now);
    let mut initial: HashSet<_> = roots.iter().map(|root| root.path.clone()).collect();
    claude.refresh(&roots, &initial, &monitor.fallback, now, scan::claude_proc_root);
    remove_status_paths(&roots, &mut initial);
    let Continue(mut status_refresh) = update(&roots, &initial, &claude) else {
        return;
    };
    let mut fallback = Fallback::new(Instant::now());
    let mut changed = HashSet::new();
    let mut debounce = None;
    let mut roots_changed = false;

    loop {
        let now = Instant::now();
        if now >= next_refresh {
            let next = monitor.refresh(home, watch_claude);
            next_refresh = Instant::now() + ROOT_REFRESH;
            if next != roots {
                changed.extend(
                    next.iter()
                        .filter(|root| !roots.contains(root))
                        .map(|root| root.path.clone()),
                );
                roots_changed |= roots.iter().any(|root| root.kind != "claude-status" && !next.contains(root));
                roots = next;
                debounce.get_or_insert(now + DEBOUNCE);
            }
        }

        let now = Instant::now();
        let has_fallback = roots.iter().any(|root| root.kind != "claude-status" && monitor.fallback.contains(&root.path));
        let fallback_due = has_fallback && fallback.is_due(now);
        let changes_due = debounce.is_some_and(|due| now >= due);
        let status_due = status_refresh.is_some_and(|due| now >= due);
        let claude_due = claude.deadline().is_some_and(|due| now >= due);
        if fallback_due || changes_due || status_due || claude_due {
            let mut selected = if changes_due {
                debounce = None;
                std::mem::take(&mut changed)
            } else {
                HashSet::new()
            };
            selected.retain(|path| !monitor.fallback.contains(path));
            if fallback_due {
                selected.extend(roots.iter().filter(|root| {
                    root.kind != "claude-status" && monitor.fallback.contains(&root.path)
                }).map(|root| root.path.clone()));
            }
            let claude_changed = claude.refresh(&roots, &selected, &monitor.fallback, now, scan::claude_proc_root);
            remove_status_paths(&roots, &mut selected);
            let removed_roots = changes_due && std::mem::take(&mut roots_changed);
            if !selected.is_empty() || removed_roots || status_due || claude_changed {
                let Continue(next_status) = update(&roots, &selected, &claude) else {
                    break;
                };
                status_refresh = next_status;
            }
            if fallback_due {
                fallback.scanned(Instant::now());
            }
        }

        let mut wake = debounce.unwrap_or(next_refresh).min(next_refresh);
        for deadline in status_refresh.into_iter().chain(claude.deadline()) {
            wake = wake.min(deadline);
        }
        if has_fallback {
            wake = wake.min(fallback.next);
        }
        match rx.recv_timeout(wake.saturating_duration_since(Instant::now())) {
            Ok(Message::Events) => {
                // 走査中から溜まっていたイベントを同じ組として処理する。
                let events = std::mem::take(&mut *pending.lock().unwrap());
                for event in events {
                    match event {
                        Ok(event) => {
                            if monitor.root_appeared(&event) {
                                next_refresh = Instant::now();
                            }
                            if monitor.change(&roots, event, &mut changed) {
                                debounce.get_or_insert_with(|| Instant::now() + DEBOUNCE);
                            }
                        }
                        Err(error) => monitor.failed(&roots, error),
                    }
                }
            }
            Ok(Message::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn remove_status_paths(roots: &[ScanRoot], changed: &mut HashSet<PathBuf>) {
    for root in roots.iter().filter(|root| root.kind == "claude-status") {
        changed.remove(&root.path);
    }
}

struct Monitor {
    watcher: Option<RecommendedWatcher>,
    directories: HashSet<PathBuf>,
    missing: HashSet<PathBuf>,
    coverage: HashMap<ScanRoot, bool>,
    targets: HashMap<ScanRoot, HashMap<PathBuf, PathBuf>>,
    fallback: HashSet<PathBuf>,
}

impl Monitor {
    fn new(watcher: notify::Result<RecommendedWatcher>) -> Self {
        let watcher = watcher
            .map_err(|error| crate::dlog::err("watch.init", &error.to_string()))
            .ok();
        Self {
            watcher,
            directories: HashSet::new(),
            missing: HashSet::new(),
            coverage: HashMap::new(),
            targets: HashMap::new(),
            fallback: HashSet::new(),
        }
    }

    fn refresh(&mut self, home: &Path, watch_claude: bool) -> Vec<ScanRoot> {
        let mut roots = scan::roots(home);
        if watch_claude {
            roots.extend(scan::claude_status_roots(&roots));
        }
        if !home.as_os_str().is_empty() {
            roots.push(ScanRoot {
                path: crate::events::events_dir(home),
                runtime: String::new(),
                kind: "owned-events".into(),
            });
        }
        self.missing.clear();
        roots.retain(|root| {
            if !network_root(&root.path)
                && matches!(root.path.metadata(), Err(error) if error.kind() == ErrorKind::NotFound)
            {
                self.missing.insert(root.path.clone());
                return false;
            }
            true
        });
        self.coverage.retain(|root, _| roots.contains(root));
        self.targets.retain(|root, _| roots.contains(root));
        if let Some(watcher) = &mut self.watcher {
            let parents: HashSet<_> = self
                .missing
                .iter()
                .filter_map(|path| path.ancestors().skip(1).find(|dir| dir.is_dir()))
                .collect();
            self.directories.retain(|path| {
                if parents.contains(path.as_path())
                    || self.targets.values().any(|targets| targets.contains_key(path))
                {
                    return true;
                }
                let _ = watcher.unwatch(path);
                false
            });
            for path in parents {
                if !self.directories.contains(path) && self.directories.len() < MAX_WATCHES {
                    match watcher.watch(path, RecursiveMode::NonRecursive) {
                        Ok(()) => {
                            self.directories.insert(path.to_path_buf());
                        }
                        Err(error) => crate::dlog::err("watch.parent", &error.to_string()),
                    }
                }
            }
        }
        for root in &roots {
            if !self.coverage.contains_key(root) {
                let covered = self.register(root, &root.path);
                self.coverage.insert(root.clone(), covered);
                if !covered {
                    crate::dlog::kv("watch.fallback", &[("r", &root.path.to_string_lossy())]);
                }
            }
        }
        self.fallback = self
            .coverage
            .iter()
            .filter_map(|(root, covered)| (!covered).then(|| root.path.clone()))
            .collect();
        roots
    }

    fn root_appeared(&self, event: &Event) -> bool {
        matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Modify(notify::event::ModifyKind::Name(_))
        ) && event
            .paths
            .iter()
            .any(|path| self.missing.iter().any(|root| root.starts_with(path)))
    }

    fn register(&mut self, root: &ScanRoot, path: &Path) -> bool {
        // notify の Windows backend は ReadDirectoryChangesW が即時失敗しても
        // watch() を成功にする。WSL の UNC は通知を前提にできない。
        if network_root(path) {
            return false;
        }
        let Some(watcher) = &mut self.watcher else {
            return false;
        };
        let path = if root.is_database_file() {
            root.path.parent().unwrap_or(path)
        } else {
            path
        };
        let base_depth = path
            .strip_prefix(&root.path)
            .map_or(0, |part| part.components().count());
        let max_depth = match root.kind.as_str() {
            "sai-runs" => scan::MAX_DEPTH + 8,
            "owned-events" => usize::MAX,
            "claude-status" | "opencode-file" | "cursor-db" => 0,
            "opencode-db" | "opencode-storage" => scan::MAX_DEPTH + 1, // project/data から MAX_DEPTH
            _ => scan::MAX_DEPTH,
        };
        let targets = self.targets.entry(root.clone()).or_default();
        if path == root.path || root.is_database_file() {
            targets.clear();
        }
        let mut covered = true;
        let mut visited = HashMap::new();
        let walk = WalkDir::new(path)
            .max_depth(max_depth.saturating_sub(base_depth))
            .follow_links(root.is_provider())
            .sort_by(|a, b| a.path_is_symlink().cmp(&b.path_is_symlink()).then_with(|| a.file_name().cmp(b.file_name())));
        for entry in walk.into_iter().filter_entry(|entry| {
            entry.file_type().is_dir()
                && (entry.depth() == 0 || watchable_dir(root, entry.path()))
                && scan::visit_session_dir(entry.path(), entry.depth(), &mut visited)
        }) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.loop_ancestor().is_some() => continue,
                Err(error) => {
                    crate::dlog::err("watch.walk", &error.to_string());
                    covered = false;
                    continue;
                }
            };
            let logical = entry.into_path();
            let target = std::fs::canonicalize(&logical).unwrap_or_else(|_| logical.clone());
            if !self.directories.contains(&target) {
                if self.directories.len() == MAX_WATCHES {
                    crate::dlog::kv("watch.capped", &[("r", &root.path.to_string_lossy())]);
                    return false;
                }
                match watcher.watch(&target, RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        self.directories.insert(target.clone());
                    }
                    Err(error) => {
                        crate::dlog::err("watch.register", &error.to_string());
                        covered = false;
                        continue;
                    }
                }
            }
            targets.entry(target).or_insert(logical);
        }
        covered
    }

    fn change(&mut self, roots: &[ScanRoot], event: Event, changed: &mut HashSet<PathBuf>) -> bool {
        if event.need_rescan() {
            changed.extend(
                roots
                    .iter()
                    .filter(|root| !self.fallback.contains(&root.path))
                    .map(|root| root.path.clone()),
            );
            return !changed.is_empty();
        }
        let topology = matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Remove(_)
                | EventKind::Modify(notify::event::ModifyKind::Name(_))
        );
        if !topology && !matches!(event.kind, EventKind::Modify(_) | EventKind::Any) {
            return false;
        }
        let mut matched = false;
        for path in &event.paths {
            for root in roots {
                if self.fallback.contains(&root.path) {
                    continue;
                }
                let targets = self.targets.get(root);
                let logical = path.parent().zip(path.file_name())
                    .and_then(|(parent, name)| {
                        Some(targets?.get(parent)?.join(name))
                    })
                    .or_else(|| targets?.get(path).cloned())
                    .or_else(|| path.starts_with(&root.path).then(|| path.clone()));
                let Some(logical) = logical else { continue };
                let known_dir = topology && targets.is_some_and(|targets| {
                    targets.contains_key(path) || targets.values().any(|dir| *dir == logical)
                });
                let removed_dir = known_dir && !logical.is_dir();
                let new_dir = topology && !known_dir
                    && watchable_dir(root, &logical) && logical.is_dir();
                let alias = (new_dir || known_dir && !removed_dir)
                    && std::fs::symlink_metadata(&logical).is_ok_and(|meta| meta.is_symlink());
                let retargeted = alias && known_dir && logical.canonicalize().ok().is_some_and(|target| {
                    targets.is_some_and(|targets| !targets.contains_key(&target))
                });
                let removed_sai = removed_dir && targets.is_some_and(|targets| {
                    targets.values().any(|dir| dir.starts_with(&logical) && in_sai(dir))
                });
                if removed_dir {
                    if let Some(targets) = self.targets.get_mut(root) {
                        targets.retain(|target, dir| !target.starts_with(path) && !dir.starts_with(&logical));
                    }
                    self.coverage.remove(root);
                }
                // Resolve a new directory alias against the full tree so a symlink
                // to an ancestor does not create extra watches.
                let registration = if alias {
                    &root.path
                } else {
                    &logical
                };
                if (new_dir || retargeted) && !self.register(root, registration) {
                    self.coverage.insert(root.clone(), false);
                    self.fallback.insert(root.path.clone());
                    crate::dlog::kv("watch.fallback", &[("r", &root.path.to_string_lossy())]);
                    continue;
                }
                let directory_may_contain_sessions = root.kind != "sai-runs"
                    || removed_sai
                    || new_dir && self.targets.get(root).is_some_and(|targets| {
                        targets.values().any(|dir| dir.starts_with(&logical) && in_sai(dir))
                    });
                if ((new_dir || removed_dir || retargeted) && directory_may_contain_sessions)
                    || session_file(root, &logical)
                {
                    changed.insert(root.path.clone());
                    matched = true;
                }
            }
            if topology && self.directories.contains(path) && !path.is_dir() {
                if let Some(watcher) = &mut self.watcher {
                    self.directories.retain(|dir| {
                        if dir.starts_with(path) {
                            let _ = watcher.unwatch(dir);
                            return false;
                        }
                        true
                    });
                }
            }
        }
        matched
    }

    fn failed(&mut self, roots: &[ScanRoot], error: notify::Error) {
        crate::dlog::err("watch.err", &error.to_string());
        for root in roots {
            if error.paths.is_empty()
                || error
                    .paths
                    .iter()
                    .any(|path| {
                        path.starts_with(&root.path) || root.path.starts_with(path)
                            || self.targets.get(root).is_some_and(|targets| {
                                targets.keys().any(|target| path.starts_with(target) || target.starts_with(path))
                            })
                    })
            {
                self.coverage.insert(root.clone(), false);
                self.fallback.insert(root.path.clone());
            }
        }
    }
}

fn network_root(path: &Path) -> bool {
    // 通常の UNC と extended UNC の両方。extended local paths は監視できる。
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

fn in_sai(path: &Path) -> bool {
    path.ancestors()
        .any(|dir| dir.file_name().is_some_and(|name| name == ".sai"))
}

fn watchable_dir(root: &ScanRoot, path: &Path) -> bool {
    if root.kind == "claude-status" || root.is_database_file() {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if scan::skip_dir(name) {
        return false;
    }
    if root.kind != "sai-runs" || name == ".sai" {
        return true;
    }
    if name.starts_with('.') {
        return false;
    }
    if in_sai(path) {
        return true;
    }
    // scan と同様、リポジトリの中では .sai だけを監視する。
    path.parent()
        .is_some_and(|parent| !parent.join(".git").exists() && !parent.join(".sai").is_dir())
}

fn session_file(root: &ScanRoot, path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let jsonl = name.ends_with(".jsonl");
    let json = name.ends_with(".json") && name != "auth.json";
    let sqlite = matches!(
        name,
        "store.db" | "store.db-wal" | "opencode.db" | "opencode.db-wal"
    );
    match root.kind.as_str() {
        "jsonl" | "mixed" | "cursor" => jsonl || (root.runtime == "claude"
            && name.starts_with("agent-") && name.ends_with(".meta.json")
            && path.parent().is_some_and(|parent| parent.ends_with("subagents"))),
        "json-dir" | "hisyocode-agents" => json,
        "claude-status" => json && path.parent() == Some(&root.path)
            && path.file_stem().and_then(|stem| stem.to_str()).is_some_and(|stem| stem.parse::<u32>().is_ok()),
        "owned-events" => jsonl || name.ends_with(".meta.json"),
        "opencode-db" => jsonl || json || sqlite,
        "opencode-storage" => jsonl || json,
        "opencode-file" | "cursor-db" => path == root.path || path == scan::wal_path(&root.path),
        "devin-db" => matches!(name, "sessions.db" | "sessions.db-wal"),
        "agy-db" => matches!(name, "conversation_summaries.db" | "conversation_summaries.db-wal"),
        "sqlite-walk" => sqlite,
        "sai-runs" => {
            name == "run.json"
                && path
                    .ancestors()
                    .nth(2)
                    .is_some_and(|dir| dir.ends_with(".sai/runs"))
        }
        _ => jsonl || json,
    }
}

#[cfg(test)]
mod tests;
