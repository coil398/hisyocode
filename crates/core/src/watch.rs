use crate::scan::{self, Agent, ClaudeStatuses, ScanRoot, ScanSnapshot};
use notify::event::{CreateKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::ops::ControlFlow::{self, Break, Continue};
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

/// Watch only the directories the file panel has read. Linux recursive watches
/// would enumerate the entire tree, including directories hidden by the panel.
pub struct ProjectWatcher {
    watcher: RecommendedWatcher,
    paths: HashSet<PathBuf>,
    changed: Arc<Mutex<Option<Instant>>>,
}

impl ProjectWatcher {
    pub fn new() -> notify::Result<Self> {
        let changed = Arc::new(Mutex::new(None));
        let pending = changed.clone();
        let watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            match result {
                Ok(event) if !matches!(event.kind, EventKind::Access(_)) => {
                    pending.lock().unwrap().get_or_insert_with(Instant::now);
                }
                Err(err) => crate::dlog::err("watch.project.event", &err.to_string()),
                _ => {}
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
        let mut pending = self.changed.lock().unwrap();
        if pending.is_some_and(|since| since.elapsed() >= Duration::from_millis(350)) {
            *pending = None;
            return true;
        }
        false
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

    pub fn change_notifier(&self) -> impl Fn(OwnedChanges) + Send + Sync + 'static {
        let pending = self.pending.clone();
        let wake = self.wake.clone();
        move |changes| {
            let mut pending = pending.lock().unwrap();
            let was_empty = !pending.full && pending.ids.is_empty();
            pending.full |= changes.full;
            pending.ids.extend(changes.ids);
            if was_empty && (pending.full || !pending.ids.is_empty()) {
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
    mut publish: impl FnMut(OwnedChanges) -> bool + Send + 'static,
) -> std::io::Result<OwnedEventWatcher> {
    let root = crate::events::events_dir(&home);
    std::fs::create_dir_all(&root)?;
    // Match the absolute paths reported by notify, including aliases resolved by FSEvents.
    let watched_root = root.canonicalize().unwrap_or_else(|_| root.clone());
    let event_root = watched_root.clone();
    let (wake, rx) = mpsc::sync_channel(1);
    let events = wake.clone();
    let pending = Arc::new(Mutex::new(OwnedChanges::default()));
    let event_pending = pending.clone();
    let stopped = Arc::new(AtomicBool::new(false));
    let worker_stopped = stopped.clone();
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
        let mut pending = event_pending.lock().unwrap();
        let was_empty = !pending.full && pending.ids.is_empty();
        collect_owned_changes(&event_root, result, &mut pending);
        if was_empty && (pending.full || !pending.ids.is_empty()) {
            let _ = events.try_send(());
        }
    }).map_err(std::io::Error::other)?;
    watcher.watch(&watched_root, RecursiveMode::Recursive).map_err(std::io::Error::other)?;
    let worker_pending = pending.clone();
    std::thread::Builder::new().name("hisyocode-watch-owned".into()).spawn(move || {
        const OWNED_THROTTLE: Duration = Duration::from_millis(100);
        const OWNED_LEADING_COALESCE: Duration = Duration::from_millis(10);
        let _watcher = watcher;
        if !publish(OwnedChanges { full: true, ..OwnedChanges::default() }) {
            return;
        }
        let mut last_published: Option<Instant> = None;
        while !worker_stopped.load(Ordering::Acquire) {
            if rx.recv().is_err() || worker_stopped.load(Ordering::Acquire) {
                return;
            }
            let wait = last_published.map_or(OWNED_LEADING_COALESCE, |at| {
                OWNED_THROTTLE.saturating_sub(at.elapsed()).max(OWNED_LEADING_COALESCE)
            });
            // A nonempty batch already has a wakeup. Only stopping can wake us again here.
            if rx.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
                return;
            }
            let changes = std::mem::take(&mut *worker_pending.lock().unwrap());
            if worker_stopped.load(Ordering::Acquire) || !publish(changes) {
                return;
            }
            last_published = Some(Instant::now());
        }
    })?;
    Ok(OwnedEventWatcher { wake, stopped, root, pending })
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
    let id = relative.strip_suffix(".jsonl").or_else(|| relative.strip_suffix(".meta.json"))?;
    (!id.is_empty()).then(|| id.replace('\\', "/"))
}

pub fn start(
    home: PathBuf,
    mut publish: impl FnMut(Vec<Agent>, bool) -> ControlFlow<(), Option<Duration>> + Send + 'static,
) -> ScanWatcher {
    let mut snapshot = ScanSnapshot::default();
    let owned = crate::events::events_dir(&home);
    let mut had_owned = false;
    spawn(home, true, move |roots, changed, claude| {
        let started = Instant::now();
        // イベントが来ないと次の走査はないので、読み残しを次回に持ち越さない。
        let agents = snapshot.collect(roots, changed, usize::MAX, claude);
        if !changed.is_empty() {
            let mut paths: Vec<_> = changed.iter().map(|path| path.to_string_lossy()).collect();
            paths.sort();
            crate::dlog::kv(
                "watch.scan",
                &[
                    ("roots", &changed.len().to_string()),
                    ("paths", &paths.join(" | ")),
                    ("n", &agents.len().to_string()),
                    ("ms", &started.elapsed().as_millis().to_string()),
                ],
            );
        }
        let has_owned = roots.iter().any(|root| root.path == owned);
        let owned_changed = had_owned != has_owned || changed.contains(&owned);
        had_owned = has_owned;
        let Continue(owned_refresh) = publish(agents, owned_changed) else {
            return Break(());
        };
        Continue(
            snapshot
                .status_refresh_in()
                .into_iter()
                .chain(owned_refresh)
                .min()
                .map(|delay| Instant::now() + delay),
        )
    })
}

pub(crate) fn start_events(tx: Sender<()>) -> ScanWatcher {
    spawn(crate::sys::home_dir(), false, move |_, _, _| {
        if tx.send(()).is_ok() {
            Continue(None)
        } else {
            Break(())
        }
    })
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
mod tests {
    use super::*;

    static NATIVE_WATCH_TESTS: Mutex<()> = Mutex::new(());

    struct TestHome(PathBuf);

    impl TestHome {
        fn new() -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            Self(
                std::env::temp_dir()
                    .join(format!("hisyocode-watch-{}-{nonce}", std::process::id())),
            )
        }
    }

    impl Drop for TestHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn claude_subagent_metadata_is_a_session_event() {
        let root = ScanRoot {
            path: PathBuf::from("/home/example/.claude/projects"),
            runtime: "claude".into(),
            kind: "jsonl".into(),
        };
        assert!(session_file(&root, &root.path.join("proj/parent/subagents/agent-a.meta.json")));
        assert!(!session_file(&root, &root.path.join("proj/agent-a.meta.json")));
    }

    #[test]
    fn register_skips_noise_dirs() {
        let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
        let home = TestHome::new();
        for path in [
            "ok/sub",
            "node_modules/x",
            "repo/.git/objects",
            "repo/.sai/runs",
            "repo/src",
        ] {
            std::fs::create_dir_all(home.0.join(path)).unwrap();
        }
        let mut monitor = Monitor::new(RecommendedWatcher::new(|_| {}, notify::Config::default()));
        let root = ScanRoot {
            path: home.0.clone(),
            runtime: "sai".into(),
            kind: "sai-runs".into(),
        };
        assert!(monitor.register(&root, &root.path));
        for path in ["", "ok", "ok/sub", "repo/.sai", "repo/.sai/runs"] {
            assert!(monitor.directories.contains(&home.0.join(path).canonicalize().unwrap()));
        }
        for path in ["node_modules", "repo/.git", "repo/src"] {
            assert!(!monitor.directories.contains(&home.0.join(path)));
        }
    }

    #[test]
    fn session_file_events_rescan_once_then_stay_idle() {
        let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
        let home = TestHome::new();
        let codex = home.0.join(".codex/sessions");
        let claude = home.0.join(".claude/projects");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::create_dir_all(&claude).unwrap();
        let (scans, scanned) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let mut first = true;
        let _watcher = spawn(home.0.clone(), false, move |_, changed, _| {
            if scans.send((changed.clone(), Instant::now())).is_err() {
                return Break(());
            }
            if std::mem::take(&mut first) && resume.recv_timeout(Duration::from_secs(30)).is_err() {
                return Break(());
            }
            Continue(None)
        });

        let (initial, _) = scanned.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(initial, HashSet::from([codex.clone(), claude]));
        // 初回走査中の複数イベントも、後続の一回にまとめる。
        let written = Instant::now();
        std::fs::write(codex.join("session.jsonl"), "{}\n").unwrap();
        std::fs::write(codex.join("session.jsonl"), "{}\n{}\n").unwrap();
        release.send(()).unwrap();

        let (rescanned, at) = scanned.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(rescanned, HashSet::from([codex.clone()]));
        assert!(at.duration_since(written) >= DEBOUNCE);

        std::fs::write(codex.join("unrelated.txt"), "ignored").unwrap();
        assert_eq!(
            scanned.recv_timeout(Duration::from_secs(3)),
            Err(RecvTimeoutError::Timeout),
        );
    }

    #[test]
    fn owned_thread_ids_use_relative_log_and_metadata_paths() {
        let root = Path::new("events");
        for (path, id) in [
            ("foo.jsonl", "foo"),
            ("foo.meta.json", "foo"),
            ("sub/dir/bar.jsonl", "sub/dir/bar"),
            ("sub/dir/bar.meta.json", "sub/dir/bar"),
            (r"sub\dir\bar.jsonl", "sub/dir/bar"),
        ] {
            assert_eq!(owned_thread_id_from_path(root, &root.join(path)).as_deref(), Some(id));
        }
        for path in [root.join("foo.tmp"), root.join("foo.json"), PathBuf::from("outside/foo.jsonl")] {
            assert_eq!(owned_thread_id_from_path(root, &path), None);
        }
    }

    #[test]
    fn owned_changes_accumulate_ids_and_keep_full_refresh_requests() {
        use notify::event::{AccessKind, Flag, ModifyKind};

        let root = Path::new("events");
        let mut pending = OwnedChanges::default();
        for event in [
            Event::new(EventKind::Access(AccessKind::Read)).add_path(root.join("ignored.jsonl")),
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("ignored.tmp")),
        ] {
            collect_owned_changes(root, Ok(event), &mut pending);
        }
        assert_eq!(pending, OwnedChanges::default());

        for result in [
            Err(notify::Error::generic("watch failed")),
            Ok(Event::new(EventKind::Access(AccessKind::Any)).set_flag(Flag::Rescan)),
            Ok(Event::new(EventKind::Modify(ModifyKind::Any))),
            Ok(Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("dir.jsonl"))),
            Ok(Event::new(EventKind::Remove(RemoveKind::Any)).add_path(root.join("sub/dir"))),
        ] {
            collect_owned_changes(root, result, &mut pending);
            let event = Event::new(EventKind::Modify(ModifyKind::Any))
                .add_path(root.join("foo.jsonl"))
                .add_path(root.join("foo.meta.json"))
                .add_path(root.join("sub/bar.jsonl"));
            collect_owned_changes(root, Ok(event), &mut pending);
            assert_eq!(std::mem::take(&mut pending), OwnedChanges {
                full: true, ids: BTreeSet::from(["foo".into(), "sub/bar".into()]),
            });
        }
    }

    #[test]
    fn owned_metadata_save_ignores_atomic_temp_file_events() {
        use notify::event::{ModifyKind, RenameMode};

        let root = Path::new("events");
        let mut pending = OwnedChanges::default();
        let temp = root.join("sub/.events.42.7.tmp");
        for event in [
            Event::new(EventKind::Create(CreateKind::File)).add_path(temp.clone()),
            Event::new(EventKind::Remove(RemoveKind::File)).add_path(temp),
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(root.join("sub/thread.meta.json")),
        ] {
            collect_owned_changes(root, Ok(event), &mut pending);
        }
        assert_eq!(pending, OwnedChanges { full: false, ids: BTreeSet::from(["sub/thread".into()]) });
    }

    #[test]
    fn owned_event_watcher_publishes_only_the_appended_thread_id() {
        use std::io::Write;

        let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
        let home = TestHome::new();
        let root = crate::events::events_dir(&home.0);
        let log = root.join("sub/dir/changed.jsonl");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(root.join("other.jsonl"), "{}\n").unwrap();
        std::fs::write(&log, "{}\n").unwrap();

        let (published, updates) = mpsc::channel();
        let _watcher = start_owned_changes(home.0.clone(), move |changes| published.send(changes).is_ok()).unwrap();
        let timeout = Duration::from_secs(5);
        assert_eq!(updates.recv_timeout(Duration::from_secs(30)).unwrap(), OwnedChanges { full: true, ids: BTreeSet::new() });
        // macOS は監視を始める直前に作ったファイルの通知を遅れて届ける。
        while updates.recv_timeout(Duration::from_secs(1)).is_ok() {}

        std::fs::OpenOptions::new().append(true).open(log).unwrap().write_all(b"{}\n").unwrap();
        assert_eq!(updates.recv_timeout(timeout).unwrap(), OwnedChanges {
            full: false, ids: BTreeSet::from(["sub/dir/changed".into()]),
        });
    }

    #[test]
    fn owned_event_watcher_publishes_metadata_changes() {
        let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
        let home = TestHome::new();
        let base = home.0.clone();
        let (published, updates) = mpsc::channel();
        let watcher = start_owned_changes(home.0.clone(), move |_| {
            let title = crate::event_replay::load_meta(&base, "owned-meta-thread")
                .and_then(|meta| meta.title);
            published.send(title).is_ok()
        }).unwrap();
        let events = crate::events::events_dir(&home.0);
        assert_eq!(watcher.root(), events);
        assert_eq!(updates.recv_timeout(Duration::from_secs(30)).unwrap(), None);

        crate::event_replay::save_meta(&home.0, &crate::event_replay::ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "owned-meta-thread".into(),
            agent: "claude".into(),
            native_session_id: None,
            parent: None,
            cwd: None,
            location: None,
            title: Some("metadata notification observed".into()),
            model: None,
        }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let title = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let title = updates.recv_timeout(remaining).unwrap();
            if let Some(title) = title {
                break title;
            }
        };
        assert_eq!(title, "metadata notification observed");
    }

    #[cfg(unix)]
    #[test]
    fn session_watch_rescans_when_a_link_target_changes() {
        use std::os::unix::fs::symlink;
        let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
        let home = TestHome::new();
        let root = home.0.join(".codex/sessions");
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(&root).unwrap();
        symlink(outside.path(), root.join("linked")).unwrap();
        symlink(&root, outside.path().join("cycle")).unwrap();
        let (scans, scanned) = mpsc::channel();
        let _watcher = spawn(home.0.clone(), false, move |_, changed, _| {
            if scans.send(changed.clone()).is_ok() { Continue(None) } else { Break(()) }
        });
        assert!(scanned.recv_timeout(Duration::from_secs(30)).unwrap().contains(&root));
        std::fs::write(outside.path().join("rollout.jsonl"), "{}\n").unwrap();
        let expected = HashSet::from([root.clone()]);
        assert_eq!(scanned.recv_timeout(Duration::from_secs(5)).unwrap(), expected);
        let next = tempfile::tempdir().unwrap();
        let replacement = home.0.join("replacement");
        symlink(next.path(), &replacement).unwrap();
        std::fs::rename(replacement, root.join("linked")).unwrap();
        assert_eq!(scanned.recv_timeout(Duration::from_secs(5)).unwrap(), expected);
        std::fs::write(next.path().join("rollout.jsonl"), "{}\n").unwrap();
        assert_eq!(scanned.recv_timeout(Duration::from_secs(5)).unwrap(), expected);
    }

    #[test]
    fn opencode_watch_matches_only_the_configured_database_and_its_wal() {
        let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
        let home = TestHome::new();
        let root = ScanRoot {
            path: home.0.join("custom.sqlite"),
            runtime: "opencode".into(),
            kind: "opencode-file".into(),
        };
        std::fs::create_dir_all(&home.0).unwrap();
        std::fs::write(&root.path, "fixture").unwrap();
        let mut monitor = Monitor::new(RecommendedWatcher::new(|_| {}, notify::Config::default()));
        assert!(monitor.register(&root, &root.path));
        let mut changed = HashSet::new();
        let wal = scan::wal_path(&root.path);
        let event = Event::new(EventKind::Any)
            .add_path(wal.parent().unwrap().canonicalize().unwrap().join(wal.file_name().unwrap()));
        assert!(monitor.change(std::slice::from_ref(&root), event, &mut changed));
        assert_eq!(changed, HashSet::from([root.clone().path]));
        assert!(!session_file(&root, &home.0.join("opencode.db-wal")));
    }

    fn write_claude_log(path: &Path, id: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let row = serde_json::json!({
            "type": "user", "sessionId": id, "cwd": "/proj",
            "message": {"role": "user", "content": format!("prompt {id}")},
        });
        std::fs::write(path, format!("{row}\n")).unwrap();
    }

    fn write_claude_record(path: &Path, pid: u32, start: &str, id: &str, status: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let record = serde_json::json!({
            "pid": pid, "sessionId": id, "procStart": start, "status": status,
        });
        std::fs::write(path, record.to_string()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn claude_sessions_event_updates_status_without_scanning_projects() {
        let home = TestHome::new();
        let projects = home.0.join(".claude/projects");
        write_claude_log(&projects.join("main.jsonl"), "main");
        let pid = std::process::id();
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let start = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap();
        let record = home.0.join(format!(".claude/sessions/{pid}.json"));
        write_claude_record(&record, pid, start, "main", "idle");

        let (tx, rx) = mpsc::channel();
        let mut snapshot = ScanSnapshot::default();
        let _watcher = spawn(home.0.clone(), true, move |roots, selected, claude| {
            let agents = snapshot.collect(roots, selected, usize::MAX, claude);
            let statuses: Vec<_> = agents.into_iter().map(|agent| (agent.session_id, agent.status)).collect();
            if tx.send((selected.clone(), statuses)).is_ok() { Continue(None) } else { Break(()) }
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(30)).unwrap(), (
            HashSet::from([projects]),
            vec![("main".into(), "idle".into())],
        ));
        write_claude_record(&record, pid, start, "main", "busy");
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), (
            HashSet::new(),
            vec![("main".into(), "running".into())],
        ));
    }

    #[test]
    fn claude_timer_rechecks_busy_pids_and_polls_unwatched_status_dirs() {
        for watched in [true, false] {
            let home = TestHome::new();
            let projects = home.0.join(".claude/projects");
            let sessions = home.0.join(".claude/sessions");
            let proc_root = home.0.join("proc");
            let stat = proc_root.join("123/stat");
            std::fs::create_dir_all(stat.parent().unwrap()).unwrap();
            std::fs::write(&stat, format!("123 (claude) code) S {} 4321 0\n", "0 ".repeat(18))).unwrap();
            write_claude_log(&projects.join("main.jsonl"), "main");
            write_claude_log(&projects.join("other.jsonl"), "other");
            write_claude_record(&sessions.join("123.json"), 123, "4321", "main", "busy");
            let provider_paths = HashSet::from([projects.clone()]);
            let roots = [ScanRoot { path: projects.clone(), runtime: "claude".into(), kind: "jsonl".into() }];
            let status_roots = scan::claude_status_roots(&roots);
            let fallback = if watched { HashSet::new() } else { HashSet::from([sessions.clone()]) };

            let now = Instant::now();
            let mut claude = ClaudeStatuses::new(now);
            let mut snapshot = ScanSnapshot::default();
            let no_roots = HashSet::new();
            let refresh = |claude: &mut ClaudeStatuses, at| {
                claude.refresh(&status_roots, &no_roots, &fallback, at, |_| Some(proc_root.clone()))
            };
            assert!(refresh(&mut claude, now));
            let initial = snapshot.collect(&roots, &provider_paths, usize::MAX, &claude);
            assert_eq!(initial.iter().find(|agent| agent.session_id == "main").unwrap().status, "running");

            std::fs::remove_file(&stat).unwrap();
            write_claude_record(&sessions.join("124.json"), 124, "5432", "other", "idle");
            write_claude_log(&projects.join("unseen.jsonl"), "unseen");
            let due = claude.deadline().unwrap();
            assert!(due - now <= Duration::from_secs(30));
            assert!(!refresh(&mut claude, due - Duration::from_millis(1)));
            assert!(refresh(&mut claude, due));
            let after = snapshot.collect(&roots, &no_roots, usize::MAX, &claude);
            assert_eq!(after.len(), 2);
            assert_eq!(after.iter().find(|agent| agent.session_id == "main").unwrap().status, "idle");
            assert_eq!(after.iter().find(|agent| agent.session_id == "other").unwrap().status,
                if watched { "running" } else { "idle" });
        }
    }

    #[test]
    fn alternating_provider_and_owned_updates_preserve_deduplication_and_links() {
        use crate::agent::{AgentEvent, ThreadEvent, ThreadId};
        use crate::event_replay::{self, ThreadMeta};
        use std::collections::BTreeMap;

        let _native_watch = NATIVE_WATCH_TESTS.lock().unwrap();
        let home = TestHome::new();
        let projects = home.0.join(".claude/projects");
        let events = crate::events::events_dir(&home.0);
        let shared_log = projects.join("shared.jsonl");
        write_claude_log(&shared_log, "shared");
        write_claude_log(&projects.join("provider-parent.jsonl"), "provider-parent");
        write_claude_log(&projects.join("owned-parent/subagents/agent-provider-child.jsonl"), "owned-parent");
        for (thread, native, parent) in [
            ("app-shared", "shared", None),
            ("app-parent", "owned-parent", None),
            ("app-child", "owned-child", Some("provider-parent")),
        ] {
            event_replay::save_meta(&home.0, &ThreadMeta {
                side_session: false,
                account_profile: None,
                thread_id: thread.into(), agent: "claude".into(), native_session_id: Some(native.into()),
                parent: parent.map(str::to_owned), cwd: None, location: None, title: None, model: None,
            }).unwrap();
            event_replay::append(&home.0, &ThreadEvent {
                thread_id: ThreadId(thread.into()), seq: 1, at_ms: 1,
                event: AgentEvent::Started { native_session_id: native.into(), model: "m".into() },
            }).unwrap();
        }

        let shared_event = event_replay::meta_path(&home.0, "app-shared").unwrap();
        let mut routing_monitor = Monitor::new(RecommendedWatcher::new(|_| {}, notify::Config::default()));
        let routing_roots = routing_monitor.refresh(&home.0, false);
        let initial_roots: HashSet<_> = routing_roots.iter().map(|root| root.path.clone()).collect();
        assert_eq!(initial_roots, HashSet::from([projects.clone(), events.clone()]));
        let mut snapshot = ScanSnapshot::default();
        let mut owned = Vec::new();
        let claude = ClaudeStatuses::new(Instant::now());
        let mut collect = |selected: &HashSet<PathBuf>| {
            let agents = snapshot.collect(&routing_roots, selected, usize::MAX, &claude);
            if selected.contains(&events) {
                owned = event_replay::list_sessions(&home.0);
            }
            let scanned = agents.iter().map(crate::session::from_agent).collect();
            let merged = event_replay::merge_sessions(scanned, owned.clone());
            merged.into_iter().map(|session| (session.id.0, session.parent.map(|id| id.0))).collect::<Vec<_>>()
        };
        let initial = collect(&initial_roots);
        let by_id: BTreeMap<_, _> = initial.iter().cloned().collect();
        assert_eq!(initial.len(), 5, "{initial:?}");
        assert_eq!(by_id.get("owned-child").unwrap().as_deref(), Some("provider-parent"));
        assert!(by_id.iter().any(|(id, parent)| id.contains("provider-child") && parent.as_deref() == Some("owned-parent")));
        assert_eq!(initial.iter().filter(|(id, _)| id == "shared").count(), 1);

        for _ in 0..2 {
            for (path, root) in [(&shared_event, &events), (&shared_log, &projects)] {
                use std::io::Write;
                let modified = path.metadata().unwrap().modified().unwrap();
                let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
                file.write_all(b"\n").unwrap();
                file.set_modified(modified).unwrap();
                let event = Event::new(EventKind::Modify(notify::event::ModifyKind::Any)).add_path(path.clone());
                let mut selected = HashSet::new();
                assert!(routing_monitor.change(&routing_roots, event, &mut selected));
                assert_eq!(selected, HashSet::from([root.clone()]));
                let rows = collect(&selected);
                assert_eq!(rows, initial);
            }
        }
    }

    #[test]
    fn fallback_waits_sixty_seconds_after_scan_finishes() {
        let start = Instant::now();
        let mut fallback = Fallback::new(start);
        assert!(!fallback.is_due(start + Duration::from_millis(59_999)));
        assert!(fallback.is_due(start + Duration::from_secs(60)));
        let finished = start + Duration::from_secs(88);
        fallback.scanned(finished);
        assert!(!fallback.is_due(finished + Duration::from_millis(59_999)));
        assert!(fallback.is_due(finished + Duration::from_secs(60)));
    }
}
