use super::*;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};

use hisyocode_core::announce::TurnNotice;
use hisyocode_core::event_replay::{ArchivedHooks, History, TurnStub};
use hisyocode_core::{diff_comments, extra, project_meta, settings_layers, titles};
use hisyocode_core::usage_history::{ThreadBreakdown, ThreadUsage};

static DETAIL_USAGE_TASK: std::sync::LazyLock<gpui::TaskLabel> = std::sync::LazyLock::new(gpui::TaskLabel::new);

/// Include the visible recent turns: the next turn pushes the oldest of them out of the recent tail.
fn history_viewport_window(
    requested: Range<usize>, previous: &Range<usize>, end: usize, follow_tail: bool,
) -> Range<usize> {
    let window = if requested.start >= end || requested.is_empty() {
        0..0
    } else {
        requested.start..requested.end.min(end)
    };
    if !follow_tail || previous.is_empty() || (previous.end != end && !window.is_empty()) {
        return window;
    }
    // At the live edge, hydrating an old turn can push its own top out of view.
    // Evicting it immediately makes the shorter placeholder visible again.
    // Hold the measured tail until the reader scrolls away or a new turn advances it.
    let start = if window.is_empty() { previous.start.min(end) } else { window.start.min(previous.start) };
    start..end
}

#[test]
fn following_history_tail_does_not_evict_rows_when_they_grow() {
    let end = 100;
    let mut kept = history_viewport_window(92..104, &(0..0), end, true);
    for measured in [97..104, 100..104, 95..104, 0..0] {
        kept = history_viewport_window(measured, &kept, end, true);
        assert_eq!(kept, 92..100);
    }
    assert_eq!(history_viewport_window(98..104, &(19..24), end, true), 98..100);
    assert_eq!(history_viewport_window(19..24, &kept, end, false), 19..24);
    assert_eq!(history_viewport_window(99..105, &kept, end + 1, true), 99..101);
    // A new turn keeps the tail until the visible rows are measured.
    assert_eq!(history_viewport_window(0..0, &kept, end + 1, true), 92..101);
}

#[test]
fn history_window_reload_keeps_usage_for_the_current_thread_only() {
    let key = ThreadKey("current".into());
    let another = ThreadKey("another".into());
    let breakdown = Arc::new(ThreadBreakdown::default());
    let mut refresh = RefreshState {
        detail: Some((key.clone(), 1)),
        usage_display: Some(ThreadUsageDisplay {
            key: key.clone(),
            breakdown: Some(breakdown.clone()),
            compact_threshold: Some(200_000),
        }),
        ..RefreshState::default()
    };

    // A viewport change invalidates transcript detail while it loads.
    refresh.detail.take();
    assert!(Arc::ptr_eq(refresh.usage_for(&key).unwrap(), &breakdown));
    assert_eq!(refresh.compact_threshold_for(&key), Some(200_000));
    assert!(refresh.usage_for(&another).is_none());
    assert!(refresh.compact_threshold_for(&another).is_none());
}

#[derive(PartialEq)]
struct ThreadUsageDisplay {
    key: ThreadKey,
    breakdown: Option<Arc<ThreadBreakdown>>,
    compact_threshold: Option<u64>,
}

#[derive(Default)]
pub(super) struct RefreshState {
    owned_watcher: Option<OwnedWatcher>,
    owned_start: Option<ThreadJob<Result<OwnedWatcher, SessionList>>>,
    first_list_paint: Option<std::time::Instant>,
    pub revision: u64,
    pub(super) reconnecting: BTreeMap<ThreadKey, ThreadJob<ThreadId>>,
    pub(super) last_connection_selection: Option<ThreadKey>,
    pub(super) home: Option<PathBuf>,
    pub(super) detail_busy: bool,
    pub(super) detail: Option<(ThreadKey, u64)>,
    detail_source_revision: u64,
    detail_failed: Option<(ThreadKey, u64)>,
    usage_busy: bool,
    usage_loaded: Option<(ThreadKey, u64)>,
    usage_has_rates: bool,
    replay_usage: Option<(ThreadKey, u64, Arc<ThreadUsage>)>,
    history: Option<Arc<WindowedHistory>>,
    recent_details: Vec<Arc<WindowedHistory>>,
    /// Hook items outside the retained turns, kept only while a panel lists them.
    hooks: Option<(ThreadKey, ArchivedHooks)>,
    window: Range<usize>,
    /// The window currently shown; the next load keeps it resident so a reversed scroll finds it loaded.
    retain: Range<usize>,
    window_follows_tail: bool,
    history_selected: bool,
    history_selection_revision: u64,
    palette_history: Option<(u64, u64, u64)>,
    prices: Arc<Mutex<crate::usage_pricing::PriceMemo>>,
    remote_prices: Arc<Mutex<crate::usage_pricing::PriceMemo>>,
    remote_price_busy: bool,
    pub remote_usage: Option<(ThreadKey, Arc<ThreadBreakdown>)>,
    usage_display: Option<ThreadUsageDisplay>,
    agy_usage_checked: Option<std::time::Instant>,
    thresholds: Arc<Mutex<Thresholds>>,
    frame_busy: bool,
    picker_prefs_loading: bool,
    frame_started: Option<Instant>,
    pub frame: FrameData,
    project_revision: u64,
    live_busy: bool,
    title_job: Option<TitleJob>,
    title_requests: BTreeSet<ThreadKey>,
    title_retry: BTreeMap<(String, Option<String>), Instant>,
    branch_checked: BTreeSet<ThreadKey>,
    branch_renaming: bool,
    pub(super) live_select: Option<ThreadId>,
    schedule_loading: bool,
    schedule_running: Vec<ScheduleJob>,
    pub(super) git_busy: bool,
    pub(super) queue_sending: BTreeMap<ThreadKey, PendingQueueSend>,
    queue_flush_skips: BTreeMap<ThreadKey, (String, &'static str)>,
    pub(super) agent_job_wakeup: Option<AgentJobWakeup>,
}

pub(super) struct AgentJobWakeup(Arc<super::terminal_worker::Wakeup>);

impl AgentJobWakeup {
    pub(super) fn new(wakeup: Arc<super::terminal_worker::Wakeup>) -> Self {
        Self(wakeup)
    }

    pub(super) fn handle(&self) -> Arc<super::terminal_worker::Wakeup> {
        self.0.clone()
    }
}

impl Drop for AgentJobWakeup {
    fn drop(&mut self) {
        self.0.signal(true);
    }
}

impl RefreshState {
    pub(super) fn agent_job_wakeup(&self) -> Option<Arc<super::terminal_worker::Wakeup>> {
        self.agent_job_wakeup.as_ref().map(AgentJobWakeup::handle)
    }
}

type PrDelivery = (hisyocode_core::automation::Event, hisyocode_core::automation::PrDelivery);

pub(super) struct WatchedPull {
    generation: u64,
    next_tick: u64,
    polling: bool,
    watch: hisyocode_core::pr_watch::PrWatch,
    undelivered: Vec<PrDelivery>,
}

impl WatchedPull {
    pub(super) fn new(cwd: PathBuf, number: u64, generation: u64) -> Self {
        Self {
            generation,
            next_tick: 0,
            polling: false,
            watch: hisyocode_core::pr_watch::PrWatch::new(cwd, number),
            undelivered: Vec::new(),
        }
    }
}

fn deliver_pr_events(
    store: &hisyocode_core::automation::Store,
    cwd: &Path,
    mut pending: Vec<PrDelivery>,
) -> Vec<PrDelivery> {
    pending.retain(|(event, delivery)| {
        let trigger = format!("{:?}", event.trigger);
        match store.enqueue_project(cwd, event.clone(), delivery) {
            Ok(count) => {
                if count > 0 {
                    hisyocode_core::dlog::kv("automation.pr_queued",
                        &[("trigger", &trigger), ("count", &count.to_string())]);
                }
                false
            }
            Err(error) => {
                hisyocode_core::dlog::kv("automation.pr_enqueue_failed",
                    &[("trigger", &trigger), ("error", &error)]);
                true
            }
        }
    });
    pending
}

struct ScheduleJob {
    project: ProjectDirectory,
    manual: bool,
    job: ThreadJob<schedule_ui::ScheduleResult>,
}

pub(super) struct ThreadJob<T>(pub(super) mpsc::Receiver<Result<T, String>>);

impl<T: Send + 'static> ThreadJob<T> {
    pub(super) fn spawn(
        name: &str, work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<Self, String> {
        Self::spawn_notifying(name, None, work)
    }

    pub(super) fn spawn_notifying(
        name: &str,
        wakeup: Option<Arc<super::terminal_worker::Wakeup>>,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<Self, String> {
        let (done, result) = mpsc::channel();
        std::thread::Builder::new().name(name.into()).spawn(move || {
            let _ = done.send(work());
            if let Some(wakeup) = wakeup {
                wakeup.signal(false);
            }
        }).map_err(|error| error.to_string())?;
        Ok(Self(result))
    }

    pub(super) fn poll(&self) -> Option<Result<T, String>> {
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("処理結果を受け取れません".into())),
        }
    }
}

pub(super) struct PendingQueueSend {
    item: QueueItem,
    job: ThreadJob<QueueDelivery>,
    pending: Option<usize>,
}

enum QueueTarget {
    Running(ThreadId),
    Idle(Option<ThreadId>),
    SavedAutoResume(usize),
}

impl RefreshState {
    pub(super) fn queue_item_sending(&self, id: &str) -> bool {
        self.queue_sending.values().any(|send| send.item.id == id)
    }

    pub(super) fn queue_item_shown_in_transcript(&self, id: &str) -> bool {
        self.queue_sending.values().any(|send| send.item.id == id && send.pending.is_some())
    }
}

type Thresholds = BTreeMap<(Option<PathBuf>, String), Option<u64>>;

fn acp_lost_turn(session: &Session) -> bool {
    session.turns.last().is_some_and(|turn| {
        (turn.status == TurnStatus::Interrupted && turn.completed_at.is_none())
            || matches!(turn.status, TurnStatus::Failed(_)) && turn.items.iter().any(|item| {
                matches!(item, TurnItem::Error { message, .. } if message == "timeout")
            })
    })
}

struct OwnedWatcher {
    _watcher: hisyocode_core::watch::OwnedEventWatcher,
    resident_changes: Option<(hisyocode_core::agent::Supervisor, hisyocode_core::agent::SubscriptionId)>,
    results: OwnedResults,
    histories: Arc<Mutex<OwnedHistories>>,
}

impl Drop for OwnedWatcher {
    fn drop(&mut self) {
        if let Some((supervisor, subscription)) = &self.resident_changes {
            supervisor.unsubscribe(*subscription);
        }
    }
}

struct OwnedUpdate {
    list: SessionList,
    changed: BTreeSet<ThreadKey>,
}

struct OwnedResults {
    latest: Arc<Mutex<Option<OwnedUpdate>>>,
    wake: mpsc::Receiver<()>,
}

impl OwnedResults {
    fn try_recv(&self) -> Result<OwnedUpdate, mpsc::TryRecvError> {
        loop {
            self.wake.try_recv()?;
            if let Some(update) = self.latest.lock().unwrap().take() {
                return Ok(update);
            }
        }
    }

    #[cfg(test)]
    fn recv_timeout(&self, timeout: Duration) -> Result<SessionList, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        loop {
            self.wake.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
            if let Some(update) = self.latest.lock().unwrap().take() {
                return Ok(update.list);
            }
        }
    }
}

#[derive(Default)]
struct OwnedHistories {
    entries: BTreeMap<String, OwnedEntry>,
    selected: Option<String>,
    selection_revision: u64,
}

const OWNED_HISTORY_CACHE: usize = 48;

type OwnedNotice = ((u64, u64), TurnNotice);

impl OwnedHistories {
    fn shared_replay(&mut self, id: &str) -> Option<Arc<Mutex<OwnedReplay>>> {
        let entry = self.entries.get_mut(id)?;
        entry.used = Instant::now();
        Some(entry.replay.clone())
    }

    /// A reader holding this history drops the window itself in `release_replay`.
    fn deselect(&self, id: &str) {
        let Some(entry) = self.entries.get(id) else { return };
        if let Ok(mut replay) = entry.replay.try_lock() {
            replay.deselect();
        }
    }

    fn trim(&self, limit: usize) -> usize {
        let mut retained: Vec<_> = self.entries.iter()
            .filter(|(id, _)| self.selected.as_ref() != Some(*id))
            .filter_map(|(_, entry)| Some((entry.used, entry.replay.try_lock().ok()?)))
            .filter(|(_, replay)| replay.history.is_some())
            .collect();
        let excess = retained.len().saturating_sub(limit);
        if excess != 0 {
            retained.select_nth_unstable_by_key(excess - 1, |(used, _)| *used);
            for (_, mut replay) in retained.into_iter().take(excess) {
                replay.history = None;
            }
        }
        excess
    }
}

/// Finish a read. Only the selected thread keeps its window; the selection cannot change in between.
fn release_replay(histories: &Mutex<OwnedHistories>, id: &str, mut replay: MutexGuard<'_, OwnedReplay>) {
    let cache = histories.lock().unwrap();
    if cache.selected.as_deref() != Some(id) {
        replay.deselect();
    }
    drop(replay);
}

/// One thread's history. The watcher, the open conversation and the phone take turns updating it,
/// so each of them reads only what was appended. Never wait for it while holding `OwnedHistories`.
#[derive(Default)]
struct OwnedReplay {
    history: Option<History>,
    last_event: Option<(u64, u64)>,
    notified_event: Option<(u64, u64)>,
    pending_notices: Vec<OwnedNotice>,
}

impl OwnedReplay {
    fn deselect(&mut self) {
        if let Some(history) = &mut self.history {
            history.deselect();
        }
    }

    fn refresh(&mut self, home: &Path, id: &str) -> Result<&mut History, String> {
        let history = self.history.get_or_insert_with(|| History::new(home, id));
        let seen = self.last_event;
        history.refresh_observing(|event| {
            let marker = (event.at_ms, event.seq);
            if seen.is_none_or(|seen| marker > seen) {
                self.last_event = self.last_event.max(Some(marker));
                if let Some(notice) = TurnNotice::from_event(&event.event) {
                    self.pending_notices.push((marker, notice));
                }
            }
        })?;
        Ok(history)
    }

    /// Take the notices that arrived since the previous call. The first call reports those after `since`.
    fn take_notices(&mut self, since: Option<u64>) -> Vec<OwnedNotice> {
        let mut notices = std::mem::take(&mut self.pending_notices);
        notices.retain(|(marker, _)| since.is_some_and(|since| {
            self.notified_event.map_or(marker.0 >= since, |prior| *marker > prior)
        }));
        notices.sort_by_key(|(marker, _)| *marker);
        notices.dedup_by_key(|(marker, _)| *marker);
        self.notified_event = self.last_event;
        notices
    }
}

struct OwnedEntry {
    replay: Arc<Mutex<OwnedReplay>>,
    stamp: HistoryStamp,
    summary: Session,
    reconnectable: bool,
    activity: Option<hisyocode_core::notify::Activity>,
    title_input: hisyocode_core::titles::Input,
    used: Instant,
}

struct TitleJob {
    key: ThreadKey,
    explicit: bool,
    provider_location: (String, Option<String>),
    job: ThreadJob<String>,
}

fn title_provider_location(session: &Session) -> (String, Option<String>) {
    let distro = match session.location.as_ref() {
        Some(Location::Wsl { distro }) => Some(distro.to_ascii_lowercase()),
        _ => None,
    };
    (session_list::runtime_name(&session.agent).to_owned(), distro)
}

struct WindowedHistory {
    key: ThreadKey,
    stubs: BTreeMap<usize, TurnStub>,
    shell_calls: Arc<[hisyocode_core::subagents::external::Call]>,
    plan: session_list::TranscriptPlan,
    /// Parsed before the window is shown, so no row is drawn without its text.
    rows: crate::transcript_cache::PreparedRows,
    images: crate::transcript_image::ImageSizes,
    source: Arc<Session>,
    progress: Option<TurnProgress>,
    find_query: String,
    archived_hits: Arc<[hisyocode_core::search::SessionHit]>,
}

#[derive(Clone, PartialEq, Eq)]
struct HistoryStamp {
    log: Option<(u64, std::time::SystemTime, u64)>,
    meta: Option<(u64, std::time::SystemTime, u64)>,
    pending: Result<Option<BTreeSet<String>>, hisyocode_core::agent::AgentError>,
    execution: Option<(hisyocode_core::agent::SessionStatus, u64)>,
}

impl HistoryStamp {
    fn read(home: &Path, id: &str, supervisor: Option<&hisyocode_core::agent::Supervisor>) -> Self {
        let stamp = |path: Result<PathBuf, &'static str>| {
            let meta = std::fs::metadata(path.ok()?).ok()?;
            #[cfg(unix)]
            let file = std::os::unix::fs::MetadataExt::ino(&meta);
            #[cfg(windows)]
            let file = std::os::windows::fs::MetadataExt::creation_time(&meta);
            Some((meta.len(), meta.modified().ok()?, file))
        };
        let thread = ThreadId(id.to_owned());
        Self {
            execution: supervisor.and_then(|supervisor| {
                Some((supervisor.status(&thread)?, supervisor.session_generation(&thread)?))
            }),
            log: stamp(hisyocode_core::events::log_path(home, id)),
            meta: stamp(hisyocode_core::event_replay::meta_path(home, id)),
            pending: supervisor.map_or(Ok(None), |supervisor| supervisor.pending_ids(&thread)),
        }
    }
}

struct PendingOwnedReplay {
    id: String,
    stamp: HistoryStamp,
    replay: Arc<Mutex<OwnedReplay>>,
}

impl PendingOwnedReplay {
    /// Returns nothing when the log cannot be read. The next change retries it.
    fn load(
        self, home: &Path, supervisor: Option<&hisyocode_core::agent::Supervisor>,
        histories: &Mutex<OwnedHistories>, notice_since: Option<u64>, started: Instant,
    ) -> Option<(String, OwnedEntry, Vec<crate::fill::TurnEvent>)> {
        let Self { id, stamp, replay: shared } = self;
        let mut replay = shared.lock().unwrap();
        let read = replay.refresh(home, &id)
            .map(|history| (history.summary_raw(), history.activity(), history.title_input().clone()));
        let notices = if read.is_ok() { replay.take_notices(notice_since) } else { Vec::new() };
        release_replay(histories, &id, replay);
        let ((mut summary, process_started_seq), activity, title_input) = match read {
            Ok(read) => read,
            Err(error) => {
                hisyocode_core::dlog::err("app.owned.read", &error);
                return None;
            }
        };
        hisyocode_core::event_replay::finish_summary(home, &id, supervisor, &mut summary, process_started_seq);
        let (mut summary, reconnectable) = session_list::finish_owned_thread(home, &id, summary);
        let key = ThreadKey::of(&summary);
        let notices = notices.into_iter().map(|(marker, notice)| (key.clone(), marker, notice)).collect();
        if summary.turns.len() > 1 {
            summary.turns = summary.turns.pop().into_iter().collect();
        }
        Some((id, OwnedEntry {
            replay: shared, stamp, summary, reconnectable, activity, title_input, used: started,
        }, notices))
    }
}

impl OwnedWatcher {
    fn start(home: PathBuf, supervisor: Option<hisyocode_core::agent::Supervisor>) -> std::io::Result<Self> {
        let (finished, wake) = mpsc::sync_channel(1);
        let latest: Arc<Mutex<Option<OwnedUpdate>>> = Arc::new(Mutex::new(None));
        let published = latest.clone();
        let histories = Arc::new(Mutex::new(OwnedHistories::default()));
        let watched = histories.clone();
        let mut first = true;
        let started_at = super::unread::now_ms();
        let subscription_owner = supervisor.as_ref().map(|supervisor| supervisor.handle());
        let watcher = hisyocode_core::watch::start_owned_changes(home.clone(), move |changes| {
            let started = Instant::now();
            let mut changed = BTreeSet::new();
            let full = changes.full;
            let ids = if full {
                let ids = hisyocode_core::event_replay::list_thread_ids(&home);
                watched.lock().unwrap().entries.retain(|id, entry| {
                    let keep = ids.binary_search(id).is_ok();
                    if !keep {
                        changed.insert(ThreadKey::of(&entry.summary));
                    }
                    keep
                });
                ids
            } else {
                let mut ids = changes.ids;
                if let Some(supervisor) = &supervisor {
                    ids.extend(supervisor.list().into_iter()
                        .filter(|thread| !thread.status.is_exited())
                        .map(|thread| thread.thread_id.0));
                }
                ids.extend(watched.lock().unwrap().entries.iter()
                    .filter(|(_, entry)| !matches!(entry.stamp.pending, Ok(None)))
                    .map(|(id, _)| id.clone()));
                ids.into_iter().collect()
            };
            let checked = ids.len();
            let stat_started = Instant::now();
            let stamps: Vec<_> = ids.into_iter().map(|id| {
                let stamp = HistoryStamp::read(&home, &id, supervisor.as_ref());
                (id, stamp)
            }).collect();
            let (pending, deleted) = {
                let mut cache = watched.lock().unwrap();
                let mut pending = Vec::new();
                for (id, stamp) in stamps {
                    if !full && stamp.log.is_none() {
                        if let Some(entry) = cache.entries.remove(&id) {
                            changed.insert(ThreadKey::of(&entry.summary));
                        }
                    } else if cache.entries.get(&id).is_none_or(|entry| entry.stamp != stamp) {
                        pending.push((id, stamp));
                    }
                }
                (pending, changed.len())
            };
            let stat_time = stat_started.elapsed();
            let replay_started = Instant::now();
            let first_pass = std::mem::take(&mut first);
            if pending.is_empty() && !first_pass && deleted == 0 {
                return true;
            }

            let pending_count = pending.len();
            let notice_since = (!first_pass).then_some(started_at);
            let load = |work: PendingOwnedReplay| work.load(&home, supervisor.as_ref(), &watched, notice_since, started);
            let mut replayed = 0;
            let mut notices = Vec::new();
            let parallelism = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 6);
            let mut pending = pending.into_iter();
            while pending.len() != 0 {
                let work: Vec<_> = {
                    let cache = watched.lock().unwrap();
                    pending.by_ref().take(OWNED_HISTORY_CACHE).map(|(id, stamp)| {
                        let replay = cache.entries.get(&id).map(|entry| entry.replay.clone()).unwrap_or_default();
                        PendingOwnedReplay { id, stamp, replay }
                    }).collect()
                };
                let results: Vec<_> = if work.len() < 4 {
                    work.into_iter().filter_map(load).collect()
                } else {
                    let worker_count = parallelism.min(work.len());
                    let work: Vec<_> = work.into_iter().map(|item| Mutex::new(Some(item))).collect();
                    let next = AtomicUsize::new(0);
                    std::thread::scope(|scope| {
                        let workers: Vec<_> = (0..worker_count).map(|_| scope.spawn(|| {
                            let mut results = Vec::new();
                            while let Some(slot) = work.get(next.fetch_add(1, Ordering::Relaxed)) {
                                let item = slot.lock().unwrap().take().unwrap();
                                results.extend(load(item));
                            }
                            results
                        })).collect();
                        workers.into_iter().flat_map(|worker| worker.join().unwrap()).collect()
                    })
                };
                let mut replaced = Vec::new();
                let mut cache = watched.lock().unwrap();
                for (id, mut entry, thread_notices) in results {
                    replayed += 1;
                    changed.insert(ThreadKey::of(&entry.summary));
                    notices.extend(thread_notices);
                    if let Some(old) = cache.entries.get(&id) {
                        entry.used = entry.used.max(old.used);
                    }
                    replaced.extend(cache.entries.insert(id, entry));
                }
                cache.trim(OWNED_HISTORY_CACHE);
                drop(cache);
                drop(replaced);
            }
            if !first_pass && replayed == 0 && deleted == 0 {
                return true;
            }
            let replay_time = replay_started.elapsed();
            let build_started = Instant::now();
            let cache = watched.lock().unwrap();
            let mut list = SessionList::new(Vec::with_capacity(cache.entries.len()));
            for entry in cache.entries.values() {
                if entry.reconnectable {
                    list.reconnectable.insert(ThreadKey::of(&entry.summary));
                }
                list.unread_activity.push((
                    ThreadKey::of(&entry.summary),
                    entry.activity,
                    session_list::display_title(&entry.summary).to_owned(),
                ));
                if titles::supported(&entry.summary.agent) && entry.title_input.available() {
                    list.title_inputs.insert(ThreadKey::of(&entry.summary), entry.title_input.clone());
                }
                list.push(entry.summary.clone());
            }
            drop(cache);
            let build_time = build_started.elapsed();
            let elapsed = started.elapsed();
            if owned_load_logged(changes.full, elapsed) {
                hisyocode_core::dlog::kv("app.owned.load", &[
                    ("n", &list.sessions.len().to_string()),
                    ("pending", &pending_count.to_string()),
                    ("replayed", &replayed.to_string()),
                    ("deleted", &deleted.to_string()),
                    ("ms", &elapsed.as_millis().to_string()),
                    ("full", if changes.full { "yes" } else { "no" }),
                    ("checked", &checked.to_string()),
                    ("stat_ms", &stat_time.as_millis().to_string()),
                    ("replay_ms", &replay_time.as_millis().to_string()),
                    ("build_ms", &build_time.as_millis().to_string()),
                ]);
            }
            let replaced = {
                let mut latest = published.lock().unwrap();
                // The list can supersede an unconsumed batch, but detail still needs its changes.
                if let Some(previous) = latest.as_mut() {
                    changed.append(&mut previous.changed);
                    list.turn_notices = std::mem::take(&mut previous.list.turn_notices);
                }
                list.turn_notices.extend(notices);
                list.turn_notices.sort_by(|(key_a, marker_a, _), (key_b, marker_b, _)| {
                    (marker_a, key_a).cmp(&(marker_b, key_b))
                });
                latest.replace(OwnedUpdate { list, changed })
            };
            drop(replaced);
            !matches!(finished.try_send(()), Err(mpsc::TrySendError::Disconnected(_)))
        })?;
        hisyocode_core::dlog::kv("app.owned.watch", &[("root", &watcher.root().to_string_lossy())]);
        let resident_changes = subscription_owner.and_then(|supervisor| {
            supervisor.subscribe_history_changes(watcher.change_notifier())
                .map(|subscription| (supervisor, subscription))
        });
        Ok(Self { _watcher: watcher, resident_changes, results: OwnedResults { latest, wake }, histories })
    }
}

/// A short incremental update runs about once a second. The bench counts every update from the log.
fn owned_load_logged(full: bool, elapsed: Duration) -> bool {
    cfg!(feature = "bench") || full || elapsed >= Duration::from_millis(50)
}

#[derive(Default, PartialEq)]
pub(crate) struct FrameData {
    pub features: extra::Features,
    pub resolved: Option<settings_layers::Resolved>,
    title_enabled: BTreeMap<Option<PathBuf>, bool>,
    pub projects: project_meta::Store,
    pub comment_cwd: Option<PathBuf>,
    pub comments: Vec<diff_comments::DiffComment>,
    pub repo_roots: Option<(PathBuf, Vec<PathBuf>)>,
    pub key_bindings: keys::UserKeys,
    pub settings: crate::settings::PanelData,
    pub model_prefs: Option<(u64, Arc<ModelPrefs>)>,
    pub default_permission: Option<hisyocode_core::session::PermissionMode>,
    pub defaults: hisyocode_core::defaults::Defaults,
    pub accounts: BTreeMap<String, Vec<String>>,
    phone_settings_revision: u64,
    shared_settings: Option<SharedSettings>,
}

#[derive(PartialEq)]
struct SharedSettings {
    prefs: hisyocode_core::ui_prefs::UiPrefs,
    plugins: hisyocode_core::sidebar_plugins::SidebarPluginsConfig,
    hermes: hisyocode_core::hermes::Config,
    providers: hisyocode_core::project_providers::ProjectProviders,
}

impl RootView {
    pub(crate) fn initial_list_pending(&self) -> bool {
        self.refresh.revision == 0
            && (self.refresh.owned_watcher.is_some() || self.refresh.owned_start.is_some())
    }

    pub(super) fn trim_history_cache(&self) -> impl FnOnce() -> usize + Send + 'static {
        let histories = self.refresh.owned_watcher.as_ref().map(|watcher| watcher.histories.clone());
        move || histories.map_or(0, |histories| histories.lock().unwrap().trim(4))
    }

    pub(super) fn start_owned_list(&mut self, home: PathBuf, started: std::time::Instant) {
        self.refresh.home = Some(home.clone());
        self.desktop_services = true;
        self.refresh.first_list_paint = Some(started);
        let supervisor = self.live.supervisor_handle();
        match ThreadJob::spawn("owned.start", move || {
            let _span = hisyocode_core::dlog::slow("owned.start");
            Ok(OwnedWatcher::start(home.clone(), supervisor.as_ref().map(|supervisor| supervisor.handle())).map_err(|error| {
                hisyocode_core::dlog::err("app.owned.watch", &error.to_string());
                session_list::load_owned(&home, supervisor.as_ref())
            }))
        }) {
            Ok(job) => self.refresh.owned_start = Some(job),
            Err(error) => self.last_error = Some(error),
        }
    }

    pub(super) fn log_first_list_paint(&mut self, window: &mut Window) {
        if self.refresh.revision > 0 {
            if let Some(started) = self.refresh.first_list_paint.take() {
                let rows = self.list.sessions.len().to_string();
                window.on_next_frame(move |_, _| {
                    hisyocode_core::dlog::kv("app.owned.first-list-paint", &[
                        ("n", &rows),
                        ("ms", &started.elapsed().as_millis().to_string()),
                    ]);
                });
            }
        }
    }

    pub(super) fn poll_owned_list(&mut self, cx: &mut Context<Self>) {
        let _span = ui_diagnostics::span("owned.apply");
        if let Some(result) = self.refresh.owned_start.as_ref().and_then(ThreadJob::poll) {
            self.refresh.owned_start = None;
            match result {
                Ok(Ok(watcher)) => self.refresh.owned_watcher = Some(watcher),
                Ok(Err(list)) => {
                    self.list = list;
                    self.refresh.revision += 1;
                    self.refresh.detail_source_revision += 1;
                    self.last_error = Some("一覧の変更を見張れません".into());
                    self.sync_announce();
                    cx.notify();
                    return;
                }
                Err(error) => {
                    self.last_error = Some(error);
                    cx.notify();
                    return;
                }
            }
        }
        let Some(watcher) = self.refresh.owned_watcher.as_mut() else {
            return;
        };
        let OwnedUpdate { list: next, changed } = match watcher.results.try_recv() {
            Ok(update) => update,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.refresh.owned_watcher = None;
                self.last_error = Some("一覧を読み直せません".into());
                cx.notify();
                return;
            }
        };
        self.apply_owned_list(next, changed, cx);
    }

    pub(super) fn apply_owned_list(&mut self, next: SessionList, changed: BTreeSet<ThreadKey>, cx: &mut Context<Self>) {
        let first = self.refresh.revision == 0;
        let was_empty = self.list.sessions.is_empty();
        let selected = self.selected_key();
        if self.refresh.usage_loaded.as_ref().is_some_and(|(key, _)| changed.contains(key)) {
            self.refresh.usage_loaded = None;
        }
        if self.refresh.replay_usage.as_ref().is_some_and(|(key, _, _)| changed.contains(key)) {
            self.refresh.replay_usage = None;
        }
        if self.refresh.detail_failed.as_ref().is_some_and(|(key, _)| changed.contains(key)) {
            self.refresh.detail_failed = None;
        }
        let selected_summary = |list: &SessionList| {
            let key = selected.as_ref()?;
            let index = list.index_of(key)?;
            Some((list.sessions[index].clone(), list.reconnectable.contains(key)))
        };
        let selected_before = selected_summary(&self.list);
        let unread_revision_before = self.unread.revision;
        let provisional_before = self.provisional_owned.len();
        let fresh_launches_before = self.fresh_launches.len();
        let pending_prompts_before = self.pending_prompts.values().map(Vec::len).sum::<usize>();
        let mut old = std::mem::replace(&mut self.list, next);
        self.list.carry_opened_external(&mut old);
        self.refresh.revision += 1;
        if self.palette.open && self.palette.argument.is_none() {
            self.palette.invalidate_search();
        }
        self.reconcile_owned_list();
        if let Some(key) = &selected {
            if let Some(index) = self.list.index_of(key) {
                self.list.select(index);
                if let Some(detail) = old.take_detail() {
                    if ThreadKey::of(&detail) == *key {
                        self.list.set_detail(detail);
                    }
                }
            }
        }
        let companions_changed = self.open_conversations_changed(&old, &changed);
        cx.background_executor().spawn(async move { drop(old); }).detach();
        let activity = std::mem::take(&mut self.list.unread_activity);
        self.observe_thread_activity(activity, first, cx);
        let notices = std::mem::take(&mut self.list.turn_notices);
        self.sync_turn_announcements(notices);
        self.reconcile_background_prompts();
        self.refresh_find();
        if first {
            self.resume_interrupted_work(cx);
            let lost: Vec<_> = self.list.sessions.iter()
                .filter(|session| acp_lost_turn(session))
                .map(ThreadKey::of)
                .filter(|key| !self.refresh.reconnecting.contains_key(key))
                .collect();
            for key in lost {
                self.reconnect_acp(&key, "startup_interrupted_turn", cx);
            }
        }
        self.recheck_closed_pr_actions();
        self.recheck_finish_archive(cx);
        if first && self.term_base.is_some() {
            self.start_meta_hooks(cx);
        }
        let sidebar_only = !first && !was_empty && !self.list.sessions.is_empty()
            && !companions_changed
            && selected == self.selected_key()
            && selected_before == selected_summary(&self.list)
            && self.unread.revision == unread_revision_before
            && self.provisional_owned.len() == provisional_before
            && self.fresh_launches.len() == fresh_launches_before
            && self.pending_prompts.values().map(Vec::len).sum::<usize>() == pending_prompts_before
            && !self.palette.open && !self.settings.open && !self.usage_page.open
            && !self.new_thread.open && !self.find.open
            && !matches!(self.rendered_right_panel_tab(),
                Some(PanelTab::Artifacts | PanelTab::Subagents | PanelTab::Worker | PanelTab::Projects));
        // A selected history can change without changing its sidebar summary.
        if !sidebar_only || selected.as_ref().is_some_and(|key| changed.contains(key)) {
            self.refresh.detail_source_revision += 1;
        }
        if sidebar_only {
            self.notify_sidebar(cx);
        } else {
            cx.notify();
        }
    }

    fn recheck_closed_pr_actions(&mut self) {
        let deferred: Vec<_> = self.deferred_pr_actions.iter().cloned().collect();
        self.apply_closed_pr_action();
        if !deferred.is_empty() {
            self.auto_settle_threads(Some(&deferred));
        }
    }

    fn can_request_acp_reconnect(&self, key: &ThreadKey) -> bool {
        (self.list.reconnectable.contains(key) || self.ops.hibernated.contains(key))
            && !self.refresh.reconnecting.contains_key(key)
            && !self.thread_send_pending(key)
            && !threads::is_deleted(self.sidebar.store.threads.get(key))
    }

    pub(super) fn can_reconnect_acp(&self, key: &ThreadKey) -> bool {
        self.can_request_acp_reconnect(key)
            && self.list.index_of(key).is_some_and(|index| {
                self.local_thread_state(self.list.sessions.get(index))
                    .is_none_or(|(_, status)| status.is_exited())
            })
    }

    pub(super) fn reconnect_selected_acp(&mut self, cx: &mut Context<Self>) {
        let key = self.selected_key().filter(|_| {
            self.remote_selected.is_none()
                && !self.displaying_hermes()
                && !self.displaying_web_plugin()
        });
        if self.refresh.last_connection_selection == key {
            return;
        }
        self.refresh.last_connection_selection = key.clone();
        // 開いたスレッドの接続が切れていれば、操作を待たずにつなぎ直す。
        if let Some(key) = key {
            self.reconnect_acp(&key, "thread_selected", cx);
        }
    }

    fn reconnect_acp(&mut self, key: &ThreadKey, reason: &'static str, cx: &mut Context<Self>) {
        if !self.can_request_acp_reconnect(key) {
            return;
        }
        let (Some(index), Some(supervisor), Some(home)) = (
            self.list.index_of(key), self.live.supervisor_handle(), self.refresh.home.clone(),
        ) else { return };
        let session = self.list.sessions[index].clone();
        let id = ThreadId(session.id.0.clone());
        // アプリを起動し直しても、スレッドに保存した設定で再開する。
        let permission = self.session_permission(&session);
        let options = self.thread_turn_options(key);
        let job = ThreadJob::spawn_notifying("agent.acp.reconnect", self.refresh.agent_job_wakeup(), move || {
            let started = std::time::Instant::now();
            let provider = ProviderId(session_list::runtime_name(&session.agent).into());
            let result = supervisor.reconnect_owned_if_needed(&home, id.clone(), &session, permission, &options).map_err(|error| error.to_string());
            hisyocode_core::dlog::kv("agent.resume", &[
                ("thread", &id.0), ("provider", &provider.0), ("reason", reason),
                ("result", if result.is_ok() { "connected" } else { "failed" }),
                ("elapsed_ms", &started.elapsed().as_millis().to_string()),
            ]);
            result
        });
        match job {
            Ok(job) => { self.refresh.reconnecting.insert(key.clone(), job); }
            Err(error) if self.selected_key().as_ref() == Some(key) => { self.thread_errors.insert(key.clone(), error); }
            Err(_) => {}
        }
        cx.notify();
    }

    pub(super) fn history_stubs(&self) -> Option<&BTreeMap<usize, TurnStub>> {
        let history = self.refresh.history.as_ref()?;
        (self.displayed_key().as_ref() == Some(&history.key)).then_some(&history.stubs)
    }

    pub(super) fn history_hooks(&self) -> Option<&ArchivedHooks> {
        let (key, hooks) = self.refresh.hooks.as_ref()?;
        (self.displayed_key().as_ref() == Some(key)).then_some(hooks)
    }

    pub(super) fn history_hooks_loading(&self) -> bool {
        self.history_hooks().is_none()
            && self.history_stubs().is_some_and(|stubs| stubs.values().any(|stub| stub.hook_count > 0))
    }

    pub(super) fn history_shell_calls(&self, key: &ThreadKey) -> Option<Arc<[hisyocode_core::subagents::external::Call]>> {
        let history = self.refresh.history.as_ref().filter(|history| &history.key == key)?;
        Some(history.shell_calls.clone())
    }

    pub(super) fn owned_transcript_plan(&self, session: &Session) -> Option<&session_list::TranscriptPlan> {
        let history = self.refresh.history.as_ref()?;
        std::ptr::eq(session, Arc::as_ptr(&history.source)).then_some(&history.plan)
    }

    pub(crate) fn archived_find_hits(&mut self) -> Arc<[hisyocode_core::search::SessionHit]> {
        let Some(history) = &self.refresh.history else { return Arc::default() };
        if !self.find.open || self.list.selected_session().is_none_or(|session| ThreadKey::of(session) != history.key) {
            return Arc::default();
        }
        let query = self.find.query.trim();
        if query.is_empty() {
            return Arc::default();
        }
        if query != history.find_query {
            self.refresh.detail = None;
            return Arc::default();
        }
        history.archived_hits.clone()
    }

    pub(super) fn request_history_window(&mut self, window: Range<usize>, cx: &mut Context<Self>) {
        self.request_history_viewport(window, false, cx);
    }

    pub(super) fn request_tail_history_window(&mut self, window: Range<usize>, cx: &mut Context<Self>) {
        self.request_history_viewport(window, true, cx);
    }

    fn request_history_viewport(&mut self, window: Range<usize>, follow_tail: bool, cx: &mut Context<Self>) {
        let end = self.list.selected_session().map_or(0, |session| session.turns.len());
        if self.refresh.detail_busy {
            return;
        }
        let preserve_tail = follow_tail && self.refresh.window_follows_tail;
        let window = history_viewport_window(window, &self.refresh.window, end, preserve_tail);
        self.refresh.window_follows_tail = follow_tail;
        // Once the viewport settles, reload the same window once more to release the previous one.
        let retain = &self.refresh.retain;
        if self.refresh.window == window
            && (retain.is_empty() || (window.start <= retain.start && retain.end <= window.end))
        {
            return;
        }
        self.refresh.retain = std::mem::replace(&mut self.refresh.window, window);
        self.refresh.detail = None;
        self.refresh.detail_failed = None;
        self.refresh_detail(cx);
    }

    fn release_history(&mut self, cx: &mut Context<Self>) {
        self.refresh.replay_usage = None;
        self.refresh.detail_failed = None;
        if !std::mem::take(&mut self.refresh.history_selected) {
            return;
        }
        self.refresh.history = None;
        self.refresh.hooks = None;
        self.refresh.detail = None;
        self.refresh.window = 0..0;
        self.refresh.retain = 0..0;
        self.refresh.window_follows_tail = false;
        self.list.take_detail();
        self.markdown_cache.borrow_mut().retain_turns(|_| false);
        self.refresh.history_selection_revision += 1;
        let selection_revision = self.refresh.history_selection_revision;
        if let Some(watcher) = &self.refresh.owned_watcher {
            let histories = watcher.histories.clone();
            cx.background_executor().spawn(async move {
                let mut cache = histories.lock().unwrap();
                if cache.selection_revision > selection_revision {
                    return;
                }
                cache.selection_revision = selection_revision;
                if let Some(id) = cache.selected.take() {
                    cache.deselect(&id);
                }
            }).detach();
        }
    }

    /// Prepare a complete history read for a background job.
    pub(super) fn read_owned_history(
        &self, session: &Session,
    ) -> impl FnOnce() -> Session + Send + 'static + use<> {
        let target = self.owned_history_target(session).map(|home| (home.to_owned(), self.live.supervisor_handle()));
        let session = session.clone();
        move || target.and_then(|(home, supervisor)| {
            session_list::load_thread(&home, &session.id.0, supervisor.as_ref())
        }).unwrap_or(session)
    }

    pub(super) fn owned_history_target(&self, session: &Session) -> Option<&Path> {
        let home = self.owned_history_home()?;
        // Membership is tracked in the displayed summaries, including while the watcher is busy.
        let key = ThreadKey::of(session);
        if key.0.starts_with('@') || self.provisional_owned.contains_key(&session.id.0)
            || self.fresh_launches.contains_key(&key) || self.list.index_of(&key).is_none() {
            return None;
        }
        Some(home)
    }

    pub(super) fn owned_history_home(&self) -> Option<&Path> {
        self.refresh.owned_watcher.as_ref()?;
        self.refresh.home.as_deref()
    }

    pub(crate) fn refresh_home(&self) -> PathBuf {
        self.refresh.home.clone().unwrap_or_else(hisyocode_core::sys::home_dir)
    }

    pub(super) fn phone_history(&self) -> Option<hisyocode_server::phone_sidebar::ReadHistory> {
        let histories = self.refresh.owned_watcher.as_ref()?.histories.clone();
        let home = self.refresh.home.clone()?;
        let supervisor = self.live.supervisor_handle();
        Some(Arc::new(move |id, before, limit| {
            let shared = histories.lock().unwrap().shared_replay(id);
            // The process is asked for unread events after the history is released.
            let read = |unread: &[hisyocode_core::agent::ThreadEvent]| {
                let Some(shared) = &shared else {
                    let mut history = History::new(&home, id);
                    history.refresh()?;
                    return Ok((history.snapshot_page_with(unread, before, limit)?, history.seq()));
                };
                let mut replay = shared.lock().unwrap();
                let page = replay.refresh(&home, id)
                    .and_then(|history| Ok::<_, String>((history.snapshot_page_with(unread, before, limit)?, history.seq())));
                release_replay(&histories, id, replay);
                histories.lock().unwrap().trim(OWNED_HISTORY_CACHE);
                page
            };
            let page = read(&[]).and_then(|(page, seq)| {
                let unread = hisyocode_core::event_replay::unread_events(supervisor.as_ref(), id, seq);
                if unread.is_empty() { Ok(page) } else { read(&unread).map(|(page, _)| page) }
            });
            let result = page.map(|(mut session, total, process_started_seq)| {
                hisyocode_core::event_replay::finish_live(supervisor.as_ref(), id, &mut session, process_started_seq);
                (session, total)
            });
            hisyocode_core::dlog::ok_err("phone.history.page", &result);
            result.ok()
        }))
    }

    #[cfg(test)]
    pub(super) fn load_phone_test_home(&mut self, home: PathBuf) {
        let watcher = OwnedWatcher::start(home.clone(), None).unwrap();
        self.list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        self.refresh.home = Some(home);
        self.refresh.owned_watcher = Some(watcher);
    }

    pub(crate) fn refresh_palette_history(&mut self, cx: &mut Context<Self>) {
        if !self.palette.open || self.palette.argument.is_some() {
            return;
        }
        if self.refresh.palette_history.is_some_and(|(generation, revision, unread_revision)|
            generation == self.palette.generation && (revision != self.refresh.revision || unread_revision != self.unread.revision))
        {
            self.palette.invalidate_search();
        }
        let generation = self.palette.generation;
        let revision = self.refresh.revision;
        let unread_revision = self.unread.revision;
        if self.refresh.palette_history == Some((generation, revision, unread_revision)) {
            return;
        }
        self.refresh.palette_history = Some((generation, revision, unread_revision));
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.palette.cancelled = Some(cancelled.clone());
        self.palette.job = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(40)).await;
            let Ok(Some((query, threads_only, sessions, now_ms, store, unread, home, shortcut_focus, lang, remote_threads, project_selected))) = this.update(cx, |root, _| {
                if !root.palette.open || root.palette.generation != generation || root.refresh.revision != revision || root.unread.revision != unread_revision {
                    return None;
                }
                Some((
                    root.palette.query.clone(), root.palette.threads_only, root.list.sessions.clone(),
                    root.sidebar.now_ms, root.sidebar.store.clone(), root.unread.threads().clone(),
                    root.owned_history_home().filter(|_| !root.palette.query.trim().is_empty()).map(Path::to_owned),
                    root.palette.shortcut_focus, root.fill.prefs.language,
                    crate::palette::remote_thread_items(root, &root.palette.query),
                    root.displayed_project().is_some(),
                ))
            }) else { return };
            let archived = home.is_some();
            let worker = cx.background_executor().clone();
            let (items, shortcuts, inputs) = worker.spawn(async move {
                let mut items = crate::palette::collect_with_unread_state(&query, &sessions, now_ms, Some(&store), &unread, lang, |_| None);
                items.extend(remote_threads.iter().cloned());
                items.retain(|item| {
                    (!threads_only || item.thread_key.is_some())
                        && (project_selected || item.command.as_deref() != Some("agentProject.status"))
                });
                let shortcuts = shortcut_focus.map(keys::shortcut_labels);
                (items, shortcuts, (query, sessions, store, unread, home, remote_threads))
            }).await;
            let applied = this.update(cx, |root, cx| {
                if root.refresh.revision == revision && root.palette.apply(generation, items) {
                    root.palette.search_complete = !archived;
                    if let Some(shortcuts) = shortcuts {
                        root.palette_shortcuts = shortcuts;
                        root.palette.shortcut_focus = None;
                    }
                    cx.notify();
                    true
                } else {
                    false
                }
            }).unwrap_or(false);
            if !archived || !applied {
                return;
            }
            let (query, sessions, store, unread, home, remote_threads) = inputs;
            let items = worker.spawn(async move {
                let _span = hisyocode_core::dlog::slow("palette.history");
                let home = home.expect("archived palette search has a home");
                let mut items = crate::palette::collect_with_unread_state(&query, &sessions, now_ms, Some(&store), &unread, lang, |session| {
                    if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                        return None;
                    }
                    session_list::load_thread(&home, &session.id.0, None)
                });
                items.extend(remote_threads);
                items.retain(|item| {
                    (!threads_only || item.thread_key.is_some())
                        && (project_selected || item.command.as_deref() != Some("agentProject.status"))
                });
                items
            }).await;
            let _ = this.update(cx, |root, cx| {
                if root.refresh.revision == revision && root.palette.apply(generation, items) {
                    cx.notify();
                }
            });
        }));
    }

    pub(super) fn local_detail_session(&self) -> Option<&Session> {
        if self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin()
            || self.showing_external_thread()
        {
            return None;
        }
        self.list.selected_session()
    }

    fn awaiting_owned_session(&self, session: &Session, key: &ThreadKey) -> bool {
        self.provisional_owned.contains_key(&session.id.0) || self.fresh_launches.contains_key(key)
    }

    pub(super) fn refresh_detail(&mut self, cx: &mut Context<Self>) {
        if !self.desktop_services {
            return;
        }
        let Some(session) = self.local_detail_session() else {
            self.release_history(cx);
            return;
        };
        let key = ThreadKey::of(session);
        if self.awaiting_owned_session(session, &key) {
            return;
        }
        let revision = self.refresh.detail_source_revision;
        // Show the last window even while another thread's read is in flight.
        if self.list.selected_detail().is_none() {
            if let Some(history) = self.refresh.recent_details.iter().find(|entry| entry.key == key).cloned() {
                self.list.set_detail(history.source.clone());
                self.refresh.history = Some(history);
                self.show_prepared_rows(cx);
                self.refresh.window = 0..0;
                self.refresh.retain = 0..0;
                self.refresh.window_follows_tail = false;
                self.refresh.detail = None;
                self.refresh_find();
            }
        }
        let session = self.list.selected_session().unwrap();
        let need_hooks = matches!(self.panel_tab(), Some(PanelTab::Hooks | PanelTab::Prompts));
        let detail_loaded = self.refresh.detail.as_ref() == Some(&(key.clone(), revision))
            && (!need_hooks || self.refresh.hooks.as_ref().is_some_and(|(loaded, _)| *loaded == key));
        let detail_failed = self.refresh.detail_failed.as_ref() == Some(&(key.clone(), revision));
        if !self.refresh.detail_busy {
            if let Some(watcher) = &self.refresh.owned_watcher {
                if (!detail_loaded || self.list.selected_detail().is_none()) && !detail_failed {
                    let histories = watcher.histories.clone();
                    let thread = session.id.0.clone();
                    let provider = session_list::runtime_name(&session.agent);
                    let is_agy = hisyocode_core::usage_history::is_agy(provider);
                    self.load_owned_detail(histories, thread, key, revision, is_agy, need_hooks, cx);
                }
            } else if !detail_loaded {
                self.refresh.detail = Some((key, revision));
            }
        }
        self.refresh_detail_usage(cx);
    }

    fn load_owned_detail(
        &mut self, histories: Arc<Mutex<OwnedHistories>>, thread: String, key: ThreadKey, revision: u64,
        is_agy: bool, need_hooks: bool, cx: &mut Context<Self>,
    ) {
        self.refresh.detail = None;
        self.refresh.detail_failed = None;
        self.refresh.detail_busy = true;
        self.refresh.history_selected = true;
        self.refresh.history_selection_revision += 1;
        let selection_revision = self.refresh.history_selection_revision;
        let need_replay_usage = !is_agy
            && self.refresh.replay_usage.as_ref().is_none_or(|(loaded, rev, _)| loaded != &key || *rev != revision)
            && self.refresh.usage_loaded.as_ref() != Some(&(key.clone(), revision));
        let home = self.refresh.home.clone().or_else(|| self.term_base.clone())
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let (window, retain) = self.refresh.history.as_ref().filter(|history| history.key == key)
            .map_or((0..0, 0..0), |_| (self.refresh.window.clone(), self.refresh.retain.clone()));
        let window_after = window.clone();
        let supervisor = self.live.supervisor_handle();
        let find_query = if self.find.open { self.find.query.trim().to_owned() } else { String::new() };
        let background_key = key.clone();
        let shown = self.refresh.history.clone().filter(|history| history.key == key);
        cx.spawn(async move |this, cx| {
            let loaded = cx.background_executor().spawn(async move {
                let shared = {
                    let mut cache = histories.lock().unwrap();
                    if cache.selection_revision > selection_revision {
                        return None;
                    }
                    cache.selection_revision = selection_revision;
                    if cache.selected.as_deref() != Some(&thread) {
                        if let Some(id) = cache.selected.replace(thread.clone()) {
                            cache.deselect(&id);
                        }
                    }
                    cache.shared_replay(&thread)?
                };
                let mut replay = shared.lock().unwrap();
                // Windows runs this task inside a WinRT callback that cannot unwind.
                let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let history = replay.refresh(&home, &thread)?;
                    history.set_window_retaining(window, retain)?;
                    let query = hisyocode_core::search::Query::parse(&find_query);
                    let archived_hits = history.search_archived(query).unwrap_or_else(|error| {
                        hisyocode_core::dlog::err("app.owned.find", &error);
                        Vec::new()
                    });
                    let hooks = history.archived_hooks(need_hooks).unwrap_or_else(|error| {
                        hisyocode_core::dlog::err("app.owned.hooks", &error);
                        Default::default()
                    });
                    let (session, stubs, process_started_seq) = history.snapshot_raw();
                    let usage = (need_replay_usage && session.parent.is_none()).then(|| history.thread_usage());
                    Ok::<_, String>((session, stubs, process_started_seq, history.shell_calls(), archived_hits, usage, hooks))
                }));
                if read.is_err() {
                    replay.history = None;
                }
                release_replay(&histories, &thread, replay);
                histories.lock().unwrap().trim(OWNED_HISTORY_CACHE);
                let (mut session, stubs, process_started_seq, shell_calls, archived_hits, usage, hooks) = match read {
                    Ok(Ok(loaded)) => loaded,
                    Ok(Err(error)) => {
                        hisyocode_core::dlog::err("app.owned.window", &error);
                        return None;
                    }
                    Err(_) => {
                        hisyocode_core::dlog::err("app.owned.window", &format!("thread={thread} history read panicked"));
                        return None;
                    }
                };
                hisyocode_core::event_replay::finish_live(supervisor.as_ref(), &thread, &mut session, process_started_seq);
                let (session, _) = session_list::finish_owned_thread(&home, &thread, session);
                let progress = session.turns.last().filter(|turn| turn.status.is_active()).map(TurnProgress::from_turn);
                let plan = session_list::TranscriptPlan::prepare(&session, Some(&stubs));
                let rows = plan.prepare_rows(&session, shown.as_ref().map(|shown| &shown.rows));
                let images = plan.measure_images(&session, &rows, shown.as_ref().map(|shown| &shown.images));
                let session = Arc::new(session);
                let history = WindowedHistory {
                    key: background_key, stubs, plan, rows, images, source: session, progress, find_query,
                    shell_calls: shell_calls.into(), archived_hits: archived_hits.into(),
                };
                Some((history, usage, hooks))
            }).await;
            let _ = this.update(cx, |root, cx| {
                let _span = ui_diagnostics::span("owned.detail.apply");
                root.refresh.detail_busy = false;
                if root.refresh.history_selection_revision == selection_revision
                    && root.selected_key().as_ref() == Some(&key)
                    && root.local_detail_session().is_some()
                {
                    if root.refresh.replay_usage.as_ref().is_some_and(|(loaded, rev, _)| loaded != &key || *rev != revision) {
                        root.refresh.replay_usage = None;
                    }
                    if let Some((history, usage, hooks)) = loaded {
                        root.refresh.detail = Some((key.clone(), revision));
                        root.refresh.detail_failed = None;
                        root.refresh.hooks = need_hooks.then(|| (key.clone(), hooks));
                        if let Some(usage) = usage {
                            root.refresh.replay_usage = Some((key, revision, Arc::new(usage)));
                        }
                        root.refresh.window = window_after;
                        let history = Arc::new(history);
                        root.list.set_detail(history.source.clone());
                        let recent = &mut root.refresh.recent_details;
                        recent.retain(|entry| entry.key != history.key);
                        recent.insert(0, history.clone());
                        recent.truncate(3);
                        root.markdown_cache.get_mut()
                            .retain_turns(|turn| !history.stubs.contains_key(&(turn as usize)));
                        root.refresh.history = Some(history);
                        root.show_prepared_rows(cx);
                        root.refresh_find();
                    } else {
                        root.refresh.detail = None;
                        root.refresh.detail_failed = Some((key.clone(), revision));
                    }
                    root.refresh_suggestions();
                    root.refresh_detail_usage(cx);
                } else {
                    root.refresh_detail(cx);
                }
                cx.notify();
            });
        }).detach();
    }

    /// Hand the loaded window's text and image sizes to the caches that rows draw from.
    fn show_prepared_rows(&mut self, cx: &mut Context<Self>) {
        // A provider switch renumbers the turns it joins.
        let Some(history) = self.refresh.history.as_ref().filter(|_| self.provider_switch_transcript().is_none()) else { return };
        self.markdown_cache.borrow_mut().load(&history.key, &history.rows);
        history.images.remember(cx);
    }

    fn refresh_detail_usage(&mut self, cx: &mut Context<Self>) {
        if !self.desktop_services || self.refresh.usage_busy {
            return;
        }
        let Some(session) = self.local_detail_session() else { return };
        let key = ThreadKey::of(session);
        if self.awaiting_owned_session(session, &key) {
            return;
        }
        let revision = self.refresh.detail_source_revision;
        let has_rates = crate::usage_pricing::rates().is_some();
        let provider = session_list::runtime_name(&session.agent).to_owned();
        let is_agy = hisyocode_core::usage_history::is_agy(&provider);
        if self.refresh.usage_loaded.as_ref() == Some(&(key.clone(), revision))
            && self.refresh.usage_has_rates == has_rates
            && (!is_agy || self.refresh.agy_usage_checked.is_some_and(|checked| checked.elapsed() < Duration::from_secs(10)))
        {
            return;
        }
        let replay_usage = self.refresh.replay_usage.as_ref()
            .filter(|(loaded, rev, _)| loaded == &key && *rev == revision)
            .map(|(_, _, usage)| usage.clone());
        let detail_loaded = self.refresh.detail.as_ref() == Some(&(key.clone(), revision));
        if self.refresh.owned_watcher.is_some() && !is_agy
            && (!detail_loaded || self.list.selected_detail().is_none())
        {
            return;
        }
        let home = self.refresh.home.clone().or_else(|| self.term_base.clone())
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let agy_source = is_agy.then(|| (
            self.usage_page.agy.clone(),
            self.live.session_location(session),
            self.live.thread_info(&session.id.0).and_then(|thread| thread.native_session_id.clone()),
        ));
        // The displayed detail can still belong to the previous source revision.
        let session = if detail_loaded {
            session.clone()
        } else {
            self.list.selected.and_then(|index| self.list.sessions.get(index)).unwrap_or(session).clone()
        };
        let prices = self.refresh.prices.clone();
        let thresholds = self.refresh.thresholds.clone();
        self.refresh.usage_busy = true;
        cx.spawn(async move |this, cx| {
            let (usage, threshold) = cx.background_executor().spawn_labeled(*DETAIL_USAGE_TASK, async move {
                let prefs = hisyocode_core::model_prefs::load_from(&home);
                if let Some((agy, location, id)) = agy_source {
                    let id = id.or_else(|| hisyocode_core::event_replay::native_session_id(&home, &session.id.0));
                    let usage = id.and_then(|id| {
                        let records = agy.lock().unwrap().read(&home, &location, &id);
                        if records.is_empty() {
                            return None;
                        }
                        let rates = crate::usage_pricing::rates();
                        let breakdown = ThreadUsage { records, limits: None }
                            .breakdown(provider.as_str(), None, &prefs, rates.as_deref());
                        Some(Arc::new(breakdown))
                    });
                    return (usage, None);
                }
                // Fork costs exclude the copied prefix. Ordinary sessions use the
                // timestamps and model stamps maintained by the incremental replay.
                let history = if session.parent.is_some() {
                    usage_view::load_thread_usage(&home, &session.id.0).ok()
                        .filter(|(replayed, _, _)| session.usage == replayed.usage)
                        .map(|(_, history, _)| Arc::new(history))
                } else {
                    replay_usage
                };
                let usage = prices.lock().unwrap().get(&session, history, prefs);
                let threshold = (|| {
                    if session.agent != AgentKind::Claude {
                        return None;
                    }
                    let context = session.context.as_ref()?;
                    context.auto_compact_threshold.or_else(|| {
                        let model = session.model.model.as_deref();
                        let max = crate::live::context_window_max(Some(context), model);
                        let key = (session.cwd.clone(), model.unwrap_or_default().to_owned());
                        let window =
                            (*thresholds.lock().unwrap().entry(key).or_insert_with_key(
                                |(cwd, model)| {
                                    hisyocode_core::usage::claude_auto_compact_window(
                                        cwd.as_deref(),
                                        model,
                                    )
                                },
                            ))?;
                        hisyocode_core::usage::claude_threshold(window, max)
                    })
                })();
                (Some(usage), threshold)
            }).await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.usage_busy = false;
                if root.refresh.detail_source_revision == revision && root.selected_key().as_ref() == Some(&key)
                    && root.local_detail_session().is_some()
                {
                    let display = Some(ThreadUsageDisplay {
                        key: key.clone(), breakdown: usage, compact_threshold: threshold,
                    });
                    if root.refresh.usage_display != display {
                        root.refresh.usage_display = display;
                        cx.notify();
                    }
                    root.refresh.usage_loaded = Some((key, revision));
                    root.refresh.usage_has_rates = has_rates;
                    root.refresh.agy_usage_checked = is_agy.then(Instant::now);
                } else {
                    root.refresh_detail_usage(cx);
                }
            });
        }).detach();
    }

    pub(super) fn refresh_remote_usage(&mut self, cx: &mut Context<Self>) {
        if self.refresh.remote_price_busy {
            return;
        }
        let Some((remote, thread)) = self.selected_remote() else {
            return;
        };
        let Some(session) = remote.session_ref(thread) else {
            return;
        };
        let key = remote.key(thread);
        let history = remote.usage_history(thread);
        let prices = self.refresh.remote_prices.clone();
        self.refresh.remote_price_busy = true;
        cx.spawn(async move |this, cx| {
            let usage = cx
                .background_executor()
                .spawn(async move {
                    prices
                        .lock()
                        .unwrap()
                        .get(&session, history, hisyocode_core::model_prefs::load())
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.remote_price_busy = false;
                if root.displayed_key().as_ref() == Some(&key)
                    && root.refresh.remote_usage.as_ref().is_none_or(|(previous_key, previous_usage)|
                        previous_key != &key || previous_usage != &usage)
                {
                    root.refresh.remote_usage = Some((key, usage));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn settings_request(&self) -> Option<crate::settings::PanelRequest> {
        if !self.settings.open {
            return None;
        }
        let page = self.settings.page();
        Some(crate::settings::PanelRequest {
            generation: self.settings.data_generation,
            page,
            cwd: self.settings_project_path(),
            repo_config_cwd: (page == crate::settings::Page::Project).then(|| self.project_repo_config_path()).flatten(),
            action_project: (page == crate::settings::Page::Project).then(|| self.action_project().ok()).flatten(),
            share_url: (page == crate::settings::Page::Connection)
                .then(|| self.settings.phone_url()).flatten(),
            data_revision: if page == crate::settings::Page::Data {
                (0, self.usage_page.data_revision, self.models.revision)
            } else if page == crate::settings::Page::Connection {
                let (phones, pcs) = self.settings.connection_revision();
                (phones, pcs, 0)
            } else {
                (0, 0, 0)
            },
        })
    }

    pub(super) fn sync_settings_data(&mut self, cx: &mut Context<Self>) {
        let panel = self.settings_request();
        let reload_panel = panel.is_some() && self.refresh.frame.settings.request != panel;
        let needs_model_prefs = self.refresh.frame.model_prefs.as_ref().is_none_or(|(generation, _)| {
            *generation != self.settings.data_generation
        });
        if needs_model_prefs && self.composer_menu == Some(ComposerMenu::Model) && !self.refresh.picker_prefs_loading {
            self.refresh.picker_prefs_loading = true;
            let generation = self.settings.data_generation;
            let home = self.refresh.home.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            cx.spawn(async move |this, cx| {
                let prefs = cx.background_executor().spawn(async move {
                    let _span = hisyocode_core::dlog::slow("settings.model_prefs.load");
                    Arc::new(hisyocode_core::model_prefs::load_from(&home))
                }).await;
                let _ = this.update(cx, |root, cx| {
                    root.refresh.picker_prefs_loading = false;
                    if generation == root.settings.data_generation {
                        root.refresh.frame.model_prefs = Some((generation, prefs));
                    }
                    cx.notify();
                });
            }).detach();
        }
        let reload_models = needs_model_prefs && self.project_assignments.is_some();
        if reload_panel || reload_models || self.refresh.frame.default_permission.is_none() && (self.empty_composer() || self.new_thread.open) {
            self.refresh_frame(cx);
        }
    }

    pub(super) fn sync_phone_settings(&mut self, cx: &mut Context<Self>) {
        if self.desktop_services && self.refresh.frame.phone_settings_revision != hisyocode_core::settings_catalog::phone_revision() {
            self.refresh_frame(cx);
        }
    }

    pub(super) fn request_frame_refresh(&mut self) {
        self.refresh.frame_started = None;
    }

    pub(super) fn refresh_frame_periodically(&mut self, active: bool, cx: &mut Context<Self>) {
        let interval = match (active, self.settings.open || self.project_board.is_some()) {
            (true, true) => Duration::from_secs(2),
            (true, false) => Duration::from_secs(30),
            (false, _) => Duration::from_secs(60),
        };
        let now = cx.background_executor().now();
        if self.refresh.frame_started.is_none_or(|started| now - started >= interval)
            || self.refresh.frame.comment_cwd != self.diff_comment_cwd().ok()
            || self.refresh.frame.repo_roots.as_ref().map(|(cwd, _)| cwd) != self.project_repo_config_path().as_ref()
        {
            self.refresh_frame(cx);
        }
    }

    pub(crate) fn refresh_frame(&mut self, cx: &mut Context<Self>) {
        if self.refresh.frame_busy {
            return;
        }
        self.refresh.frame_busy = true;
        self.refresh.frame_started = Some(cx.background_executor().now());
        let home = self
            .refresh
            .home
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let cwd = self.active_cwd();
        let compact_cwd = self.settings_project_path();
        let compact_projects: BTreeSet<_> = self.list.sessions.iter()
            .filter(|session| session.context.is_some())
            .filter_map(|session| {
                let thread = self.live.thread_info(&session.id.0)?;
                (!thread.status.is_exited()).then(|| Self::auto_compact_project(session, thread))
            })
            .collect();
        let title_folders: BTreeSet<_> = self.title_candidates()
            .map(|(session, _)| session.cwd.clone()).collect();
        let comment_cwd = self.diff_comment_cwd().ok();
        let repo_config = self.project_repo_config_path();
        let comment_home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let comments_revision = self.project_git.comments_revision;
        let request = self.settings_request();
        let wants_models = request.is_some() || self.project_assignments.is_some();
        let prefs_generation = self.settings.data_generation;
        let show_accounts = request.as_ref().is_some_and(|request| request.page == crate::settings::Page::Providers);
        let desktop_services = self.desktop_services;
        let usage = request.as_ref().filter(|request| request.page == crate::settings::Page::Data)
            .map(|_| (self.settings_usage_input(), self.models.clone()));
        let qr = request.as_ref().and_then(|request| self.refresh.frame.settings.cached_qr(request));
        let measured = request.as_ref().and_then(|request| self.refresh.frame.settings.cached_measurements(request));
        let prior_links = self.refresh.frame.settings.links.clone();
        let prior_accounts = self.refresh.frame.accounts.clone();
        let project_revision = self.refresh.project_revision;
        let agent_projects_revision = self.agent_projects_revision;
        let memory_request = self.project_memory_request();
        let selection_revision = self.selection_revision;
        let writes = self.state_writer.as_ref().map(StateWriter::file_revision);
        let saved = self.state_writer.as_ref().and_then(StateWriter::after_pending_files);
        cx.spawn(async move |this, cx| {
            let (mut frame, compact_projects, agent_projects, project_memory, deepseek) = cx
                .background_executor()
                .spawn(async move {
                    if let Some(saved) = saved {
                        let _ = saved.recv();
                    }
                    let _span = hisyocode_core::dlog::slow("settings.refresh");
                    let phone_settings_revision = hisyocode_core::settings_catalog::phone_revision();
                    let shared_settings = desktop_services.then(|| SharedSettings {
                        prefs: hisyocode_core::ui_prefs::load(&home),
                        plugins: hisyocode_core::sidebar_plugins::load_config(&home),
                        hermes: hisyocode_core::hermes::Config::load(&home),
                        providers: hisyocode_core::project_providers::ProjectProviders::load(&home),
                    });
                    let mut resolved = settings_layers::resolve_in(&home, cwd.as_deref());
                    let compact_projects: BTreeMap<_, _> = compact_projects.into_iter().map(|project| {
                        let enabled = if project == cwd {
                            resolved.auto_compact.value
                        } else {
                            settings_layers::resolve_in(&home, project.as_deref()).auto_compact.value
                        };
                        (project, enabled)
                    }).collect();
                    if let Some(path) = compact_cwd.as_deref().filter(|path| Some(*path) != cwd.as_deref()) {
                        resolved.auto_compact = settings_layers::resolve_in(&home, Some(path)).auto_compact;
                    }
                    let mut features = extra::get_in(&home);
                    resolved.apply_to(&mut features);
                    let title_enabled = title_folders.into_iter().map(|folder| {
                        let enabled = if folder == cwd {
                            resolved.auto_title.value
                        } else {
                            settings_layers::resolve_in(&home, folder.as_deref()).auto_title.value
                        };
                        (folder, enabled)
                    }).collect();
                    let projects = project_meta::load(&home);
                    let comments = comment_cwd
                        .as_deref()
                        .map(|cwd| diff_comments::list(&comment_home, cwd))
                        .unwrap_or_default();
                    let defaults = hisyocode_core::defaults::load(&home);
                    let accounts = if show_accounts {
                        hisyocode_core::settings_catalog::PROVIDERS.into_iter()
                            .filter(|id| hisyocode_core::account_profiles::supported(id))
                            .map(|id| {
                                let names = hisyocode_core::account_profiles::names(&home, id).unwrap_or_else(|error| {
                                    hisyocode_core::dlog::err("settings.accounts", &error);
                                    prior_accounts.get(id).cloned().unwrap_or_default()
                                });
                                (id.to_owned(), names)
                            }).collect()
                    } else { BTreeMap::new() };
                    let default_permission = defaults.permission_mode();
                    let model_prefs = wants_models.then(|| {
                        let _span = hisyocode_core::dlog::slow("settings.model_prefs.load");
                        (prefs_generation, Arc::new(hisyocode_core::model_prefs::load_from(&home)))
                    });
                    let deepseek = request.is_some().then(|| crate::settings::Settings::load_deepseek_config(&home));
                    let settings = request.zip(model_prefs.as_ref()).map_or_else(Default::default, |(request, (_, prefs))| {
                        let summary = usage.map_or_else(String::new, |(input, models)| {
                            let _span = hisyocode_core::dlog::slow("settings.usage");
                            input.load(&models)
                        });
                        crate::settings::PanelData::load(&home, request, prefs.clone(), summary, qr, measured, prior_links)
                    });
                    let project_memory = memory_request.map(|(project, revision)| {
                        let memory = hisyocode_core::agent_projects::memory::load(&home, &project);
                        (project, revision, memory)
                    });
                    (FrameData {
                        features,
                        resolved: Some(resolved),
                        title_enabled,
                        projects,
                        comment_cwd,
                        comments,
                        repo_roots: repo_config.map(|cwd| {
                            let roots = hisyocode_core::project_repos::configured_roots(&cwd);
                            (cwd, roots)
                        }),
                        key_bindings: keys::load(&home),
                        settings,
                        model_prefs,
                        default_permission: Some(default_permission),
                        defaults,
                        accounts,
                        phone_settings_revision,
                        shared_settings,
                    }, compact_projects, projects::Projects::load(&home), project_memory, deepseek)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.frame_busy = false;
                if root.state_writer.as_ref().map(StateWriter::file_revision) != writes {
                    return;
                }
                root.auto_compact_background(&compact_projects, frame.features.auto_compact_threshold, cx);
                if root.selection_revision != selection_revision {
                    return;
                }
                if root.refresh.project_revision != project_revision {
                    frame.projects = std::mem::take(&mut root.refresh.frame.projects);
                }
                if root.project_git.comments_revision != comments_revision
                    || root.diff_comment_cwd().ok() != frame.comment_cwd
                {
                    frame.comment_cwd = root.refresh.frame.comment_cwd.clone();
                    frame.comments = std::mem::take(&mut root.refresh.frame.comments);
                }
                let current = root.settings_request();
                let same_view = match (&frame.settings.request, &current) {
                    (Some(loaded), Some(current)) => loaded.same_view(current),
                    (loaded, current) => loaded == current,
                };
                if !same_view {
                    frame.settings = std::mem::take(&mut root.refresh.frame.settings);
                }
                let mut shared_changed = false;
                if let Some(shared) = frame.shared_settings.take() {
                    shared_changed = root.plugins.config != shared.plugins || root.providers != shared.providers;
                    if root.refresh.frame.phone_settings_revision != frame.phone_settings_revision {
                        let old_awake = root.fill.prefs.keep_awake;
                        let old_sound = root.fill.prefs.notify_sound.clone();
                        let old_motion = root.fill.prefs.reduced_motion;
                        let old_language = root.fill.prefs.language;
                        let old_detail = root.fill.prefs.transcript_detail;
                        let old_closed_pr = root.fill.prefs.closed_pr_action;
                        let old_finish_archive = root.fill.prefs.finish_archive;
                        let fonts_changed = root.fill.prefs.body_font != shared.prefs.body_font
                            || root.fill.prefs.code_font != shared.prefs.code_font;
                        shared_changed |= hisyocode_core::settings_catalog::sync_mcp_ui_prefs(
                            &mut root.fill.prefs, &shared.prefs,
                        );
                        if old_language != root.fill.prefs.language {
                            root.refresh_language(cx);
                        }
                        if old_finish_archive != root.fill.prefs.finish_archive {
                            root.finish_archive.clear();
                            root.settings.finish_archive_key.clear();
                        }
                        if old_closed_pr != root.fill.prefs.closed_pr_action {
                            root.apply_closed_pr_action();
                        }
                        root.fill.sync_screen_reader_setting();
                        if old_detail != root.fill.prefs.transcript_detail {
                            root.reset_transcript_expansions();
                        }
                        if old_sound != root.fill.prefs.notify_sound {
                            hisyocode_core::notify::set_sound(&root.fill.prefs.notify_sound);
                        }
                        if old_awake != root.fill.prefs.keep_awake {
                            root.sync_keep_awake();
                        }
                        if old_motion != root.fill.prefs.reduced_motion {
                            let system = cx.try_global::<crate::theme::MotionPreference>()
                                .is_some_and(|preference| preference.system);
                            cx.set_global(crate::theme::MotionPreference {
                                system, setting: root.fill.prefs.reduced_motion,
                            });
                        }
                        if fonts_changed {
                            crate::theme::remeasure_text_rows(&root.detail_list, 1.);
                        }
                    } else {
                        shared_changed |= root.fill.prefs.show_working != shared.prefs.show_working;
                        root.fill.prefs.show_working = shared.prefs.show_working;
                    }
                    root.apply_shared_plugin_config(shared.plugins);
                    shared_changed |= root.reload_hermes(shared.hermes);
                    root.providers = shared.providers;
                }
                let agent_projects_changed = agent_projects_revision == root.agent_projects_revision
                    && agent_projects.as_ref().is_ok_and(|loaded| loaded != root.agent_projects.as_ref());
                if agent_projects_revision == root.agent_projects_revision {
                    match agent_projects {
                        Ok(_) if !agent_projects_changed => {}
                        loaded => root.apply_agent_projects(loaded),
                    }
                }
                let previous = &root.refresh.frame;
                if prefs_generation != root.settings.data_generation {
                    frame.default_permission = previous.default_permission.clone();
                }
                if frame.model_prefs.as_ref().is_none_or(|(generation, prefs)| {
                    *generation != root.settings.data_generation
                        || previous.model_prefs.as_ref().is_some_and(|(old, value)| old == generation && value == prefs)
                }) {
                    frame.model_prefs = previous.model_prefs.clone();
                }
                let deepseek_changed = prefs_generation == root.settings.data_generation
                    && deepseek.is_some_and(|(config, key_status)| {
                        let changed = root.settings.deepseek_config != config
                            || root.settings.deepseek_key_status != key_status;
                        root.settings.deepseek_config = config;
                        root.settings.deepseek_key_status = key_status;
                        changed
                    });
                let changed = agent_projects_changed || shared_changed || *previous != frame;
                let memory_changed = project_memory.is_some_and(|(project, revision, loaded)| {
                    root.apply_project_memory(&project, revision, loaded)
                });
                root.refresh.frame = frame;
                let features = &root.refresh.frame.features;
                root.sidebar.auto_settle_enabled = features.auto_settle;
                root.sidebar.auto_archive = hisyocode_core::threads::AutoArchivePolicy {
                    enabled: features.auto_archive,
                    idle_hours: features.auto_archive_hours,
                };
                if features.auto_archive {
                    root.sidebar.sync_clock();
                    root.auto_archive_threads();
                }
                if changed {
                    root.refresh_suggestions();
                }
                if changed || memory_changed || deepseek_changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_live(&mut self, cx: &mut Context<Self>) {
        if self.refresh.live_busy {
            return;
        }
        self.refresh.live_busy = true;
        let poll = self.live.begin_poll();
        let ids = self.provisional_owned.keys().cloned().collect::<Vec<_>>();
        let client = self.live.client();
        cx.spawn(async move |this, cx| {
            let (snapshot, windows) = cx.background_executor().spawn(async move {
                let snapshot = poll.fetch();
                let windows = ids.into_iter().filter_map(|id| {
                    let window = client.events_since(&ThreadId(id.clone()), 0).ok()?;
                    Some((id, window))
                }).collect();
                (snapshot, windows)
            }).await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.live_busy = false;
                let before = root.live.pending.clone();
                let usage = root.live.usage.clone();
                let threads = root.live.threads.clone();
                let providers = root.live.providers.clone();
                if !root.live.finish_poll(snapshot) {
                    return;
                }
                if let Some(index) = root.refresh.live_select.as_ref().and_then(|id| {
                    root.live.threads.iter().position(|thread| &thread.thread_id == id)
                }) {
                    root.live.select_thread(index);
                    root.refresh.live_select = None;
                }
                if let Some(session) = root.list.selected_session().filter(|_| root.live.selected_thread.is_none()) {
                    root.live.selected_thread = root.live.threads.iter()
                        .position(|thread| thread.thread_id.0 == session.id.0);
                }
                let provisional = root.apply_provisional_events(&windows);
                let status_changed = root.live.pending != before || root.live.threads != threads;
                if status_changed {
                    if !root.deferred_pr_actions.is_empty() {
                        root.recheck_closed_pr_actions();
                    }
                    if root.finish_archive.has_waiting() {
                        root.recheck_finish_archive(cx);
                    }
                }
                let plan_changed = root.apply_resolved_exit_plans();
                if root.sync_announce() || status_changed || root.live.usage != usage || root.live.providers != providers || provisional || plan_changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_schedule_background(&mut self, cx: &mut Context<Self>) {
        if self.refresh.schedule_loading || self.initial_list_pending() {
            return;
        }
        self.refresh.schedule_loading = true;
        let selected = self.action_project().ok();
        let home = self.schedule_home();
        cx.spawn(async move |this, cx| {
            let selected_project = selected.clone();
            let loaded = cx.background_executor().spawn(async move {
                let paths = hisyocode_core::schedule::registered_projects(&home);
                let projects = paths.as_ref().into_iter().flatten()
                    .filter_map(|entry| ProjectDirectory::new(&entry.cwd, entry.location.clone()).ok())
                    .filter(|project| project_actions::config_root(project).is_ok_and(|path| path.is_dir()))
                    .fold(selected_project.into_iter().collect::<Vec<_>>(), |mut projects, project| {
                        if !projects.contains(&project) { projects.push(project); }
                        projects
                    });
                (paths.err(), projects.into_iter().map(|project| {
                    let result = schedule_ui::ScheduleProject::load_automatic(project.clone(), &home, crate::sidebar::now_ms());
                    (project, result)
                }).collect::<Vec<_>>())
            }).await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.schedule_loading = false;
                if let Some(error) = loaded.0 {
                    root.last_error = Some(error);
                    cx.notify();
                }
                for (project, result) in loaded.1 {
                    let loaded = match result {
                        Ok(loaded) => loaded,
                        Err(error) => {
                            if root.apply_schedule(project, Err(error)) { cx.notify(); }
                            continue;
                        }
                    };
                    let now = crate::sidebar::now_ms();
                    root.observe_schedule(&loaded, now);
                    if root.refresh.schedule_running.iter().any(|job| !job.manual && job.project == project) {
                        continue;
                    }
                    let batch = root.schedule_attempt(
                        loaded, now, selected.as_ref() == Some(&project), None,
                    );
                    if batch.has_work() {
                        if let Err(error) = root.launch_schedule_job(project.clone(), batch, false) {
                            if root.apply_schedule(project, Err(error)) { cx.notify(); }
                        }
                    }
                }
            });
        }).detach();
    }

    pub(super) fn launch_schedule_job(
        &mut self, project: ProjectDirectory, batch: schedule_ui::ScheduleAttempt, manual: bool,
    ) -> Result<(), String> {
        let job = ThreadJob::spawn("schedule.run", move || batch.run())?;
        self.refresh.schedule_running.push(ScheduleJob { project, manual, job });
        Ok(())
    }

    pub(super) fn poll_schedule_jobs(&mut self, cx: &mut Context<Self>) {
        for active in std::mem::take(&mut self.refresh.schedule_running) {
            if let Some(result) = active.job.poll() {
                if active.manual {
                    self.apply_manual_schedule(active.project, result);
                    cx.notify();
                } else if self.apply_schedule(active.project, result) {
                    cx.notify();
                }
            } else {
                self.refresh.schedule_running.push(active);
            }
        }
    }

    pub(super) fn refresh_pr_watches(&mut self, ticks: u64, cx: &mut Context<Self>) {
        let home = self.schedule_home();
        for (key, current) in &mut self.pr_watches {
            if ticks < current.next_tick || current.polling {
                continue;
            }
            current.polling = true;
            current.next_tick = ticks.wrapping_add(120);
            let generation = current.generation;
            let mut watch = current.watch.clone();
            let mut pending = std::mem::take(&mut current.undelivered);
            let key = key.clone();
            let notify = self.refresh.frame.features.notify;
            let home = home.clone();
            cx.spawn(async move |this, cx| {
                let (watch, closed, notice, os_enabled, events) = cx.background_executor().spawn(async move {
                    use hisyocode_core::notify::Kind;
                    use hisyocode_core::pr_watch::WatchEvent;
                    let _span = hisyocode_core::dlog::slow("gh.pr.watch.poll");
                    let number = watch.number;
                    let status = hisyocode_core::pr_open::status(&watch.cwd, Some(number));
                    let closed = status.as_ref().ok().and_then(|status| {
                        use hisyocode_core::prlink::PrState;
                        let state = match status.state.as_str() {
                            "CLOSED" => PrState::Closed,
                            "MERGED" => PrState::Merged,
                            _ => return None,
                        };
                        Some((status.url.clone(), state))
                    });
                    let change = status.as_ref().ok().filter(|_| closed.is_none())
                        .and_then(|status| watch.step(status));
                    let events = change.as_ref().zip(status.as_ref().ok()).map_or_else(Vec::new, |(change, status)| {
                        hisyocode_core::automation::pr_events(status, change, crate::sidebar::now_ms())
                    });
                    let notice = change.map(|event| match event {
                        WatchEvent::ChecksDone { passed, failed, .. } if failed.is_empty() => (
                            Kind::Completed,
                            format!("PR #{number}: チェック完了（通過 {passed}）"),
                        ),
                        WatchEvent::ChecksDone { failed, .. } => (
                            Kind::Failed,
                            format!("PR #{number}: チェック失敗 {}", failed.join(", ")),
                        ),
                        WatchEvent::ReviewChanged(value) => (
                            Kind::Other,
                            format!(
                                "PR #{number}: レビュー {}",
                                if value.is_empty() { "更新" } else { &value },
                            ),
                        ),
                    });
                    let os_enabled = notice.is_some() && notify && hisyocode_core::notify::os_enabled();
                    (watch, closed, notice, os_enabled, events)
                }).await;
                let accepted = this.update(cx, |root, _| {
                    root.pr_watches.get(&key).is_some_and(|current| current.generation == generation)
                }).unwrap_or(false);
                if !accepted {
                    return;
                }
                pending.extend(events);
                if !pending.is_empty() {
                    let cwd = key.0.clone();
                    pending = cx.background_executor().spawn(async move {
                        let store = hisyocode_core::automation::Store::new(&home);
                        deliver_pr_events(&store, &cwd, pending)
                    }).await;
                }
                let notice = this.update(cx, |root, cx| {
                    let Some(current) = root.pr_watches.get_mut(&key)
                        .filter(|current| current.generation == generation) else { return None; };
                    current.undelivered = pending;
                    let closed = closed.filter(|_| current.undelivered.is_empty());
                    let finished = closed.is_some();
                    root.finish_pr_watch(&key, generation, watch, closed);
                    if finished {
                        cx.notify();
                        return None;
                    }
                    let (kind, text) = notice?;
                    root.fill.note(text.clone());
                    cx.notify();
                    (root.refresh.frame.features.notify && os_enabled).then_some((kind, text))
                });
                if let Ok(Some((kind, text))) = notice {
                    cx.background_executor()
                        .spawn(async move {
                            use hisyocode_core::notify::{self, OsSink};
                            notify::post(true, &mut OsSink, kind, &text);
                        })
                        .detach();
                }
            })
            .detach();
        }
    }

    fn finish_pr_watch(
        &mut self,
        key: &(PathBuf, u64),
        generation: u64,
        watch: hisyocode_core::pr_watch::PrWatch,
        closed: Option<(String, hisyocode_core::prlink::PrState)>,
    ) -> bool {
        let Some(current) = self.pr_watches.get_mut(key).filter(|current| current.generation == generation) else {
            return false;
        };
        if let Some((url, state)) = closed {
            self.pr_watches.remove(key);
            use hisyocode_core::prlink::LinkKind;
            let updates: Vec<_> = self.sidebar.store.threads.iter().filter_map(|(key, meta)| {
                let mut link = meta.links.iter().find(|link| link.kind == LinkKind::Pr && link.url == url && link.state != state)?.clone();
                link.state = state;
                Some((key.clone(), link))
            }).collect();
            let affected: Vec<_> = updates.iter().map(|(key, _)| key.clone()).collect();
            let edits = updates.into_iter().map(|(key, link)| {
                self.sidebar.store.link(key, link, self.sidebar.now_ms)
            }).collect();
            self.sidebar.persist_undos(edits, Vec::new());
            self.apply_closed_pr_action();
            self.auto_settle_threads(Some(&affected));
        } else {
            current.polling = false;
            current.watch = watch;
        }
        true
    }

    pub(super) fn refresh_git_background(&mut self, cx: &mut Context<Self>) {
        let cwd = self
            .list
            .selected_session()
            .and_then(|session| session.cwd.clone());
        if cwd != self.git_status_cwd {
            self.git_status = None;
        }
        let Some(cwd) = cwd else {
            return;
        };
        if self.refresh.git_busy
            || (self.git_status_cwd.as_ref() == Some(&cwd)
                && self.git_status.is_some()
                && self.sidebar.now_ms.saturating_sub(self.git_status_at) < 5_000)
        {
            return;
        }
        self.refresh.git_busy = true;
        cx.spawn(async move |this, cx| {
            let (cwd, status) = cx
                .background_executor()
                .spawn(async move {
                    let status = git_status(&cwd);
                    (cwd, status)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.git_busy = false;
                if root.accept_git_status(cwd, status) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 選んでいる会話の作業フォルダの状態を入れ、変わったときだけ true を返す。
    pub(super) fn accept_git_status(&mut self, cwd: PathBuf, status: GitStatusView) -> bool {
        if self.list.selected_session().and_then(|session| session.cwd.as_ref()) != Some(&cwd) {
            return false;
        }
        let changed = self.git_status_cwd.as_ref() != Some(&cwd) || self.git_status.as_ref() != Some(&status);
        self.git_status_cwd = Some(cwd);
        self.git_status = Some(status);
        self.git_status_at = self.sidebar.now_ms;
        changed
    }
}

pub(super) fn git_status(cwd: &Path) -> GitStatusView {
    let ctx = hisyocode_core::checkpoint::git_context(cwd);
    GitStatusView {
        branch: ctx.as_ref().and_then(|ctx| ctx.branch.clone()),
        worktree: ctx.and_then(|ctx| ctx.worktree),
        changes: hisyocode_core::checkpoint::working_changes(cwd),
        ahead_behind: hisyocode_core::checkpoint::ahead_behind(cwd),
    }
}

impl RefreshState {
    pub(super) fn update_project(&mut self, meta: project_meta::ProjectMeta) {
        let projects = &mut self.frame.projects.projects;
        if let Some(row) = projects.iter_mut().find(|row| row.path == meta.path) {
            *row = meta;
        } else {
            projects.push(meta);
        }
        self.project_revision += 1;
    }

    pub(super) fn progress_for(&self, key: &ThreadKey) -> Option<&TurnProgress> {
        self.history.as_ref().filter(|history| &history.key == key)?.progress.as_ref()
    }

    pub fn usage_for(&self, key: &ThreadKey) -> Option<&Arc<ThreadBreakdown>> {
        self.usage_display.as_ref().filter(|usage| &usage.key == key)?.breakdown.as_ref()
    }

    pub fn compact_threshold_for(&self, key: &ThreadKey) -> Option<u64> {
        self.usage_display.as_ref().filter(|usage| &usage.key == key)?.compact_threshold
    }
}

#[derive(Default)]
struct QueueWrites {
    startup_holds: Vec<ThreadKey>,
    deliveries: Vec<(QueueItem, bool)>,
}

impl QueueWrites {
    fn update<T>(
        &mut self, home: &Path, apply: impl FnOnce(&mut QueueStore) -> Result<T, &'static str>,
    ) -> Result<(QueueStore, T), &'static str> {
        let result = QueueStore::update(home, |queue| {
            for key in &self.startup_holds {
                queue.hold(key);
            }
            for (item, sent) in &self.deliveries {
                queue.finish_delivery(item.clone(), *sent);
            }
            apply(queue)
        })?;
        self.startup_holds.clear();
        self.deliveries.clear();
        Ok(result)
    }
}

enum QueueSave {
    Sync(Box<dyn FnOnce(&Path, &mut QueueWrites) + Send>),
    Async {
        generation: u64,
        apply: Box<dyn FnOnce(&mut QueueStore) -> Result<(), &'static str> + Send>,
        wakeup: Option<Arc<super::terminal_worker::Wakeup>>,
    },
    FinishDelivery {
        generation: u64,
        item: QueueItem,
        sent: bool,
        wakeup: Option<Arc<super::terminal_worker::Wakeup>>,
    },
}

enum StateSave {
    Preferences {
        prefs: Box<hisyocode_core::ui_prefs::UiPrefs>,
        settings_revision: u64,
        saved: Option<mpsc::Sender<Result<(), String>>>,
    },
    SidebarDimensions(u32, bool),
    File(&'static str, Box<dyn FnOnce() -> Result<(), String> + Send>),
    Barrier(mpsc::Sender<()>),
}

pub(super) struct StateWriter {
    sender: Option<mpsc::Sender<StateSave>>,
    queue_sender: Option<mpsc::Sender<QueueSave>>,
    queue_updates: mpsc::Receiver<(u64, QueueStore)>,
    queue_generation: std::cell::Cell<u64>,
    errors: mpsc::Receiver<String>,
    worker: Option<std::thread::JoinHandle<()>>,
    queue_worker: Option<std::thread::JoinHandle<()>>,
    queue_loaded: bool,
    file_revision: std::cell::Cell<u64>,
}

impl StateWriter {
    fn file_revision(&self) -> u64 {
        self.file_revision.get()
    }

    fn after_pending_files(&self) -> Option<mpsc::Receiver<()>> {
        let (finished, ready) = mpsc::channel();
        self.sender.as_ref()?.send(StateSave::Barrier(finished)).ok()?;
        Some(ready)
    }

    pub(super) fn can_write_queue(&self) -> bool {
        self.queue_loaded && self.queue_sender.is_some()
    }

    fn next_queue_generation(&self) -> u64 {
        let next = self.queue_generation.get().wrapping_add(1);
        self.queue_generation.set(next);
        next
    }

    pub(super) fn update_queue<T: Send + 'static>(
        &self,
        apply: impl FnOnce(&mut QueueStore) -> Result<T, &'static str> + Send + 'static,
    ) -> Result<(QueueStore, T), &'static str> {
        let sender = self.queue_sender.as_ref().filter(|_| self.queue_loaded).ok_or("キューを保存できません")?;
        let _ = self.next_queue_generation();
        let (saved, result) = mpsc::channel();
        sender.send(QueueSave::Sync(Box::new(move |home, writes| {
            let _ = saved.send(writes.update(home, apply));
        }))).map_err(|_| "キューを保存できません")?;
        result.recv().map_err(|_| "キューを保存できません")?
    }

    pub(super) fn persist_queue_async(
        &self,
        apply: impl FnOnce(&mut QueueStore) -> Result<(), &'static str> + Send + 'static,
        wakeup: Option<Arc<super::terminal_worker::Wakeup>>,
    ) -> Result<(), &'static str> {
        let sender = self.queue_sender.as_ref().filter(|_| self.queue_loaded).ok_or("キューを保存できません")?;
        let generation = self.next_queue_generation();
        sender.send(QueueSave::Async { generation, apply: Box::new(apply), wakeup })
            .map_err(|_| "キューを保存できません")
    }

    pub(super) fn finish_queue_delivery_async(
        &self,
        item: QueueItem,
        sent: bool,
        wakeup: Option<Arc<super::terminal_worker::Wakeup>>,
    ) -> Result<(), &'static str> {
        let sender = self.queue_sender.as_ref().filter(|_| self.queue_loaded).ok_or("キューを保存できません")?;
        let generation = self.next_queue_generation();
        sender.send(QueueSave::FinishDelivery { generation, item, sent, wakeup })
            .map_err(|_| "キューを保存できません")
    }

    pub(super) fn finish_queue_delivery(&self, item: QueueItem, sent: bool) -> Result<QueueStore, &'static str> {
        let sender = self.queue_sender.as_ref().filter(|_| self.queue_loaded).ok_or("キューを保存できません")?;
        let _ = self.next_queue_generation();
        let (saved, result) = mpsc::channel();
        sender.send(QueueSave::Sync(Box::new(move |home, writes| {
            writes.deliveries.push((item, sent));
            let _ = saved.send(writes.update(home, |_| Ok(())).map(|(queue, ())| queue));
        }))).map_err(|_| "キューを保存できません")?;
        result.recv().map_err(|_| "キューを保存できません")?
    }
}

impl Drop for StateWriter {
    fn drop(&mut self) {
        self.queue_sender.take();
        self.sender.take();
        if let Some(worker) = self.queue_worker.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl RootView {
    pub(super) fn enqueue_scheduled_queue(
        &mut self,
        key: ThreadKey,
        prompt: String,
        at_ms: u64,
        options: hisyocode_core::queue::ScheduledPrompt,
    ) -> Result<(), String> {
        let map_err = |err: &'static str| {
            if err == "queue file" {
                "キューを保存できません".to_string()
            } else {
                err.to_string()
            }
        };
        if let Some(writer) = &self.state_writer {
            let (queue, ()) = writer
                .update_queue(move |queue| queue.enqueue_scheduled(key, &prompt, at_ms, options).map(|_| ()))
                .map_err(map_err)?;
            self.queue = queue;
            return Ok(());
        }
        if !self.desktop_services {
            let (queue, ()) = QueueStore::update(&self.schedule_home(), |queue| {
                queue.enqueue_scheduled(key, &prompt, at_ms, options).map(|_| ())
            })
            .map_err(map_err)?;
            self.queue = queue;
            return Ok(());
        }
        Err("キューを保存できません".into())
    }

    #[cfg(test)]
    pub(crate) fn start_state_writer(&mut self, home: PathBuf) {
        let queue = QueueStore::load(&home);
        self.start_loaded_state_writer(home, queue);
    }

    pub(super) fn start_loaded_state_writer(&mut self, home: PathBuf, queue: Result<QueueStore, &'static str>) {
        let mut queue_writes = QueueWrites::default();
        let queue_loaded = match queue {
            Ok(mut queue) => {
                queue_writes.startup_holds.extend(queue.threads.iter()
                    .filter(|(_, thread)| !thread.held && !thread.items.is_empty())
                    .map(|(key, _)| key.clone()));
                queue.hold_all();
                self.queue = queue;
                true
            }
            Err(error) => {
                hisyocode_core::dlog::err("queue.load", error);
                self.last_error = Some("キューを読めません".into());
                false
            }
        };
        let (sender, snapshots) = mpsc::channel();
        let (queue_sender, queue_snapshots) = mpsc::channel();
        let (queue_updates_tx, queue_updates) = mpsc::channel();
        let (errors, received_errors) = mpsc::channel();
        let queue_home = home.clone();
        let queue_errors = errors.clone();
        let queue_worker = std::thread::spawn(move || {
            while let Ok(save) = queue_snapshots.recv() {
                match save {
                    QueueSave::Sync(apply) => {
                        let _timer = hisyocode_core::dlog::slow("queue.update");
                        apply(&queue_home, &mut queue_writes);
                    }
                    QueueSave::Async { generation, apply, wakeup } => {
                        let _timer = hisyocode_core::dlog::slow("queue.update");
                        match queue_writes.update(&queue_home, apply) {
                            Ok((queue, ())) => { let _ = queue_updates_tx.send((generation, queue)); }
                            Err(error) => {
                                hisyocode_core::dlog::err("queue.update", error);
                                if error == "queue file" {
                                    let _ = queue_errors.send("キューを保存できません".into());
                                }
                            }
                        }
                        if let Some(wakeup) = wakeup { wakeup.signal(false); }
                    }
                    QueueSave::FinishDelivery { generation, item, sent, wakeup } => {
                        let _timer = hisyocode_core::dlog::slow("queue.delivery.save");
                        // Retain the delivery if saving fails so the next write still applies it.
                        queue_writes.deliveries.push((item, sent));
                        match queue_writes.update(&queue_home, |_| Ok(())) {
                            Ok((queue, ())) => { let _ = queue_updates_tx.send((generation, queue)); }
                            Err(error) => hisyocode_core::dlog::err("queue.delivery.save", error),
                        }
                        if let Some(wakeup) = wakeup { wakeup.signal(false); }
                    }
                }
            }
        });
        let worker = std::thread::spawn(move || {
            while let Ok(save) = snapshots.recv() {
                match save {
                    StateSave::Preferences { prefs, saved, settings_revision } => {
                        let result = hisyocode_core::settings_catalog::update(|| {
                            let mut prefs = *prefs;
                            let stored = hisyocode_core::ui_prefs::load(&home);
                            if settings_revision != hisyocode_core::settings_catalog::phone_revision() {
                                hisyocode_core::settings_catalog::sync_mcp_ui_prefs(&mut prefs, &stored);
                            } else {
                                prefs.show_working = stored.show_working;
                            }
                            hisyocode_core::ui_prefs::save(&home, &prefs)
                        });
                        if let Some(saved) = saved {
                            let _ = saved.send(result);
                        } else if let Err(error) = result {
                            let _ = errors.send(error);
                        }
                    }
                    StateSave::SidebarDimensions(width, collapsed) => {
                        let _span = hisyocode_core::dlog::slow("preferences.sidebar.save");
                        if let Err(error) = hisyocode_core::sidebar_layout::save_dimensions(&home, width, collapsed) {
                            let _ = errors.send(error);
                        }
                    }
                    StateSave::File(name, save) => {
                        let _span = hisyocode_core::dlog::slow(name);
                        if let Err(error) = save() {
                            hisyocode_core::dlog::err(name, &error);
                            let _ = errors.send(error);
                        }
                    }
                    StateSave::Barrier(ready) => { let _ = ready.send(()); }
                }
            }
        });
        self.state_writer = Some(StateWriter {
            sender: Some(sender),
            queue_sender: Some(queue_sender),
            queue_updates,
            queue_generation: Default::default(),
            errors: received_errors,
            worker: Some(worker),
            queue_worker: Some(queue_worker),
            queue_loaded,
            file_revision: Default::default(),
        });
    }

    pub(crate) fn save_state_file(&self, name: &'static str, save: impl FnOnce() -> Result<(), String> + Send + 'static) -> Result<(), String> {
        if let Some(writer) = self.state_writer.as_ref() {
            let sender = writer.sender.as_ref().ok_or("設定を保存できません")?;
            sender.send(StateSave::File(name, Box::new(save))).map_err(|_| "設定を保存できません")?;
            writer.file_revision.set(writer.file_revision() + 1);
            Ok(())
        } else {
            save()
        }
    }

    pub(super) fn save_unread_preferences(
        &self, save: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if let Some(writer) = self.state_writer.as_ref().and_then(|writer| writer.sender.as_ref()) {
            writer.send(StateSave::File("unread.save", Box::new(save)))
                .map_err(|_| "未読を保存できません".into())
        } else {
            save()
        }
    }

    pub(super) fn save_sidebar_layout(&self) -> Result<(), String> {
        let layout = &self.fill.sidebar;
        if let Some(sender) = self.state_writer.as_ref().and_then(|writer| writer.sender.as_ref()) {
            sender.send(StateSave::SidebarDimensions(layout.width, layout.collapsed))
                .map_err(|_| "サイドバーを保存できません".into())
        } else {
            let base = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            hisyocode_core::sidebar_layout::save_dimensions(&base, layout.width, layout.collapsed)
        }
    }

    pub(crate) fn save_ui_preferences(&self) -> Result<(), String> {
        self.save_ui_preferences_inner(false)
    }

    pub(crate) fn save_ui_preferences_before_launch(&self) -> Result<(), String> {
        self.save_ui_preferences_inner(true)
    }

    fn save_ui_preferences_inner(&self, wait: bool) -> Result<(), String> {
        let _span = ui_diagnostics::span("preferences.save");
        if let Some(sender) = self.state_writer.as_ref().and_then(|writer| writer.sender.as_ref()) {
            let (saved, result) = mpsc::channel();
            sender.send(StateSave::Preferences {
                prefs: Box::new(self.fill.prefs.clone()),
                saved: wait.then_some(saved),
                settings_revision: self.refresh.frame.phone_settings_revision,
            }).map_err(|_| "設定を保存できません".to_string())?;
            if wait {
                return result.recv().map_err(|_| "設定を保存できません".to_string())?;
            }
            Ok(())
        } else {
            hisyocode_core::ui_prefs::save(&self.refresh_home(), &self.fill.prefs)
        }
    }

    pub(super) fn poll_state_save(&mut self, cx: &mut Context<Self>) {
        let (error, queue_update) = match self.state_writer.as_ref() {
            Some(writer) => {
                let error = writer.errors.try_iter().last();
                let queue_update = writer.queue_updates.try_iter().last()
                    .filter(|(generation, _)| *generation == writer.queue_generation.get())
                    .map(|(_, queue)| queue);
                (error, queue_update)
            }
            None => (None, None),
        };
        let mut changed = false;
        if let Some(error) = error {
            self.last_error = Some(error);
            changed = true;
        }
        if let Some(queue) = queue_update {
            if self.queue != queue {
                self.queue = queue;
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    pub(super) fn start_desktop_services(&mut self, live: LivePanel, cx: &mut Context<Self>) {
        self.live = live;
        self.start_limit_refresh();
        self.start_storage_maintenance(cx);
        let client = self.live.client();
        let supervisor = client.supervisor_handle();
        cx.spawn(async move |this, cx| {
            let locations = cx
                .background_executor()
                .spawn(async move {
                    if let Err(error) = hisyocode_core::pi::seed() {
                        hisyocode_core::dlog::err("secretary.seed", &error);
                    }
                    if let Some(supervisor) = supervisor {
                        if let Err(error) = hisyocode_core::worker::start_secretary_queue(supervisor) {
                            hisyocode_core::dlog::err("secretary.queue.start", &error.to_string());
                        }
                    }
                    client.locations()
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                match locations {
                    Ok(locations) => {
                        root.live.locations = locations;
                        if root.settings.open && root.settings.page() == crate::settings::Page::Providers {
                            root.extend_provider_status(cx);
                        }
                    }
                    Err(error) => root.live.last_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_storage_maintenance(&self, cx: &mut Context<Self>) {
        let home = hisyocode_core::sys::home_dir();
        cx.spawn(async move |this, cx| loop {
            let state = this.update(cx, |root, _| {
                (root.fill.prefs.storage_auto_cleanup, root.fill.prefs.storage_cleanup_at)
            });
            let Ok((enabled, last)) = state else { break };
            let now = hisyocode_core::storage::now_ms();
            if enabled && hisyocode_core::storage::cleanup_due(last, now) {
                let target_home = home.clone();
                let _ = cx.background_executor().spawn(async move {
                    if let Err(err) = hisyocode_core::storage::cleanup_local(&target_home, now) {
                        hisyocode_core::dlog::err("storage.cleanup", &err);
                    }
                }).await;
                if this.update(cx, |root, _| {
                    root.fill.prefs.storage_cleanup_at = Some(now);
                    root.save_ui_preferences()
                }).is_err() { break; }
            }
            cx.background_executor().timer(Duration::from_secs(60 * 60)).await;
        }).detach();
    }

    pub(super) fn request_thread_title(&mut self, key: &ThreadKey) -> Result<(), String> {
        let session = self.list.index_of(key).and_then(|index| self.list.sessions.get(index))
            .ok_or_else(|| "スレッドが見つかりません".to_owned())?;
        if !titles::supported(&session.agent) {
            return Err("このプロバイダーではタイトルを生成できません".into());
        }
        if self.sidebar.store.threads.get(key).is_some_and(|meta| meta.title.is_some()) {
            return Err("手動で付けたタイトルがあります".into());
        }
        if session.title_from_provider {
            return Err("プロバイダーでタイトルが付いています".into());
        }
        if self.list.title_inputs.get(key).is_none_or(|input| !input.available()) {
            return Err("会話がまだありません".into());
        }
        if self.refresh.title_job.as_ref().is_some_and(|job| &job.key == key && job.explicit) {
            return Ok(());
        }
        self.refresh.title_requests.insert(key.clone());
        Ok(())
    }

    /// 最初の返答が済んだスレッドを一度ずつ、仮のブランチ名の付け直しに回す。タイトルの設定には依存しない。
    fn drive_branch_renames(&mut self, cx: &mut Context<Self>) {
        if self.refresh.branch_renaming {
            return;
        }
        let key = self.list.sessions.iter().map(ThreadKey::of).find(|key| {
            !self.refresh.branch_checked.contains(key)
                && self.list.title_inputs.get(key).is_some_and(|input| input.available() && input.stage() == titles::Stage::Refined)
                && self.list.index_of(key).and_then(|index| self.list.sessions.get(index))
                    .and_then(|session| session.cwd.as_deref())
                    .is_some_and(hisyocode_core::agent::delegate::is_child_worktree_path)
        });
        let Some(key) = key else { return };
        self.refresh.branch_checked.insert(key.clone());
        self.start_branch_rename(&key, cx);
    }

    /// 最初の依頼から付けた仮のブランチ名を、作業内容に合わせた名前へ付け直す。
    fn start_branch_rename(&mut self, key: &ThreadKey, cx: &mut Context<Self>) {
        let Some(home) = self.term_base.clone() else { return };
        let Some(session) = self.list.index_of(key).and_then(|index| self.list.sessions.get(index)) else { return };
        let Some(input) = self.list.title_inputs.get(key).cloned() else { return };
        let Some(cwd) = session.cwd.clone().filter(|cwd| hisyocode_core::agent::delegate::is_child_worktree_path(cwd)) else { return };
        self.refresh.branch_renaming = true;
        let location = session.location.clone().unwrap_or_default();
        let agent = session.agent.clone();
        let native_id = session.id.0.clone();
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move {
                let project = hisyocode_core::terminal::ProjectDirectory::new(&cwd, location.clone())?;
                let Some(branch) = hisyocode_core::agent::delegate::child_worktree_status(&project)?
                    .and_then(|status| status.branch) else { return Ok(None) };
                if hisyocode_core::project_git::is_published(&project, &branch)
                    || !hisyocode_core::generate::is_provisional_branch(&home, &branch, input.first_request()) {
                    return Ok(None);
                }
                let account = hisyocode_core::event_replay::load_meta(&home, &native_id)
                    .and_then(|meta| meta.account_profile);
                let slug = titles::TitleCli.generate_branch(
                    &home, &agent, &location, account.as_deref(), &input,
                    &hisyocode_core::generate::branch_instructions(&home),
                ).map_err(str::to_owned)?;
                let name = format!("{}{slug}", hisyocode_core::generate::branch_prefix(&home));
                if name == branch {
                    return Ok(None);
                }
                hisyocode_core::project_git::rename_branch(&project, &branch, &name).map(Some)
            }).await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.branch_renaming = false;
                match result {
                    Ok(Some(_)) => {
                        root.project_git.dirty = true;
                        cx.notify();
                    }
                    Ok(None) => {}
                    Err(error) => hisyocode_core::dlog::err("thread.branch.rename", &error),
                }
            });
        }).detach();
    }

    fn title_candidates(&self) -> impl Iterator<Item = (&Session, ThreadKey)> {
        self.list.sessions.iter().filter(|session| !session.title_from_provider).filter_map(|session| {
            let key = ThreadKey::of(session);
            let input = self.list.title_inputs.get(&key)?;
            titles::next_stage(session, input, self.sidebar.store.threads.get(&key))?;
            Some((session, key))
        })
    }

    pub(super) fn drive_thread_titles(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        self.refresh.title_retry.retain(|_, until| now < *until);
        self.drive_branch_renames(cx);
        if let Some(job) = &self.refresh.title_job {
            let Some(result) = job.job.poll() else { return };
            let job = self.refresh.title_job.take().expect("polled title job");
            match result {
                Ok(title) => {
                    let undo = self.sidebar.store.finish_title(job.key, title, job.explicit, self.sidebar.now_ms);
                    self.sidebar.persist_title_change(undo);
                    self.palette.invalidate_search();
                    cx.notify();
                }
                Err(error) => {
                    // Failed threads stay eligible, so every failure needs a pause.
                    let retry = match error.as_str() {
                        "timeout" => Duration::from_secs(60),
                        "spawn" | "location" => Duration::from_secs(5 * 60),
                        "cli_exit" | "account" => Duration::from_secs(10 * 60),
                        _ => Duration::from_secs(2 * 60),
                    };
                    self.refresh.title_retry.insert(job.provider_location, now + retry);
                    if job.explicit {
                        self.last_error = Some("タイトルを生成できませんでした".into());
                        cx.notify();
                    }
                }
            }
        }

        let Some(home) = self.term_base.clone() else { return };
        let explicit_key = self.refresh.title_requests.pop_first();
        let key = explicit_key.clone().or_else(|| {
            let selected = self.selected_key();
            self.title_candidates()
                .filter(|(session, _)| self.refresh.frame.title_enabled.get(&session.cwd) == Some(&true)
                    && (self.refresh.title_retry.is_empty()
                        || !self.refresh.title_retry.contains_key(&title_provider_location(session))))
                .max_by_key(|(session, key)| (selected.as_ref() == Some(key), session.updated_at))
                .map(|(_, key)| key)
        });
        let Some(key) = key else { return };
        let Some(session) = self.list.index_of(&key).and_then(|index| self.list.sessions.get(index)) else { return };
        let Some(input) = self.list.title_inputs.get(&key).cloned() else { return };
        let explicit = explicit_key.is_some();
        let meta = self.sidebar.store.threads.get(&key);
        if explicit && (session.title_from_provider || meta.is_some_and(|meta| meta.title.is_some()) || threads::is_deleted(meta)) {
            return;
        }
        let stage = (!explicit).then(|| titles::next_stage(session, &input, meta)).flatten();
        let provider_location = title_provider_location(session);
        let agent = session.agent.clone();
        let location = session.location.clone().unwrap_or_default();
        if let Some(stage) = stage {
            let undo = self.sidebar.store.begin_title(key.clone(), stage, self.sidebar.now_ms);
            self.sidebar.persist_title_change(undo);
        }
        let id = key.0.clone();
        let native_id = session.id.0.clone();
        match ThreadJob::spawn("thread.title", move || {
            let started = std::time::Instant::now();
            let instructions = titles::load_instructions(&home);
            // Use the account the thread runs on, not whatever login the CLI defaults to.
            let account = hisyocode_core::event_replay::load_meta(&home, &native_id)
                .and_then(|meta| meta.account_profile);
            let result = titles::TitleCli.generate(&home, &agent, &location, account.as_deref(), &input, &instructions);
            hisyocode_core::dlog::kv("thread.title.generate", &[
                ("thread", &id),
                ("provider", session_list::runtime_name(&agent)),
                ("explicit", if explicit { "true" } else { "false" }),
                ("outcome", result.as_ref().map_or_else(|error| *error, |_| "ok")),
                ("ms", &started.elapsed().as_millis().to_string()),
            ]);
            result.map_err(str::to_owned)
        }) {
            Ok(job) => self.refresh.title_job = Some(TitleJob { key, explicit, provider_location, job }),
            Err(error) => hisyocode_core::dlog::err("thread.title.spawn", &error),
        }
    }

    fn start_meta_hooks(&mut self, cx: &mut Context<Self>) {
        let Some(home) = self.term_base.clone() else {
            return;
        };
        let before = self.sidebar.store.clone();
        let now = self.sidebar.now_ms;
        let sessions: Vec<_> = self.list.sessions.iter().filter_map(|session| {
            let key = ThreadKey::of(session);
            self.is_thread_anchor(&key).then(|| (key, self.active_switch_session(session).clone()))
        }).collect();
        let cwd = self.active_cwd();
        let supervisor = self.live.supervisor_handle();
        cx.spawn(async move |this, cx| {
            let (before, after, features) = cx
                .background_executor()
                .spawn(async move {
                    let features = settings_layers::resolve_in(&home, cwd.as_deref());
                    let mut after = before.clone();
                    hisyocode_core::prlink::refresh(
                        sessions.iter().map(|(key, session)| (key.clone(), session)),
                        &mut after,
                        features.auto_pr_link.value,
                        now,
                        &hisyocode_core::prlink::SystemGh,
                    );
                    if let Some(supervisor) = &supervisor {
                        if let Err(error) = supervisor.prune_events(&home, now, hisyocode_core::events::Retention::default()) {
                            hisyocode_core::dlog::err("events.prune", &error);
                        }
                    }
                    let mut resolved = hisyocode_core::extra::get_in(&home);
                    features.apply_to(&mut resolved);
                    (before, after, resolved)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.apply_pr_link_refresh(&before, after);
                root.sidebar.auto_settle_enabled = features.auto_settle;
                root.apply_closed_pr_action();
                root.auto_settle_threads(None);
                root.sidebar.auto_archive = hisyocode_core::threads::AutoArchivePolicy {
                    enabled: features.auto_archive,
                    idle_hours: features.auto_archive_hours,
                };
                root.auto_archive_threads();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn schedule_switched_pr_refresh(&mut self, anchor: &ThreadKey, active: &ThreadKey) {
        let Some(home) = self.term_base.clone() else { return };
        let Some(session) = self.sidebar_session(active).cloned() else { return };
        let anchor = anchor.clone();
        let mut before = threads::MetaStore::default();
        if let Some(meta) = self.sidebar.store.threads.get(&anchor) {
            before.threads.insert(anchor.clone(), meta.clone());
        }
        let now = self.sidebar.now_ms;
        self.local_jobs.push(("provider_switch.pr_link", Box::new(move || {
            let features = settings_layers::resolve_in(&home, session.cwd.as_deref());
            let mut after = before.clone();
            hisyocode_core::prlink::refresh(
                [(anchor.clone(), &session)], &mut after, features.auto_pr_link.value,
                now, &hisyocode_core::prlink::SystemGh,
            );
            Ok(Box::new(move |root| {
                root.apply_pr_link_refresh(&before, after);
                root.apply_closed_pr_action();
                root.auto_settle_threads(Some(&[anchor]));
                Ok(())
            }))
        })));
    }

    pub(super) fn auto_settle_threads(&mut self, only: Option<&[ThreadKey]>) {
        let due = self.sidebar.due_for_settle(&self.list.sessions, |session| {
            let key = ThreadKey::of(session);
            only.is_some_and(|keys| !keys.contains(&key))
                || self.auto_placement_blocked(session)
                || (self.fill.prefs.closed_pr_action == hisyocode_core::ui_prefs::ClosedPrAction::Archive
                    && self.sidebar.store.threads.get(&key).is_some_and(|meta| threads::closed_pr_pending_after(meta, session.updated_at)))
        });
        self.apply_auto_placement(&due, false, false, false);
    }

    fn apply_pr_link_refresh(&mut self, before: &threads::MetaStore, after: threads::MetaStore) {
        let default = threads::ThreadMeta::default();
        let mut edits = Vec::new();
        let keys = before.threads.keys().chain(after.threads.keys().filter(|key| !before.threads.contains_key(*key)));
        for key in keys {
            let original = before.threads.get(key).unwrap_or(&default);
            let refreshed = after.threads.get(key).unwrap_or(&default);
            if original.links == refreshed.links {
                continue;
            }
            let current = self.sidebar.store.threads.get(key).cloned().unwrap_or_default();
            for old_link in &original.links {
                if refreshed.links.iter().any(|link| link.kind == old_link.kind && link.url == old_link.url) {
                    continue;
                }
                if current.links.contains(old_link) {
                    edits.push(self.sidebar.store.unlink(key.clone(), &old_link.url, self.sidebar.now_ms));
                }
            }
            for new_link in &refreshed.links {
                let old_link = original.links.iter().find(|link| link.kind == new_link.kind && link.url == new_link.url);
                if old_link == Some(new_link) {
                    continue;
                }
                let current_link = self.sidebar.store.threads.get(key)
                    .and_then(|meta| meta.links.iter().find(|link| link.url == new_link.url));
                if current_link == old_link && !current.unlinked.contains(&new_link.url) {
                    edits.push(self.sidebar.store.link(key.clone(), new_link.clone(), self.sidebar.now_ms));
                }
            }
        }
        self.sidebar.persist_undos(edits, Vec::new());
    }

    pub(super) fn open_pending_folder(&mut self, cx: &mut Context<Self>) {
        if self.pending_open.is_none() {
            return;
        }
        if self.pending_open_frames < 16 {
            self.pending_open_frames += 1;
            return;
        }
        let Some(path) = self.pending_open.take() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let folder = cx
                .background_executor()
                .spawn(async move {
                    let folder = if path.is_file() {
                        path.parent().unwrap_or(&path)
                    } else {
                        &path
                    };
                    folder.exists().then(|| folder.display().to_string())
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if let Some(cwd) = folder {
                    if root.open_fresh_local_folder(cwd).is_ok() {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn auto_compact_background(
        &mut self, projects: &BTreeMap<Option<PathBuf>, bool>, threshold: u8, cx: &mut Context<Self>,
    ) {
        let Some(supervisor) = self.live.supervisor_handle() else { return };
        let threshold = extra::clamp_compact_threshold(threshold);
        let targets = self.auto_compact_targets(projects, threshold);
        if targets.is_empty() {
            return;
        }
        self.auto_compacted
            .extend(targets.iter().map(|(id, _)| id.0.clone()));
        cx.spawn(async move |this, cx| {
            let results = cx
                .background_executor()
                .spawn(async move {
                    targets
                        .into_iter()
                        .map(|(id, percent)| (supervisor.compact_automatically(&id, percent, threshold), id))
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                for (result, id) in results {
                    if matches!(result, Ok(true)) {
                        root.did_auto_compact();
                    } else {
                        root.auto_compacted.remove(&id.0);
                        if let Err(error) = result {
                            hisyocode_core::dlog::err("thread.auto_compact", &format!("thread={} {error}", id.0));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn thread_send_pending(&self, key: &ThreadKey) -> bool {
        self.sending_threads.contains_key(key)
            || self.refresh.queue_sending.contains_key(key)
            || self.queued_local_sends.contains_key(key)
    }

    pub(super) fn poll_thread_send(&mut self, key: &ThreadKey) -> Option<bool> {
        if let Some(send) = self.sending_threads.get(key) {
            let result = send.job.poll()?;
            let accepted = result.is_ok();
            let send = self.sending_threads.remove(key).unwrap();
            self.finish_composer_send(key.clone(), send, result);
            self.start_next_queued_local_send(key);
            return Some(accepted);
        }
        let result = self.refresh.queue_sending.get(key)?.job.poll()?;
        let succeeded = result.is_ok();
        let send = self.refresh.queue_sending.remove(key).unwrap();
        if !matches!(result, Ok(QueueDelivery::Sent(_) | QueueDelivery::Steered)) {
            self.remove_pending_prompt(key, send.pending);
        }
        self.finish_queue_delivery(send.item, result);
        self.start_next_queued_local_send(key);
        Some(succeeded)
    }

    pub(super) fn poll_agent_jobs(&mut self) -> bool {
        let jobs_finished = self.collect_agent_jobs();
        let controls = self.thread_controls.len();
        let controls_finished = self.finish_thread_controls() || self.thread_controls.len() != controls;
        let changed = jobs_finished || controls_finished;
        if changed {
            self.drive_background_queue();
        }
        changed
    }

    // The receiver reports completion even if a worker panics before sending a result.
    fn collect_agent_jobs(&mut self) -> bool {
        self.recent_sent_prompts.retain(|_, sent| sent.at.elapsed() < super::DUPLICATE_QUEUE_WINDOW);
        let mut keys = self.sending_threads.keys().cloned().collect::<Vec<_>>();
        keys.extend(self.refresh.queue_sending.keys().cloned());
        let mut changed = false;
        for key in keys {
            changed |= self.poll_thread_send(&key).is_some();
        }

        let selected = self.selected_key();
        let hibernated = &mut self.ops.hibernated;
        self.refresh.reconnecting.retain(|key, job| {
            let Some(result) = job.poll() else { return true };
            match result {
                Ok(_) => { hibernated.remove(key); }
                Err(error) if selected.as_ref() == Some(key) => { self.thread_errors.insert(key.clone(), error); }
                Err(_) => {}
            }
            changed = true;
            false
        });
        self.start_project_runner_after_resume();

        changed
    }

    fn update_auto_resumes(&mut self, now_ms: u64) -> bool {
        let mut changed = false;
        let mut scheduled = Vec::new();
        for session in &self.list.sessions {
            let Some(completed_at_ms) = session_list::usage_limit_completed_at(session)
                .filter(|&completed_at_ms| completed_at_ms >= self.started_at_ms)
            else { continue };
            let key = ThreadKey::of(session);
            if threads::is_deleted(self.sidebar.store.threads.get(&key))
                || self.queue.auto_resume.get(&key).is_some_and(|entry| entry.completed_at_ms == completed_at_ms)
                || self.auto_resume_finished.contains(&(key.clone(), completed_at_ms))
            {
                continue;
            }
            let reset_at_ms = self.local_thread_limit(session).and_then(|limit| {
                limit.snapshot.windows.iter()
                    .filter(|window| window.used_percent >= 100.0)
                    .filter_map(|window| window.resets_at_ms)
                    .filter(|&reset| reset > completed_at_ms)
                    .max()
            });
            let message_reset_at_ms = session.turns.last()
                .and_then(|turn| turn.items.iter().rev().find_map(|item| match item {
                    TurnItem::Error { class: ErrorClass::UsageLimit, message } => Some(message),
                    _ => None,
                }))
                .and_then(|message| hisyocode_core::limit_actions::reset_from_message(message))
                .filter(|&reset| reset > completed_at_ms);
            let (reset_at_ms, estimated) = match reset_at_ms.or(message_reset_at_ms) {
                Some(reset_at_ms) => (reset_at_ms, false),
                None if now_ms < completed_at_ms.saturating_add(60_000) => continue,
                None => (completed_at_ms.saturating_add(29 * 60_000), true),
            };
            hisyocode_core::dlog::kv("queue.auto_resume", &[
                ("thread", &key.0), ("completed_at_ms", &completed_at_ms.to_string()),
                ("reset_at_ms", &reset_at_ms.to_string()),
                ("estimated", if estimated { "true" } else { "false" }), ("result", "scheduled"),
            ]);
            scheduled.push((key, AutoResume { completed_at_ms, reset_at_ms, cancelled: false, estimated }));
        }
        if !scheduled.is_empty() {
            changed = self.update_queue(move |queue| {
                queue.auto_resume.extend(scheduled.clone());
                Ok(())
            }).is_ok();
        }

        let due: Vec<_> = self.queue.auto_resume.iter()
            .filter(|(key, entry)| {
                now_ms >= entry.resume_at_ms()
                    // A successful later turn proves that the old limit reservation
                    // no longer describes this thread. Retire it before dispatching
                    // the queue, even when its recorded reset is still in the future.
                    || self.list.index_of(key).and_then(|index| self.list.sessions[index].turns.last())
                        .is_some_and(|turn| turn.status == TurnStatus::Completed
                            && turn.completed_at.is_some_and(|at| at > entry.completed_at_ms))
            })
            .map(|(key, entry)| (key.clone(), *entry))
            .collect();
        for (key, entry) in due {
            let session = self.list.index_of(&key).map(|index| &self.list.sessions[index]);
            let disposition = if entry.cancelled {
                Some("expired_cancelled")
            } else if session.is_none() && self.desktop_services && self.refresh.revision == 0 {
                continue;
            } else if session.and_then(session_list::usage_limit_completed_at) != Some(entry.completed_at_ms)
                || threads::is_deleted(self.sidebar.store.threads.get(&key))
            {
                Some("turn_changed")
            } else if self.thread_send_pending(&key) || self.recent_sent_prompts.contains_key(&key)
                || self.local_thread_state(session).is_some_and(|(_, status)| queue_thread_busy(status))
            {
                // 手動送信の結果が一覧のターンに反映されるまで待つ。
                continue;
            } else {
                None
            };
            if self.state_writer.as_ref().is_some_and(|writer| !writer.can_write_queue()) {
                continue;
            }
            let queue_key = key.clone();
            let mut created_item = None;
            let mut resumed = false;
            let (id, result) = if let Some(disposition) = disposition {
                (None, disposition)
            } else {
                let existing = self.queue.threads.get(&queue_key).and_then(|thread| thread.items.first().cloned());
                let (id, result) = if let Some(head) = existing {
                    (head.id, "queued_prompt")
                } else {
                    let Ok(item) = self.queue.enqueue(queue_key.clone(), "続き", now_ms) else { continue };
                    let id = item.id.clone();
                    created_item = Some(item);
                    (id, "queued_continue")
                };
                self.queue.resume(&queue_key);
                resumed = true;
                (Some(id), result)
            };
            self.queue.auto_resume.remove(&queue_key);
            if let Some(writer) = &self.state_writer {
                let persist_key = queue_key;
                if let Err(error) = writer.persist_queue_async(move |queue| {
                    if let Some(item) = created_item {
                        queue.insert_item(item)?;
                    }
                    if resumed {
                        queue.resume(&persist_key);
                    }
                    if queue.auto_resume.get(&persist_key)
                        .is_some_and(|current| current.completed_at_ms == entry.completed_at_ms)
                    {
                        queue.auto_resume.remove(&persist_key);
                    }
                    Ok(())
                }, self.refresh.agent_job_wakeup()) {
                    hisyocode_core::dlog::err("queue.update", error);
                }
            }
            if let Some(id) = id {
                self.auto_resume_queue_head.insert(key.clone(), id);
            }
            hisyocode_core::dlog::kv("queue.auto_resume", &[
                ("thread", &key.0), ("completed_at_ms", &entry.completed_at_ms.to_string()), ("result", result),
            ]);
            self.auto_resume_finished.insert((key, entry.completed_at_ms));
            changed = true;
        }
        changed
    }

    pub(super) fn finish_auto_resume_after_fallback(&mut self, key: &ThreadKey, completed_at_ms: u64) {
        if self.queue.auto_resume.get(key)
            .is_some_and(|entry| entry.completed_at_ms == completed_at_ms)
        {
            self.queue.auto_resume.remove(key);
        }
        self.auto_resume_finished.insert((key.clone(), completed_at_ms));
        if let Some(writer) = &self.state_writer {
            let key = key.clone();
            if let Err(error) = writer.persist_queue_async(move |queue| {
                if queue.auto_resume.get(&key)
                    .is_some_and(|entry| entry.completed_at_ms == completed_at_ms)
                {
                    queue.auto_resume.remove(&key);
                }
                Ok(())
            }, self.refresh.agent_job_wakeup()) {
                hisyocode_core::dlog::err("queue.update", error);
            }
        }
        hisyocode_core::dlog::kv("queue.auto_resume", &[
            ("thread", &key.0), ("completed_at_ms", &completed_at_ms.to_string()), ("result", "switched"),
        ]);
    }

    pub(super) fn flush_queue_background(&mut self, cx: &mut Context<Self>) {
        // A poll that finished a job already drove the queue.
        if self.poll_agent_jobs() || self.drive_background_queue() {
            cx.notify();
        }
    }

    fn drive_background_queue(&mut self) -> bool {
        let _span = ui_diagnostics::span("queue.flush");
        let mut changed = self.update_auto_resumes(self.sidebar.now_ms);
        self.refresh.queue_flush_skips.retain(|key, (id, _)| {
            self.queue.threads.get(key).and_then(|queue| queue.items.first())
                .is_some_and(|item| &item.id == id)
        });
        if self.queue.threads.is_empty() {
            return changed;
        }
        let selected = self.queue_key();
        let mut keys = selected.iter().cloned().collect::<Vec<_>>();
        keys.extend(self.queue.threads.keys().filter(|key| Some(*key) != selected.as_ref()).cloned());
        for key in keys {
            if !matches!(self.try_start_queue_send(&key), Ok(false)) {
                changed = true;
            }
        }
        changed
    }

    #[cfg(test)]
    pub(super) fn queue_skip_reason(&self, key: &ThreadKey) -> Option<&'static str> {
        self.refresh.queue_flush_skips.get(key).map(|(_, reason)| *reason)
    }

    fn queue_target(&self, item: &QueueItem) -> Result<(QueueTarget, Option<LocalSendTarget>), &'static str> {
        let key = &item.thread;
        if self.queue.auto_resume.get(key).is_some_and(|entry| self.sidebar.now_ms < entry.resume_at_ms())
            && self.queue_send_now_item.get(key) != Some(&item.id)
        {
            return Err("usage_limit");
        }
        if self.project_git.switching {
            return Err("branch_switch");
        }
        if self.refresh.reconnecting.contains_key(key) {
            return Err("reconnecting");
        }
        if self.fresh_launch_waiting(key) {
            return Err("starting");
        }
        if threads::is_deleted(self.sidebar.store.threads.get(key)) {
            return Err("deleted");
        }
        if item.scheduled.is_some()
            && (!self.local_thread_accepts_send(key) || !self.local_thread_accepts_send(self.active_switch_key(key)))
        {
            return Err("external");
        }
        if self.thread_send_pending(key) {
            return Err("send_in_flight");
        }
        let index = self.list.index_of(key).ok_or("session_missing")?;
        let session = &self.list.sessions[index];
        let live = self.local_thread_state(Some(session));
        let id = live.as_ref().map_or(session.id.0.as_str(), |(id, _)| id.0.as_str());
        if self.thread_controls.keys().any(|(thread, _)| thread == id) {
            return Err("thread_control");
        }
        let selected = self.queue_key().as_ref() == Some(key);
        if let Some(pending) = self.pending_provider_switch_for(key)
            .filter(|_| item.scheduled.is_some() || parse_slash(&item.text).is_none())
        {
            let active = self.active_switch_session(session);
            let busy = live.as_ref().map_or_else(
                || !active.pending_approvals.is_empty()
                    || matches!(session_list::last_turn_status(active), TurnStatus::Running | TurnStatus::WaitingApproval),
                |(_, status)| matches!(status, SessionStatus::Running | SessionStatus::WaitingApproval),
            );
            if busy {
                return Err("switch_waiting_for_idle");
            }
            let target = self.provider_switch_target(session, pending).map_err(|_| "switch_target_unavailable")?;
            return Ok((QueueTarget::Idle(None), Some(target)));
        }
        let target = match live {
            Some((_, status)) if queue_thread_busy(status) && item.scheduled.is_some() => return Err("scheduled_waiting_for_idle"),
            Some((id, status)) if queue_thread_busy(status) => QueueTarget::Running(id),
            Some((id, SessionStatus::Idle)) => QueueTarget::Idle(Some(id)),
            None if selected && self.is_selected_busy() => return Err("history_busy"),
            None | Some((_, SessionStatus::Exited { .. })) if item.scheduled.is_some()
                || self.auto_resume_queue_head.get(key) == Some(&item.id) => {
                let active = self.active_switch_session(session);
                if item.scheduled.is_some() && ThreadKey::of(active) != *self.active_switch_key(key) {
                    return Err("session_missing");
                }
                if schedule_ui::schedule_session_busy(active) {
                    return Err("history_busy");
                }
                QueueTarget::SavedAutoResume(index)
            }
            _ if !selected => return Err("disconnected_unselected"),
            _ => QueueTarget::Idle(None),
        };
        Ok((target, None))
    }

    pub(super) fn try_start_queue_send(&mut self, key: &ThreadKey) -> Result<bool, String> {
        if self.refresh.queue_sending.contains_key(key) {
            return Ok(false);
        }
        let Some(item) = self.next_queued_prompt(key, ThreadState::Idle) else {
            self.refresh.queue_flush_skips.remove(key);
            return Ok(false);
        };
        let target = self.live.supervisor_handle().ok_or("supervisor_missing")
            .and_then(|supervisor| self.queue_target(&item).map(|target| (supervisor, target)));
        let (supervisor, (target, switch_target)) = match target {
            Ok(target) => {
                self.refresh.queue_flush_skips.remove(key);
                target
            }
            Err(reason) => {
                let state = (item.id, reason);
                if self.refresh.queue_flush_skips.get(key) != Some(&state) {
                    hisyocode_core::dlog::kv("queue.flush", &[
                        ("thread", &key.0), ("item", &state.0), ("reason", reason),
                    ]);
                    self.refresh.queue_flush_skips.insert(key.clone(), state);
                }
                return Ok(false);
            }
        };
        let force_interrupt = self.queue_interrupt_item.get(key) == Some(&item.id);

        let busy_item = self.next_queued_prompt(key, ThreadState::Busy);
        if let QueueTarget::Running(thread) = &target {
            if busy_item.is_none() {
                return Ok(false);
            }
            // This display state is only a scheduling hint. The worker rechecks at delivery.
            if !force_interrupt && !supervisor.thread_capabilities(thread)
                .is_some_and(|caps| caps.steer || caps.mid_turn_prompt)
            {
                return Ok(false);
            }
        }

        let (job, pending) = match target {
            QueueTarget::Running(thread) | QueueTarget::Idle(Some(thread)) if force_interrupt => {
                let job_item = item.clone();
                (ThreadJob::spawn_notifying("queue.force", self.refresh.agent_job_wakeup(), move || {
                    force_queued_prompt(&supervisor, &thread, &job_item, QueueSendAction::Interrupt)
                }), None)
            }
            target => {
                let running = matches!(target, QueueTarget::Running(_));
                let busy_allowed = busy_item.as_ref().is_some_and(|next| next.id == item.id);
                let scheduled_send = item.scheduled.is_some();
                let target = switch_target.map_or_else(|| match target {
                    QueueTarget::Running(thread) | QueueTarget::Idle(Some(thread)) => {
                        Ok(self.active_send_target(self.active_switch_key(key), thread))
                    }
                    QueueTarget::Idle(None) => self.local_send_target(&item.text, scheduled_send),
                    QueueTarget::SavedAutoResume(index) => Ok(self.saved_send_target(&self.list.sessions[index])),
                }, Ok);
                let pending = self.show_pending_prompt(key, &item.text, &item.images, item.front);
                let job = target.and_then(|target| {
                    let client = self.live.client();
                    let mut options = self.thread_turn_options(&item.thread);
                    let mut target = target;
                    if let Some(scheduled) = &item.scheduled {
                        options = TurnOptions::default();
                        let scheduled_options = |provider| schedule_ui::schedule_options(
                            scheduled.provider.as_ref(),
                            provider,
                            scheduled.model.clone(),
                            scheduled.permission.clone(),
                        );
                        match &mut target {
                            LocalSendTarget::Saved { session, permission, .. } => {
                                let provider = ProviderId(session_list::runtime_name(&session.agent).to_owned());
                                (options.model, *permission) = scheduled_options(&provider);
                            }
                            LocalSendTarget::Active { .. } => {}
                            LocalSendTarget::SwitchProvider { pending, params, .. } => {
                                let provider = ProviderId(pending.provider.clone());
                                let (model, permission) = scheduled_options(&provider);
                                params.model = model.or_else(|| params.model.clone());
                                params.permission_mode = permission;
                            }
                        }
                    }
                    options.send_id = self.track_pending_send(key, pending);
                    let session = if self.selected_key().as_ref() == Some(key) {
                        self.list.selected_session()
                    } else {
                        self.list.index_of(key).and_then(|index| self.list.sessions.get(index))
                    };
                    let execution_thread = session.map(|session| ThreadId(self.active_switch_thread_id(session).to_owned()));
                    let session = session.map(|session| self.active_switch_session(session));
                    let cutoff = if running { None } else { self.cache_compact_cutoff(session, &item.text) };
                    let (text, images) = (item.text.clone(), item.images.clone());
                    let scheduled = item.scheduled.clone();
                    ThreadJob::spawn_notifying("queue.send", self.refresh.agent_job_wakeup(), move || {
                        use hisyocode_core::agent::{QueuedTurnAction, QueuedTurnOutcome};
                        let mut cutoff = cutoff;
                        if let LocalSendTarget::Active { thread, .. } = &target {
                            let action = if busy_allowed && !scheduled_send {
                                QueuedTurnAction::SendWhileBusy
                            } else {
                                QueuedTurnAction::Wait
                            };
                            let parts = LivePanel::prompt_parts(&text, &images);
                            match supervisor.act_on_queued_turn(thread, action, &parts).map_err(|error| error.to_string())? {
                                QueuedTurnOutcome::Idle => {}
                                QueuedTurnOutcome::SendWhileBusy => { cutoff = None; }
                                QueuedTurnOutcome::Steered => return Ok(QueueDelivery::Steered),
                                QueuedTurnOutcome::Deferred | QueuedTurnOutcome::Inactive => {
                                    return Ok(QueueDelivery::Deferred);
                                }
                                QueuedTurnOutcome::Interrupted => unreachable!("queue delivery did not request interruption"),
                            }
                            if let Some(scheduled) = scheduled {
                                let (provider, params, _) = supervisor.start_meta_current(thread)
                                    .map_err(|error| error.to_string())?.ok_or("送り先の会話を開けませんでした")?;
                                let (model, permission) = schedule_ui::schedule_options(
                                    scheduled.provider.as_ref(), &provider, scheduled.model, scheduled.permission,
                                );
                                options.model = model;
                                if params.permission_mode != permission
                                    || hisyocode_core::mode_filter::declared_for(provider.as_str()).is_some()
                                {
                                    options.permission_mode = Some(permission);
                                }
                            }
                        } else if let Some(thread) = execution_thread {
                            let state = supervisor.act_on_queued_turn(&thread, QueuedTurnAction::Wait, &[])
                                .map_err(|error| error.to_string())?;
                            let ready = match target {
                                LocalSendTarget::Saved { .. } => state == QueuedTurnOutcome::Inactive,
                                LocalSendTarget::SwitchProvider { .. } => {
                                    matches!(state, QueuedTurnOutcome::Idle | QueuedTurnOutcome::Inactive)
                                }
                                LocalSendTarget::Active { .. } => unreachable!("active delivery was handled above"),
                            };
                            if !ready {
                                return Ok(QueueDelivery::Deferred);
                            }
                        }
                        target.send(client.as_ref(), &text, &images, options, cutoff, "queue_send", scheduled_send)
                            .map(|(_, compact_error)| QueueDelivery::Sent(compact_error))
                    })
                });
                (job, pending)
            }
        };
        match job {
            Ok(job) => {
                self.refresh.queue_sending.insert(key.clone(), PendingQueueSend { item, job, pending });
                Ok(true)
            }
            Err(error) => {
                self.remove_pending_prompt(key, pending);
                self.finish_queue_delivery(item, Err(error.clone()));
                Err(error)
            }
        }
    }

}

#[cfg(test)]
pub(super) fn wait_agent_jobs(root: &mut RootView) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(3);
    while !root.sending_threads.is_empty() || !root.refresh.reconnecting.is_empty()
        || !root.refresh.queue_sending.is_empty() || !root.queued_local_sends.is_empty()
    {
        // Tests can inspect completed jobs before explicitly driving the next queue item.
        root.collect_agent_jobs();
        assert!(Instant::now() < deadline, "agent job did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn state_file_reads_wait_for_saves_in_submission_order() {
        let home = tempfile::tempdir().unwrap();
        let mut root = RootView::new();
        root.start_state_writer(home.path().to_owned());
        let path = home.path().join("settings");
        for value in ["first", "second"] {
            let path = path.clone();
            root.save_state_file("test.settings.save", move || std::fs::write(path, value).map_err(|error| error.to_string())).unwrap();
        }
        let writer = root.state_writer.as_ref().unwrap();
        writer.after_pending_files().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(writer.file_revision(), 2);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "second");
    }

    #[test]
    fn old_pr_poll_cannot_close_a_restarted_watch() {
        use hisyocode_core::pr_watch::PrWatch;
        let mut root = RootView::new();
        let key = (PathBuf::from("project"), 7);
        let old = WatchedPull::new(key.0.clone(), key.1, 1);
        root.pr_watches.insert(key.clone(), old);
        let old = root.pr_watches.remove(&key).unwrap().watch;
        root.pr_watches.insert(key.clone(), WatchedPull::new(key.0.clone(), key.1, 2));
        assert!(!root.finish_pr_watch(&key, 1, old, Some(("u".into(), hisyocode_core::prlink::PrState::Closed))));
        assert!(root.pr_watches.contains_key(&key));
        let current = PrWatch::new(key.0.clone(), key.1);
        assert!(root.finish_pr_watch(&key, 2, current, Some(("u".into(), hisyocode_core::prlink::PrState::Closed))));
        assert!(!root.pr_watches.contains_key(&key));
    }

    #[test]
    fn automation_pr_delivery_retries_when_queue_lease_or_write_fails() {
        use hisyocode_core::automation::{Event, Rule, Store, Trigger};

        let home = tempfile::tempdir().unwrap();
        let store = Store::new(home.path());
        let project = ProjectDirectory::new(home.path(), Location::Native).unwrap();
        let mut rule = Rule::new(&project);
        rule.name = "Review changes".into();
        rule.trigger = Trigger::PrReviewChanged;
        store.create_rule(rule).unwrap();
        let state_dir = home.path().join(".hisyocode");
        let lease = std::fs::OpenOptions::new().read(true).write(true)
            .open(state_dir.join("automation.lease")).unwrap();
        lease.try_lock().unwrap();
        let event = Event {
            trigger: Trigger::PrReviewChanged,
            at_ms: 123,
            context: serde_json::json!({"review":"APPROVED"}),
            manual: false,
        };
        let pending = deliver_pr_events(&store, home.path(), vec![(event, hisyocode_core::automation::PrDelivery::Review("review".into()))]);
        assert_eq!(pending.len(), 1);
        assert!(store.snapshot().unwrap().runs.is_empty());
        drop(lease);

        #[cfg(unix)]
        let pending = {
            use std::os::unix::fs::PermissionsExt;
            let original = state_dir.metadata().unwrap().permissions();
            std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            let writable = tempfile::NamedTempFile::new_in(&state_dir).is_ok();
            let pending = if writable {
                // Privileged test runners can write through directory permission bits.
                pending
            } else {
                deliver_pr_events(&store, home.path(), pending)
            };
            std::fs::set_permissions(&state_dir, original).unwrap();
            assert_eq!(pending.len(), 1);
            assert!(store.snapshot().unwrap().runs.is_empty());
            pending
        };

        assert!(deliver_pr_events(&store, home.path(), pending).is_empty());
        let runs = store.snapshot().unwrap().runs;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].event.at_ms, 123);
        assert_eq!(runs[0].event.context["review"], "APPROVED");
    }

    #[test]
    fn archive_pr_watch_persists_closed_and_merged_links_and_settles_the_conversation() {
        use hisyocode_core::prlink::{LinkKind, PrLink, PrState};
        use hisyocode_core::ui_prefs::ClosedPrAction;

        for (state, action) in [(PrState::Closed, ClosedPrAction::Settle), (PrState::Merged, ClosedPrAction::Keep)] {
            let home = tempfile::tempdir().unwrap();
            let session = super::super::test_session("watched", "会話", TurnStatus::Completed);
            let key = ThreadKey::of(&session);
            let mut root = RootView::with_sessions(vec![session]);
            root.sidebar = crate::sidebar::Sidebar::load_from(home.path().into());
            root.fill.prefs.closed_pr_action = action;
            let url = "https://example.org/project/pull/7";
            root.sidebar.link_item(key.clone(), PrLink {
                kind: LinkKind::Pr, number: 7, url: url.into(), title: None, state: PrState::Open,
            });
            let watch_key = (PathBuf::from("project"), 7);
            let watch = WatchedPull::new(watch_key.0.clone(), watch_key.1, 1);
            let poll = watch.watch.clone();
            root.pr_watches.insert(watch_key.clone(), watch);
            assert!(root.finish_pr_watch(&watch_key, 1, poll, Some((url.into(), state))));
            let saved = threads::MetaStore::load(home.path()).unwrap();
            assert_eq!(saved.threads[&key].links[0].state, state);
            assert!(matches!(saved.threads[&key].placement, threads::Placement::Settled { .. }));
        }
    }

    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, ItemKind, StartParams, TurnOutcome, ThreadEvent};
    use hisyocode_core::event_replay::{self, MetaHint};
    use std::time::{Duration, Instant};

    const THREAD: &str = "h-queued-agy";
    const MESSAGE: &str = "queued message";

    fn usage_limited_session(id: &str, completed_at_ms: u64) -> Session {
        let mut session = super::super::test_session(id, "usage limit", TurnStatus::Failed(ErrorClass::UsageLimit));
        session.agent = AgentKind::Claude;
        session.turns[0].completed_at = Some(completed_at_ms);
        session
    }

    fn set_usage_windows(root: &mut RootView, windows: &[(f32, Option<u64>)]) {
        use hisyocode_core::agent::{RateLimitSnapshot, RateWindow, UsageState};

        root.live.usage = vec![(ProviderId("claude".into()), None, UsageState::Known {
            snapshot: RateLimitSnapshot {
                plan: None,
                windows: windows.iter().map(|&(used_percent, resets_at_ms)| RateWindow {
                    label: "test".into(), used_percent, window_minutes: None, resets_at_ms,
                }).collect(),
            },
            at_ms: root.sidebar.now_ms,
        })];
    }

    #[test]
    fn auto_resume_waits_for_a_full_window_and_uses_the_latest_reset() {
        let session = usage_limited_session("recent", 200);
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session, usage_limited_session("old", 99)]);
        root.started_at_ms = 100;
        assert!(!root.update_auto_resumes(200));

        set_usage_windows(&mut root, &[(100.0, None), (100.0, Some(200)), (98.0, Some(400))]);
        assert!(!root.update_auto_resumes(200));
        assert!(root.queue.auto_resume.is_empty());

        set_usage_windows(&mut root, &[(100.0, Some(400)), (101.0, Some(500)), (99.0, Some(600))]);
        assert!(root.update_auto_resumes(201));
        assert_eq!(root.queue.auto_resume.len(), 1);
        let entry = root.queue.auto_resume[&key];
        assert_eq!(entry.completed_at_ms, 200);
        assert_eq!(entry.resume_at_ms(), 60_500);
        assert!(!entry.estimated);
        assert!(!root.update_auto_resumes(202));
    }

    #[test]
    fn auto_resume_estimates_reset_after_waiting_for_usage_window() {
        let session = usage_limited_session("recent", 200);
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.started_at_ms = 100;

        assert!(!root.update_auto_resumes(60_199));
        assert!(root.queue.auto_resume.is_empty());

        assert!(root.update_auto_resumes(60_200));
        let entry = root.queue.auto_resume[&key];
        assert!(entry.estimated);
        assert_eq!(entry.resume_at_ms(), 200 + 30 * 60_000);
    }

    #[test]
    fn auto_resume_uses_codex_reset_time_from_usage_limit_error() {
        let mut session = usage_limited_session("codex", 200);
        session.agent = AgentKind::Codex;
        session.turns[0].items.push(TurnItem::Error {
            class: ErrorClass::UsageLimit,
            message: "You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Oct 25th, 2026 5:41 AM.".into(),
        });
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.started_at_ms = 100;

        assert!(root.update_auto_resumes(201));
        let entry = root.queue.auto_resume[&key];
        assert!(!entry.estimated);
        assert!(entry.reset_at_ms > entry.completed_at_ms);
        assert_eq!(entry.reset_at_ms, hisyocode_core::limit_actions::reset_from_message(
            "You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Oct 25th, 2026 5:41 AM."
        ).unwrap());
    }

    #[test]
    fn auto_resume_fires_once_and_preserves_queued_text() {
        let mut root = RootView::with_sessions(["empty", "queued", "changed", "cancelled"].into_iter()
            .map(|id| usage_limited_session(id, 200)).collect());
        root.started_at_ms = 100;
        let keys: Vec<_> = root.list.sessions.iter().map(ThreadKey::of).collect();
        let [empty, queued, changed, cancelled] = keys.as_slice() else { unreachable!() };
        let item = root.queue.enqueue(queued.clone(), MESSAGE, 200).unwrap();
        root.queue.hold(queued);
        set_usage_windows(&mut root, &[(100.0, Some(500))]);
        assert!(root.update_auto_resumes(200));
        assert!(root.cancel_auto_resume(cancelled, 200));
        let mut next = super::super::test_session("changed", "new turn", TurnStatus::Running).turns.remove(0);
        next.index = 1;
        root.list.sessions[2].turns.push(next);

        assert!(!root.update_auto_resumes(60_499));
        assert!(root.queue.list(empty).is_empty());
        assert!(root.update_auto_resumes(60_500));
        assert_eq!(root.queue.list(empty)[0].text, "続き");
        assert_eq!(root.queue.next_to_send(queued, ThreadState::Idle), Some(item));
        assert!(root.queue.list(changed).is_empty());
        assert!(root.queue.list(cancelled).is_empty());
        assert!(root.queue.auto_resume.is_empty());
        assert!(!root.update_auto_resumes(60_501));
        assert_eq!(root.queue.list(empty).len(), 1);
    }

    #[gpui::test]
    fn successful_turn_retires_stale_usage_limit_before_reset_and_delivers_queue(cx: &mut gpui::TestAppContext) {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        let home = tempfile::tempdir().unwrap();
        resume(&root);
        root.list.sessions[0].turns[0].completed_at = Some(250);
        root.started_at_ms = 220; // Reservation was persisted before this app started.
        root.sidebar.now_ms = 300;
        root.queue.auto_resume.insert(key.clone(), AutoResume {
            completed_at_ms: 200, reset_at_ms: 500, cancelled: false, estimated: false,
        });
        root.queue.save(home.path()).unwrap();
        root.start_state_writer(home.path().to_owned());
        let enqueue_key = key.clone();
        let item = root.update_queue(move |queue| queue.enqueue(enqueue_key.clone(), MESSAGE, 270)).unwrap();
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.flush_queue_background(cx);
            assert!(!root.queue.auto_resume.contains_key(&key));
            assert!(root.refresh.queue_item_sending(&item.id));
            wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
            assert!(!root.update_auto_resumes(60_500));
            root.state_writer.take();
        });
        expect_prompt(&events);
        let saved = QueueStore::load(home.path()).unwrap();
        assert!(saved.auto_resume.is_empty());
        assert!(saved.list(&key).is_empty());
    }

    #[test]
    fn retiring_stale_usage_limit_preserves_manual_queue_hold() {
        let mut session = usage_limited_session("held", 200);
        let key = ThreadKey::of(&session);
        let mut next = super::super::test_session("held", "new turn", TurnStatus::Completed).turns.remove(0);
        next.index = 1;
        next.completed_at = Some(250);
        session.turns.push(next);
        let mut root = RootView::with_sessions(vec![session]);
        root.queue.auto_resume.insert(key.clone(), AutoResume {
            completed_at_ms: 200, reset_at_ms: 500, cancelled: false, estimated: false,
        });
        let item = root.queue.enqueue(key.clone(), MESSAGE, 270).unwrap();
        root.queue.hold(&key);
        assert!(root.update_auto_resumes(300));
        assert!(!root.queue.auto_resume.contains_key(&key));
        assert!(root.queue.threads[&key].held);
        assert_eq!(root.queue.list(&key), vec![item]);
    }

    #[gpui::test]
    fn usage_limit_pauses_background_queue_but_send_now_still_sends(cx: &mut gpui::TestAppContext) {
        let (mut root, key, events) = queued_root(TurnStatus::Failed(ErrorClass::UsageLimit));
        resume(&root);
        root.list.sessions[0].turns[0].completed_at = Some(200);
        root.sidebar.now_ms = 300;
        root.queue.auto_resume.insert(key.clone(), AutoResume {
            completed_at_ms: 200, reset_at_ms: 500, cancelled: false, estimated: false,
        });
        let item = root.queue.enqueue(key.clone(), MESSAGE, 200).unwrap();
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.flush_queue_background(cx);
            assert_eq!(root.refresh.queue_flush_skips.get(&key), Some(&(item.id.clone(), "usage_limit")));
            assert!(root.refresh.queue_sending.is_empty());

            assert!(root.cancel_auto_resume(&key, 200));
            root.flush_queue_background(cx);
            assert!(root.refresh.queue_sending.is_empty());

            root.dispatch("queue.sendNow").unwrap();
            assert!(root.refresh.queue_item_sending(&item.id));
            wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
        });
        expect_prompt(&events);
    }

    #[gpui::test]
    fn fallback_model_switch_sends_before_reset_and_finishes_matching_reservation(cx: &mut gpui::TestAppContext) {
        let (mut root, _key, events) = queued_root(TurnStatus::Failed(ErrorClass::UsageLimit));
        let thread = resume(&root);
        root.list.sessions[0].agent = AgentKind::Claude;
        let key = ThreadKey::of(&root.list.sessions[0]);
        root.list.sessions[0].turns[0].completed_at = Some(200);
        root.sidebar.now_ms = 300;
        root.started_at_ms = 100;
        set_usage_windows(&mut root, &[(100.0, Some(50_000))]);
        assert!(root.update_auto_resumes(300));
        assert_eq!(root.queue.auto_resume[&key].completed_at_ms, 200);
        let session = root.list.sessions[0].clone();

        root.continue_after_fallback(&key, &session, &thread, "モデル sonnet".into()).unwrap();
        assert!(!root.queue.auto_resume.contains_key(&key));
        assert!(root.auto_resume_finished.contains(&(key.clone(), 200)));
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.flush_queue_background(cx);
            assert!(root.refresh.queue_sending.contains_key(&key));
            wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
            assert!(!root.update_auto_resumes(301));
            assert!(!root.queue.auto_resume.contains_key(&key));
        });
        expect_event(&events, |event| matches!(event,
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. }
                if text == "上限に達したためモデル sonnetに切り替えました。続けてください。"));
    }

    #[gpui::test]
    fn fallback_account_switch_sends_after_existing_reservation_is_finished(cx: &mut gpui::TestAppContext) {
        let (mut root, key, events) = queued_root(TurnStatus::Failed(ErrorClass::UsageLimit));
        let thread = resume(&root);
        root.list.sessions[0].turns[0].completed_at = Some(200);
        root.sidebar.now_ms = 300;
        root.queue.auto_resume.insert(key.clone(), AutoResume {
            completed_at_ms: 200, reset_at_ms: 50_000, cancelled: false, estimated: false,
        });
        let session = root.list.sessions[0].clone();

        root.continue_after_fallback(&key, &session, &thread, "アカウント「予備」".into()).unwrap();
        assert!(!root.queue.auto_resume.contains_key(&key));
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.flush_queue_background(cx);
            assert!(root.refresh.queue_sending.contains_key(&key));
            wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
        });
        expect_event(&events, |event| matches!(event,
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. }
                if text == "上限に達したためアカウント「予備」に切り替えました。続けてください。"));
    }

    fn queued_root(status: TurnStatus) -> (RootView, ThreadKey, mpsc::Receiver<AgentEvent>) {
        queued_root_with(status, false)
    }

    #[test]
    fn poll_agent_jobs_drives_the_next_queued_send_on_completion() {
        for job in ["reconnect", "interrupt", "queued send", "composer send"] {
            let (mut root, key, events) = queued_root(TurnStatus::Completed);
            let thread = resume(&root);
            match job {
                "reconnect" => {
                    let (done, completed) = mpsc::channel();
                    root.refresh.reconnecting.insert(key.clone(), ThreadJob(completed));
                    done.send(Ok(thread)).unwrap();
                }
                "interrupt" => {
                    let (done, completed) = mpsc::channel();
                    root.thread_controls.insert((thread.0, false), (None, completed));
                    done.send(Ok(())).unwrap();
                }
                "queued send" => {
                    let first = root.queue.enqueue(key.clone(), "previous prompt", 1).unwrap();
                    let (done, completed) = mpsc::channel();
                    root.refresh.queue_sending.insert(key.clone(), PendingQueueSend {
                        item: first, job: ThreadJob(completed), pending: None,
                    });
                    done.send(Ok(QueueDelivery::Sent(None))).unwrap();
                }
                "composer send" => {
                    let (done, completed) = mpsc::channel();
                    root.sending_threads.insert(key.clone(), ComposerSend {
                        job: ThreadJob(completed), draft: None, pending: None, open_new: false, diff_prompt: None,
                    });
                    done.send(Ok((super::super::AcceptedPrompt {
                        text: "previous prompt".into(), at: Instant::now(),
                    }, None))).unwrap();
                }
                _ => unreachable!(),
            }
            let next = root.queue.enqueue(key.clone(), MESSAGE, 2).unwrap();

            assert!(root.poll_agent_jobs(), "{job}");
            assert!(root.refresh.queue_item_sending(&next.id), "{job}");
            wait_agent_jobs(&mut root);
            assert!(root.queue.list(&key).is_empty(), "{job}");
            expect_prompt(&events);
        }
    }

    #[gpui::test]
    fn background_queue_sends_start_for_multiple_threads(cx: &mut gpui::TestAppContext) {
        let mut first = super::super::test_session("h-queue-first", "first", TurnStatus::Completed);
        first.agent = AgentKind::Other("agy".into());
        let mut second = super::super::test_session(THREAD, "second", TurnStatus::Completed);
        second.agent = AgentKind::Other("agy".into());
        let first_key = ThreadKey::of(&first);
        let second_key = ThreadKey::of(&second);

        let mut script = FakeScript::new("native-agy");
        script.provider_id = Some("agy".into());
        script.rules.push(FakeRule {
            text: MESSAGE.into(),
            events: vec![AgentEvent::TurnCompleted {
                turn_id: "queued-second".into(),
                outcome: TurnOutcome::Completed,
            }],
        });
        let mut root = RootView::with_sessions(vec![first, second]);
        root.live = LivePanel::fake(script);
        root.list.select(1);
        root.desktop_services = true;
        resume(&root);

        let first_item = root.queue.enqueue(first_key.clone(), "first queued", 1).unwrap();
        root.queue.enqueue(second_key.clone(), MESSAGE, 1).unwrap();
        let (release, blocked) = mpsc::channel();
        root.refresh.queue_sending.insert(first_key.clone(), PendingQueueSend {
            item: first_item,
            job: ThreadJob::spawn("queue.first.blocked", move || {
                blocked.recv().unwrap();
                Ok(QueueDelivery::Sent(None))
            }).unwrap(),
            pending: None,
        });

        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.flush_queue_background(cx);
            assert!(root.refresh.queue_sending.contains_key(&first_key));
            assert!(root.refresh.queue_sending.contains_key(&second_key));
            assert!(root.thread_send_pending(&first_key));
            assert!(root.thread_send_pending(&second_key));
        });

        release.send(()).unwrap();
        view.update(cx, |root, _| {
            wait_agent_jobs(root);
            assert!(root.queue.list(&first_key).is_empty());
            assert!(root.queue.list(&second_key).is_empty());
        });
    }

    fn queued_root_with(status: TurnStatus, mid_turn_prompt: bool) -> (RootView, ThreadKey, mpsc::Receiver<AgentEvent>) {
        let mut row = super::super::test_session(THREAD, "queue", status);
        // send ids are only issued for Claude rows.
        row.agent = if mid_turn_prompt { AgentKind::Claude } else { AgentKind::Other("agy".into()) };
        let key = ThreadKey::of(&row);
        let mut script = FakeScript::new("native-agy");
        script.provider_id = Some("agy".into());
        script.capabilities.steer = false;
        script.capabilities.mid_turn_prompt = mid_turn_prompt;
        script.rules.push(FakeRule {
            text: MESSAGE.into(),
            events: vec![AgentEvent::TurnCompleted {
                turn_id: "queued".into(),
                outcome: TurnOutcome::Completed,
            }],
        });
        script.rules.push(FakeRule {
            text: "上限に達したためモデル sonnetに切り替えました。続けてください。".into(),
            events: vec![AgentEvent::TurnCompleted {
                turn_id: "fallback".into(),
                outcome: TurnOutcome::Completed,
            }],
        });
        script.rules.push(FakeRule {
            text: "上限に達したためアカウント「予備」に切り替えました。続けてください。".into(),
            events: vec![AgentEvent::TurnCompleted {
                turn_id: "fallback-account".into(),
                outcome: TurnOutcome::Completed,
            }],
        });
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![
                AgentEvent::TurnStarted { turn_id: "working".into() },
                AgentEvent::Approval { request: ApprovalRequest {
                    id: "finish".into(),
                    turn_id: "working".into(),
                    item_id: None,
                    kind: ApprovalKind::Other { summary: "finish turn".into() },
                    detail: None, reason: None, diff: None,
                }},
                AgentEvent::TurnCompleted { turn_id: "working".into(), outcome: TurnOutcome::Completed },
            ],
        });
        if mid_turn_prompt {
            // The fake worker parks on an approval; a mid-turn prompt provider keeps taking input instead.
            script.rules[1].events.truncate(1);
        }
        let mut root = RootView::with_sessions(vec![row]);
        root.live = LivePanel::fake(script);
        root.list.select(0);
        root.desktop_services = true;
        let (tx, rx) = mpsc::channel();
        root.live.supervisor_handle().unwrap().subscribe(Arc::new(move |event| {
            let _ = tx.send(event.event.clone());
        }));
        (root, key, rx)
    }

    fn resume(root: &RootView) -> ThreadId {
        resume_at(root, std::env::temp_dir())
    }

    fn resume_at(root: &RootView, cwd: PathBuf) -> ThreadId {
        let thread = ThreadId(THREAD.into());
        root.live.supervisor_handle().unwrap().resume_owned(&ProviderId("agy".into()), StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd,
            additional_folders: Vec::new(),
            model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: Some("native-agy".into()),
            service_tier: None,
            fork_from_native_id: None,
            effort: None,
            location: Location::Native,
        }, thread.clone(), 0).unwrap();
        thread
    }

    fn expect_event(events: &mpsc::Receiver<AgentEvent>, predicate: impl Fn(AgentEvent) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let event = events.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            if predicate(event) {
                break;
            }
        }
    }

    fn expect_prompt(events: &mpsc::Receiver<AgentEvent>) {
        expect_event(events, |event| matches!(event,
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == MESSAGE));
    }

    #[gpui::test]
    fn auto_resume_reconnects_an_unselected_saved_thread_after_startup(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let (mut root, key, events) = queued_root(TurnStatus::Failed(ErrorClass::UsageLimit));
        let mut session = root.list.sessions.remove(0);
        session.turns[0].completed_at = Some(200);
        root.list = session_list::SessionList::new(Vec::new());
        root.term_base = Some(home.path().to_owned());
        event_replay::persist(home.path(), &ThreadEvent {
            thread_id: ThreadId(THREAD.into()), seq: 1, at_ms: 100,
            event: AgentEvent::Started { native_session_id: "native-agy".into(), model: "test".into() },
        }, Some(&MetaHint {
            agent: "agy".into(), cwd: Some(home.path().display().to_string()), ..Default::default()
        })).unwrap();
        let mut saved = QueueStore::default();
        saved.enqueue(key.clone(), MESSAGE, 200).unwrap();
        saved.auto_resume.insert(key.clone(), AutoResume { completed_at_ms: 200, reset_at_ms: 500, cancelled: false, estimated: false });
        saved.save(home.path()).unwrap();
        root.start_state_writer(home.path().to_owned());
        root.started_at_ms = 60_000;
        root.sidebar.now_ms = 60_500;

        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.flush_queue_background(cx);
            assert!(root.queue.auto_resume.contains_key(&key));
            assert!(root.queue.threads[&key].held);

            root.list.push(session);
            root.refresh.revision = 1;
            root.flush_queue_background(cx);
            assert!(root.selected_key().is_none());
            assert!(root.queue.auto_resume.is_empty());
            assert!(root.refresh.queue_sending.contains_key(&key));
            wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
            root.state_writer.take();
        });
        expect_prompt(&events);
        let saved = QueueStore::load(home.path()).unwrap();
        assert!(saved.auto_resume.is_empty());
        assert!(saved.list(&key).is_empty());
    }

    #[gpui::test]
    fn restart_restores_claude_history_without_sending_the_saved_prompt(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{ItemPhase, RunStatus};

        for completed in [true, false] {
            let home = super::super::tests::temp_home("claude-restart");
            let thread = ThreadId("h-claude-restart".into());
            let turn_id = "claude-before-restart-2".to_string();
            let native = "native-claude";
            let hint = MetaHint {
                agent: "claude".into(),
                cwd: Some(home.to_string_lossy().into_owned()),
                ..Default::default()
            };
            let events = [
                AgentEvent::Started { native_session_id: native.into(), model: "claude-opus-5-5".into() },
                AgentEvent::TurnStarted { turn_id: turn_id.clone() },
                AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: format!("{turn_id}-user"),
                    phase: ItemPhase::Completed, kind: ItemKind::UserMessage, text: MESSAGE.into(),
                    exit_code: None, outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
                AgentEvent::Status { status: RunStatus::Idle },
            ];
            for (index, event) in events.into_iter().take(if completed { 5 } else { 3 }).enumerate() {
                let seq = index as u64 + 1;
                event_replay::persist(&home, &ThreadEvent {
                    thread_id: thread.clone(), seq, at_ms: seq, event,
                }, Some(&hint)).unwrap();
            }
            let saved = session_list::load_thread(&home, &thread.0, None).unwrap();
            let key = ThreadKey::of(&saved);
            let mut queue = QueueStore::default();
            let item = queue.enqueue(key.clone(), MESSAGE, 3).unwrap();
            queue.save(&home).unwrap();

            let mut script = FakeScript::new(native);
            script.provider_id = Some("claude".into());
            script.rules.push(FakeRule {
                text: MESSAGE.into(),
                events: vec![AgentEvent::TurnStarted { turn_id: "explicit-send".into() }],
            });
            let view = cx.new(|_| {
                let mut root = RootView::with_sessions(Vec::new());
                root.live = LivePanel::fake(script);
                root.start_state_writer(home.clone());
                root.start_owned_list(home.clone(), Instant::now());
                root.term_base = Some(home.clone());
                root
            });
            view.update(cx, |root, cx| {
                let deadline = Instant::now() + Duration::from_secs(30);
                while root.list.sessions.is_empty() {
                    root.poll_owned_list(cx);
                    assert!(Instant::now() < deadline, "owned history did not load");
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(root.selected_key().is_none());
                root.flush_queue_background(cx);
                root.select_key(&key);
                let turn = &root.list.selected_session().unwrap().turns[0];
                assert_eq!(turn.status, if completed { TurnStatus::Completed } else { TurnStatus::Interrupted });
                root.reconnect_selected_acp(cx);
                root.flush_queue_background(cx);
                wait_agent_jobs(root);

                let supervisor = root.live.supervisor_handle().unwrap();
                assert_eq!(supervisor.status(&thread), None, "startup must not launch Claude or start a turn");
                assert_eq!(root.queue.list(&key).as_slice(), std::slice::from_ref(&item));

                let (tx, rx) = mpsc::channel();
                supervisor.subscribe(Arc::new(move |record| { let _ = tx.send(record.event.clone()); }));
                root.dispatch("queue.sendNow").unwrap();
                wait_agent_jobs(root);
                expect_prompt(&rx);
                expect_event(&rx, |event| matches!(event, AgentEvent::TurnStarted { .. }));
                root.state_writer.take();
                root.refresh.owned_watcher.take();
            });
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    #[gpui::test]
    fn queue_flush_sends_front_on_the_next_tick_after_reconnect(cx: &mut gpui::TestAppContext) {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        let thread = resume(&root);
        assert!(root.live.thread_info(&thread.0).is_none());
        root.list.selected_session_mut().unwrap().turns[0].items.extend((0..40).map(|index|
            TurnItem::AssistantMessage { text: format!("前の発言 {index}") },
        ));
        let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
        root.queue_selected = Some(item.id.clone());
        // Queue progress does not depend on completion of the UI live snapshot.
        root.refresh.live_busy = true;
        let (view, cx) = cx.add_window_view(|_, _| root);
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        draw(cx);
        view.update(cx, |root, cx| {
            assert_eq!(root.detail_list_key.as_ref(), Some(&key));
            root.detail_list.scroll_to(gpui::ListOffset { item_ix: 0, offset_in_item: px(0.) });
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("transcript-latest").is_some());
        view.update(cx, |root, cx| {
            root.dispatch("queue.sendNow").unwrap();
            assert!(root.refresh.queue_item_sending(&item.id));
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("pending-user-message").is_some());
        view.update(cx, |root, _| {
            assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
            wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
            assert!(!root.thread_send_pending(&key));
        });
        expect_prompt(&events);
    }

    #[test]
    fn workspace_background_queue_checkpoints_only_the_receiving_threads_repos() {
        use hisyocode_core::{checkpoint, workspaces::Workspace};

        let home = tempfile::tempdir().unwrap();
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        root.term_base = Some(home.path().to_owned());
        let git = |cwd: &Path, args: &[&str]| {
            let output = std::process::Command::new("git").current_dir(cwd).args(args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap()
        };
        let [w1, w2] = ["w1", "w2"].map(|name| {
            let main = home.path().join(name);
            let extra = main.join("extra");
            std::fs::create_dir_all(&extra).unwrap();
            git(&extra, &["init", "-q"]);
            git(&extra, &["config", "user.name", "Test"]);
            git(&extra, &["config", "user.email", "test@example.com"]);
            std::fs::write(extra.join("record.txt"), name).unwrap();
            root.workspaces.put(Workspace {
                name: name.into(), folder: main.display().to_string(),
                additional_folders: vec![extra.display().to_string()], ..Default::default()
            });
            main
        });
        root.list.selected_session_mut().unwrap().cwd = Some(w2.clone());
        let mut displayed = super::super::test_session("queue-visible", "Workspace 1", TurnStatus::Completed);
        displayed.cwd = Some(w1.clone());
        let displayed_key = ThreadKey::of(&displayed);
        root.list.push(displayed);
        root.list.select(root.list.index_of(&displayed_key).unwrap());

        let supervisor = root.live.supervisor_handle().unwrap();
        let thread = resume_at(&root, w2.clone());
        expect_event(&events, |event| matches!(event, AgentEvent::Started { .. }));
        event_replay::persist(home.path(), &ThreadEvent {
            thread_id: thread.clone(), seq: 1, at_ms: 1,
            event: AgentEvent::Started { native_session_id: "native-agy".into(), model: "test".into() },
        }, Some(&MetaHint {
            agent: "agy".into(), cwd: Some(w2.display().to_string()), ..Default::default()
        })).unwrap();
        assert_eq!(supervisor.status(&thread), Some(SessionStatus::Idle));
        assert_eq!(root.selected_key().as_ref(), Some(&displayed_key));
        root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
        assert!(root.try_start_queue_send(&key).unwrap());
        wait_agent_jobs(&mut root);
        expect_prompt(&events);
        assert!(root.queue.list(&key).is_empty());

        checkpoint::wait_for_background_saves();
        let reference = checkpoint::ref_name(&hisyocode_core::session::SessionId(thread.0), 0);
        assert_eq!(git(&w2.join("extra"), &["show", &format!("{reference}:record.txt")]), "w2");
        assert!(git(&w1.join("extra"), &["for-each-ref", "refs/hisyocode"]).is_empty());
    }

    #[gpui::test]
    fn queue_flush_sends_after_busy_turn_completes(cx: &mut gpui::TestAppContext) {
        let (mut root, key, events) = queued_root(TurnStatus::Running);
        let thread = resume(&root);
        let supervisor = root.live.supervisor_handle().unwrap();
        supervisor.send(&thread, "working").unwrap();
        expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
        root.live.refresh();
        root.composer.set_draft(MESSAGE);
        root.dispatch("composer.send").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| root);

        view.update(cx, |root, cx| {
            root.flush_queue_background(cx);
            assert_eq!(root.queue.list(&key).len(), 1);
            assert!(root.refresh.queue_sending.is_empty());
        });
        supervisor.approve(&thread, "finish", ApprovalDecision::Accept).unwrap();
        expect_event(&events, |event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. }));
        view.update(cx, |root, cx| {
            assert_eq!(root.live.thread_info(&thread.0).unwrap().status, SessionStatus::Running);
            root.flush_queue_background(cx);
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("pending-user-message").is_some());
        view.update(cx, |root, _| {
            wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
        });
        expect_prompt(&events);
    }

    #[test]
    fn just_do_sends_fixed_prompt_without_consuming_composer_draft() {
        let mut row = super::super::test_session(THREAD, "just do", TurnStatus::Completed);
        row.agent = AgentKind::Other("agy".into());
        let mut script = FakeScript::new("just-do");
        script.provider_id = Some("agy".into());
        script.rules.push(FakeRule {
            text: "確認はいらない。止まったところからそのまま進めて".into(),
            events: vec![AgentEvent::TurnCompleted {
                turn_id: "just-do".into(), outcome: TurnOutcome::Completed,
            }],
        });
        let mut root = RootView::with_sessions(vec![row]);
        root.live = LivePanel::fake(script);
        root.list.select(0);
        root.desktop_services = true;
        let (tx, events) = mpsc::channel();
        root.live.supervisor_handle().unwrap().subscribe(Arc::new(move |event| {
            let _ = tx.send(event.event.clone());
        }));
        resume(&root);
        root.composer.set_draft("途中の文");

        root.dispatch("composer.justDo").unwrap();
        wait_agent_jobs(&mut root);
        expect_event(&events, |event| matches!(event,
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "確認はいらない。止まったところからそのまま進めて"));
        assert_eq!(root.composer.draft, "途中の文");
        assert_eq!(root.recent_sent_prompts[&root.selected_key().unwrap()].text, "確認はいらない。止まったところからそのまま進めて");
    }

    #[test]
    fn just_do_steers_a_busy_thread_without_consuming_composer_draft() {
        let mut row = super::super::test_session(THREAD, "just do", TurnStatus::Running);
        row.agent = AgentKind::Other("agy".into());
        let mut script = FakeScript::new("just-do-steer");
        script.provider_id = Some("agy".into());
        script.capabilities.steer = true;
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "working".into() }],
        });
        let mut root = RootView::with_sessions(vec![row]);
        root.live = LivePanel::fake(script);
        root.list.select(0);
        let supervisor = root.live.supervisor_handle().unwrap();
        let (tx, events) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| {
            let _ = tx.send(event.event.clone());
        }));
        let thread = resume(&root);
        supervisor.send(&thread, "working").unwrap();
        expect_event(&events, |event| matches!(event, AgentEvent::TurnStarted { .. }));
        root.live.refresh();
        root.composer.set_draft("途中の文");

        root.dispatch("composer.justDo").unwrap();
        wait_agent_jobs(&mut root);
        expect_event(&events, |event| matches!(event,
            AgentEvent::Warning { message } if message == "確認はいらない。止まったところからそのまま進めて"));
        assert_eq!(root.composer.draft, "途中の文");
        assert_eq!(root.recent_sent_prompts[&root.selected_key().unwrap()].text, "確認はいらない。止まったところからそのまま進めて");
    }

    #[test]
    fn queue_send_now_interrupts_a_busy_provider_without_steer() {
        let (mut root, key, events) = queued_root(TurnStatus::Running);
        let thread = resume(&root);
        let supervisor = root.live.supervisor_handle().unwrap();
        let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
        root.queue_selected = Some(item.id.clone());
        let (idle, _) = root.queue_send_plan(&item).unwrap();
        assert_eq!(idle.label(), "今すぐ送る");
        supervisor.send(&thread, "working").unwrap();
        expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
        assert!(root.dispatch_with_queue_action("queue.sendNow", Some(idle)).is_err());
        assert_eq!(root.queue.list(&key).as_slice(), std::slice::from_ref(&item));
        let (busy, _) = root.queue_send_plan(&item).unwrap();
        assert_eq!(busy.label(), "中断して送る");
        root.dispatch_with_queue_action("queue.sendNow", Some(busy)).unwrap();
        expect_event(&events, |event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !root.poll_agent_jobs() {
            assert!(Instant::now() < deadline, "interrupt job did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!root.queue.list(&key)[0].front);
        assert!(root.refresh.queue_item_sending(&item.id));
        wait_agent_jobs(&mut root);
        assert!(root.queue.list(&key).is_empty());
        expect_prompt(&events);
    }

    #[test]
    fn queue_send_now_sends_mid_turn_without_interrupting_when_the_provider_takes_prompts() {
        let (mut root, key, events) = queued_root_with(TurnStatus::Running, true);
        let thread = resume(&root);
        let supervisor = root.live.supervisor_handle().unwrap();
        supervisor.send(&thread, "working").unwrap();
        expect_event(&events, |event| matches!(event, AgentEvent::TurnStarted { .. }));
        root.live.refresh();
        let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
        root.queue_selected = Some(item.id);
        root.dispatch("queue.sendNow").unwrap();
        assert!(root.refresh.queue_sending.contains_key(&key));
        expect_event(&events, |event| {
            assert!(!matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
            matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, item_id, text, .. }
                if text == MESSAGE && item_id.starts_with("hisyocode-send:"))
        });
        wait_agent_jobs(&mut root);
        assert!(root.queue.list(&key).is_empty());
        assert!(root.queue_send_now_item.is_empty());
    }

    #[test]
    fn queue_send_now_without_an_explicit_interrupt_waits_for_idle() {
        let (mut root, key, events) = queued_root(TurnStatus::Running);
        let thread = resume(&root);
        let supervisor = root.live.supervisor_handle().unwrap();
        supervisor.send(&thread, "working").unwrap();
        expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
        let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
        // A shared queue can already have a front item when the desktop sees it.
        root.queue.send_now(&item.id).unwrap();
        assert!(!root.try_start_queue_send(&key).unwrap());

        root.queue_selected = Some(item.id.clone());
        root.dispatch("queue.sendNow").unwrap();
        assert!(root.refresh.queue_sending.is_empty());
        assert_eq!(root.queue.list(&key), [item]);
        assert!(supervisor.status(&thread).is_some_and(queue_thread_busy));

        supervisor.approve(&thread, "finish", ApprovalDecision::Accept).unwrap();
        expect_event(&events, |event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. }));
        assert!(root.try_start_queue_send(&key).unwrap());
        wait_agent_jobs(&mut root);
        expect_prompt(&events);
    }

    #[test]
    fn composer_send_with_a_mid_turn_provider_and_earlier_queued_prompt() {
        for (mode, state) in [
            ("queue", "normal"),
            ("queue", "held"),
            ("queue", "front"),
            ("now", "normal"),
            ("now", "held"),
            ("now", "front"),
            ("now", "editing"),
            ("now", "sending"),
            ("now", "reconnecting"),
        ] {
            let (mut root, key, events) = queued_root_with(TurnStatus::Running, true);
            let thread = resume(&root);
            let supervisor = root.live.supervisor_handle().unwrap();
            let caps = supervisor.thread_capabilities(&thread).unwrap();
            assert!(!caps.steer && caps.mid_turn_prompt && caps.interrupt);
            supervisor.send(&thread, "working").unwrap();
            expect_event(&events, |event| matches!(event, AgentEvent::TurnStarted { .. }));
            root.live.refresh();
            let earlier = root.queue.enqueue(key.clone(), "earlier prompt", 1).unwrap();
            let (done, result) = mpsc::channel();
            let (connected, reconnect_result) = mpsc::channel();
            match state {
                "held" => root.dispatch("queue.hold").unwrap(),
                "front" => root.queue.send_now(&earlier.id).unwrap(),
                "editing" => {
                    root.queue_selected = Some(earlier.id.clone());
                    root.dispatch("queue.edit").unwrap();
                }
                "sending" => {
                    root.refresh.queue_sending.insert(key.clone(), PendingQueueSend {
                        item: earlier.clone(), job: ThreadJob(result), pending: None,
                    });
                }
                "reconnecting" => {
                    root.refresh.reconnecting.insert(key.clone(), ThreadJob(reconnect_result));
                }
                _ => {}
            }
            root.composer.send_mode = mode.into();
            root.composer.set_draft(MESSAGE);
            root.dispatch("composer.send").unwrap();
            assert!(root.queue_interrupt_item.is_empty(), "{mode}, {state}");
            match state {
                "sending" => done.send(Ok(QueueDelivery::Sent(None))).unwrap(),
                "reconnecting" => connected.send(Ok(thread.clone())).unwrap(),
                _ => {}
            }
            wait_agent_jobs(&mut root);
            if mode == "now" && matches!(state, "normal" | "held" | "front") {
                expect_event(&events, |event| {
                    assert!(!matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. }));
                    matches!(event, AgentEvent::Item { turn_id, text, .. } if turn_id == "working" && text == MESSAGE)
                });
                assert_eq!(root.queue.list(&key)[0].id, earlier.id);
            } else {
                let expected = match state {
                    "editing" | "sending" => vec![MESSAGE],
                    // すぐ送るの文は、つなぎ直したら待っている文より先に作業中のターンへ送る。
                    "reconnecting" => vec![MESSAGE, "earlier prompt"],
                    _ => vec!["earlier prompt", MESSAGE],
                };
                assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), expected);
                assert!(supervisor.status(&thread).is_some_and(queue_thread_busy));
            }
            if state == "front" && root.try_start_queue_send(&key).unwrap() {
                wait_agent_jobs(&mut root);
            }
            assert!(!events.try_iter().any(|event| matches!(event,
                AgentEvent::TurnCompleted { outcome: TurnOutcome::Interrupted, .. })), "{mode}, {state}");
        }
    }

    #[test]
    fn composer_send_now_keeps_working_without_mid_turn_support() {
        let (mut root, key, events) = queued_root(TurnStatus::Running);
        let thread = resume(&root);
        let supervisor = root.live.supervisor_handle().unwrap();
        supervisor.send(&thread, "working").unwrap();
        expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
        root.live.refresh();
        let earlier = root.queue.enqueue(key.clone(), "earlier prompt", 1).unwrap();
        root.dispatch("queue.hold").unwrap();
        root.composer.send_mode = "now".into();
        root.composer.set_draft(MESSAGE);
        root.dispatch("composer.send").unwrap();
        wait_agent_jobs(&mut root);

        assert!(supervisor.status(&thread).is_some_and(queue_thread_busy),
            "ordinary composer.send interrupted the current turn");
        assert!(root.queue_interrupt_item.is_empty());
        assert_eq!(root.queue.list(&key)[0], earlier);
        assert_eq!(root.queue.list(&key)[1].text, MESSAGE);
    }

    #[test]
    fn queue_send_now_while_a_send_is_pending_waits_for_that_turn_to_finish() {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        let thread = resume(&root);
        let supervisor = root.live.supervisor_handle().unwrap();
        root.composer.set_draft("working");
        root.dispatch("composer.send").unwrap();
        expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));

        let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
        let (action, _) = root.queue_send_plan(&item).unwrap();
        assert_eq!(action.label(), "送信を予約");
        root.dispatch_with_queue_action("queue.sendNow", Some(action)).unwrap();
        wait_agent_jobs(&mut root);
        assert!(!root.try_start_queue_send(&key).unwrap());
        assert!(supervisor.status(&thread).is_some_and(queue_thread_busy));
        assert_eq!(root.queue.list(&key), [item]);

        supervisor.approve(&thread, "finish", ApprovalDecision::Accept).unwrap();
        expect_event(&events, |event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. }));
        assert!(root.try_start_queue_send(&key).unwrap());
        wait_agent_jobs(&mut root);
        expect_prompt(&events);
    }

    #[cfg(unix)]
    #[gpui::test]
    fn ignored_acp_cancel_restarts_the_process_and_flushes_the_queue(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::acp::{AcpAdapter, AcpProfile};
        use hisyocode_core::agent::RunStatus;

        let home = super::super::tests::temp_home("queue-acp-cancel");
        std::fs::create_dir_all(&home).unwrap();
        let provider = ProviderId("acp-test".into());
        let thread = ThreadId(THREAD.into());
        let mut row = super::super::test_session(THREAD, "queue", TurnStatus::Running);
        row.agent = AgentKind::Other(provider.0.clone());
        let key = ThreadKey::of(&row);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.live = LivePanel::without_refresh(Box::new(crate::live::LocalAgent::new(vec![
            Arc::new(AcpAdapter::new(AcpProfile {
                native_instructions: false,
                id: "acp-test", program: "env", steer: hisyocode_core::agent::acp::AcpSteer::None,
                resume_method: Some("session/load"), images: false, fork: false, rate_limits: false, fixed_args: Vec::new(),
                args: |params| vec![
                    format!("MOCK_LOG={}", params.cwd.join("wire.jsonl").display()),
                    "python3".into(), "-u".into(),
                    concat!(env!("CARGO_MANIFEST_DIR"), "/../core/tests/fixtures/acp/mock-acp.py").into(),
                ],
            })),
        ])));
        let supervisor = root.live.supervisor_handle().unwrap();
        event_replay::persist_supervised(home.clone(), &supervisor);
        let (tx, events) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |record| { let _ = tx.send(record.event.clone()); }));
        supervisor.start_reserved(&provider, StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: home.clone(), additional_folders: Vec::new(), model: None, effort: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None,
            location: Location::Native,
        }, thread.clone()).unwrap();
        root.composer.set_draft("ignore cancel");
        root.schedule_local_send("ignore cancel".into(), Vec::new(), false, None, false).unwrap();
        expect_event(&events, |event| matches!(event, AgentEvent::Delta { .. }));
        root.live.refresh();
        root.queue.enqueue(key.clone(), "finish immediately", 1).unwrap();
        assert!(!root.try_start_queue_send(&key).unwrap());
        assert_eq!(root.refresh.queue_flush_skips[&key].1, "send_in_flight");
        root.dispatch("thread.interrupt").unwrap();

        let deadline = Instant::now() + Duration::from_secs(30);
        while !root.thread_controls.is_empty() {
            root.finish_thread_controls();
            assert!(Instant::now() < deadline, "ACP interrupt did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
        expect_event(&events, |event| matches!(event, AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted, ..
        }));
        expect_event(&events, |event| event == (AgentEvent::Status { status: RunStatus::Idle }));
        expect_event(&events, |event| matches!(event, AgentEvent::Started { native_session_id, .. }
            if native_session_id == "sess-1"));
        assert_eq!(supervisor.status(&thread), Some(SessionStatus::Idle));
        let replay = event_replay::replay(&home, &thread.0).unwrap();
        assert_eq!(replay.turns.last().unwrap().status, TurnStatus::Interrupted);
        root.list.set_detail(replay);
        root.live.refresh();
        assert!(root.progress_turn().is_none());
        assert_eq!(root.sidebar_row_status(&key), RowStatus::Completed);

        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.flush_queue_background(cx);
            assert!(root.refresh.queue_sending.contains_key(&key));
            wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
            assert!(!root.thread_send_pending(&key));
            assert!(root.last_error.is_none());
        });
        expect_event(&events, |event| matches!(event, AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Completed, ..
        }));
        let wire: Vec<serde_json::Value> = std::fs::read_to_string(home.join("wire.jsonl")).unwrap()
            .lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let pids: Vec<_> = wire.iter().filter(|row| row["method"] == "initialize")
            .map(|row| row["mock_pid"].as_u64().unwrap() as u32).collect();
        assert_eq!(pids.len(), 2);
        assert_ne!(pids[0], pids[1]);
        assert!(!hisyocode_core::sys::pid_alive(pids[0]));
        assert!(wire.iter().any(|row| row["method"] == "session/cancel" && row["mock_pid"] == pids[0]));
        assert!(wire.iter().any(|row| row["method"] == "session/load"
            && row["mock_pid"] == pids[1] && row["params"]["sessionId"] == "sess-1"));
        let prompts: Vec<_> = wire.iter().filter(|row| row["method"] == "session/prompt")
            .map(|row| (row["mock_pid"].as_u64().unwrap() as u32,
                row["params"]["prompt"][0]["text"].as_str().unwrap())).collect();
        assert_eq!(prompts, [(pids[0], "ignore cancel"), (pids[1], "finish immediately")]);
        // Join the event pump before removing the history it persists.
        supervisor.forget(&thread).unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn selecting_a_stopped_codex_thread_reconnects_with_its_saved_permission(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::session::PermissionMode;

        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("native-codex");
        script.provider_id = Some("codex".into());
        let live = LivePanel::fake(script);
        let supervisor = live.supervisor_handle().unwrap();
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let thread = supervisor.start(&ProviderId("codex".into()), StartParams {
            project: None,
            cwd: home.path().to_owned(), location: Location::Native, additional_folders: Vec::new(),
            model: None, initial_prompt: Some("start".into()), resume_native_id: None,
            fork_from_native_id: None, permission_mode: PermissionMode::FullAccess,
            side_session: false, effort: None, account_profile: None, service_tier: None,
        }).unwrap();
        supervisor.forget(&thread).unwrap();

        // An external connector can reopen the thread in manual mode.
        let saved = event_replay::replay(home.path(), &thread.0).unwrap();
        let (params, seq) = event_replay::owned_start_params(
            home.path(), &thread, &saved, PermissionMode::Supervised, &Default::default(), true,
        ).unwrap();
        supervisor.resume_owned(&ProviderId("codex".into()), params, thread.clone(), seq).unwrap();
        let (events, stopped) = mpsc::channel();
        let target = thread.clone();
        let subscription = supervisor.subscribe(Arc::new(move |event| {
            if event.thread_id == target {
                let _ = events.send(event.event.clone());
            }
        }));
        let hibernated = supervisor.hibernate_idle(u64::MAX, 1, &[]).unwrap();
        assert_eq!(hibernated, [thread.clone()]);
        expect_event(&stopped, |event| matches!(event, AgentEvent::Exited { .. }));
        supervisor.unsubscribe(subscription);

        let mut root = RootView::new();
        root.live = live;
        root.refresh.home = Some(home.path().to_owned());
        root.sidebar.store = threads::MetaStore::load(home.path()).unwrap();
        root.list = session_list::load_owned(home.path(), None);
        root.list.select(0);
        let key = ThreadKey::for_runtime("codex", &thread.0);
        root.ops.hibernated.extend(hibernated.iter().map(|id| ThreadKey::for_runtime("codex", &id.0)));

        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.reconnect_selected_acp(cx);
            assert!(root.refresh.reconnecting.contains_key(&key));
            wait_agent_jobs(root);
            let supervisor = root.live.supervisor_handle().unwrap();
            let (_, params, _) = supervisor.start_meta(&thread).unwrap();
            assert_eq!(params.resume_native_id.as_deref(), Some("native-codex"));
            assert_eq!(params.permission_mode, PermissionMode::FullAccess);
        });
    }

    #[gpui::test]
    fn queue_flush_sends_a_composer_draft_queued_during_reconnect(cx: &mut gpui::TestAppContext) {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        let home = super::super::tests::temp_home("queue-reconnect");
        event_replay::persist(&home, &ThreadEvent {
            thread_id: ThreadId(THREAD.into()),
            seq: 1,
            at_ms: 1,
            event: AgentEvent::Started { native_session_id: "native-agy".into(), model: "fake".into() },
        }, Some(&MetaHint {
            agent: "agy".into(),
            cwd: Some(home.display().to_string()),
            ..Default::default()
        })).unwrap();
        root.refresh.home = Some(home.clone());
        root.list.reconnectable.insert(key.clone());
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.reconnect_selected_acp(cx);
            root.composer.set_draft(MESSAGE);
            root.dispatch("composer.send").unwrap();
            root.flush_queue_background(cx);
            assert!(root.refresh.queue_sending.is_empty());
            assert_eq!(root.queue.list(&key)[0].text, MESSAGE);
            assert_eq!(root.refresh.queue_flush_skips[&key].1, "reconnecting");

            wait_agent_jobs(root);
            assert!(!root.refresh.reconnecting.contains_key(&key));
            root.flush_queue_background(cx);
            wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
            assert!(!root.refresh.queue_flush_skips.contains_key(&key));
        });
        expect_prompt(&events);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn failed_reconnect_releases_the_original_thread_after_switching(cx: &mut gpui::TestAppContext) {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        let home = super::super::tests::temp_home("queue-reconnect-fail");
        std::fs::create_dir_all(&home).unwrap();
        root.refresh.home = Some(home.clone());
        root.list.reconnectable.insert(key.clone());
        root.list.sessions.push(super::super::test_session("other", "other", TurnStatus::Completed));
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.reconnect_selected_acp(cx);
            assert!(root.refresh.reconnecting.contains_key(&key));
            root.composer.set_draft(MESSAGE);
            root.dispatch("composer.send").unwrap();
            root.list.select(1);
            wait_agent_jobs(root);
            assert!(root.can_reconnect_acp(&key));
            assert!(root.last_error.is_none());

            resume(root);
            root.flush_queue_background(cx);
            wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
        });
        expect_prompt(&events);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn missing_worker_result_releases_composer_send_and_reconnect() {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        resume(&root);

        let (send_done, send_result) = mpsc::channel();
        root.sending_threads.insert(key.clone(), ComposerSend {
            job: ThreadJob(send_result),
            draft: Some(PromptStash { draft: String::new(), attachments: Vec::new() }),
            pending: None, open_new: false, diff_prompt: None,
        });
        root.refresh.reconnecting.insert(key.clone(), ThreadJob::spawn("test-reconnect", || {
            panic!("reconnect worker panicked");
        }).unwrap());
        drop(send_done);

        wait_agent_jobs(&mut root);
        assert!(!root.thread_send_pending(&key));
        assert!(!root.refresh.reconnecting.contains_key(&key));
        assert_eq!(root.shown_error().map(String::as_str), Some("処理結果を受け取れません"));
        root.composer.set_draft(MESSAGE);
        root.dispatch("composer.send").unwrap();
        wait_agent_jobs(&mut root);
        assert!(root.queue.list(&key).is_empty());
        expect_prompt(&events);
    }

    #[test]
    fn antigravity_composer_send_now_bypasses_cache_compaction() {
        for initial_mode in ["now", "queue"] {
            let mut row = super::super::test_session(THREAD, "cache compaction", TurnStatus::Completed);
            row.agent = AgentKind::Other("agy".into());
            row.context = Some(hisyocode_core::session::ContextWindow {
                used: 250_000, max: Some(400_000), auto_compact_threshold: None,
            });
            row.turns[0].completed_at = Some(1);
            row.turns[0].usage = Some(Default::default());
            let mut script = FakeScript::new("native-agy");
            script.provider_id = Some("agy".into());
            script.rules.push(FakeRule {
                text: "/compact".into(),
                events: vec![AgentEvent::TurnStarted { turn_id: "compact".into() }],
            });
            let mut root = RootView::with_sessions(vec![row]);
            root.live = LivePanel::fake(script);
            root.list.select(0);
            root.desktop_services = true;
            root.fill.prefs.cache_compact.antigravity_enabled = true;
            let key = root.selected_key().unwrap();
            root.queue.enqueue(key.clone(), "existing queue item", 1).unwrap();
            let supervisor = root.live.supervisor_handle().unwrap();
            let (tx, events) = mpsc::channel();
            supervisor.subscribe(Arc::new(move |event| { let _ = tx.send(event.event.clone()); }));
            let thread = resume(&root);

            root.composer.send_mode = initial_mode.into();
            root.composer.set_draft(MESSAGE);
            root.dispatch("composer.send").unwrap();
            if initial_mode == "queue" {
                expect_event(&events, |event| matches!(event, AgentEvent::TurnStarted { turn_id } if turn_id == "compact"));
                assert!(root.thread_send_pending(&key));
                root.list.selected_session_mut().unwrap().compacting_since = Some(1);

                root.composer.send_mode = "now".into();
                root.composer.set_draft("follow-up during compaction");
                root.dispatch("composer.send").unwrap();
                let (_, steer) = root.local_jobs.pop().unwrap();
                steer().unwrap()(&mut root).unwrap();
                expect_event(&events, |event| matches!(event,
                    AgentEvent::Warning { message } if message == "follow-up during compaction"));
                assert!(root.thread_send_pending(&key));
                assert_eq!(supervisor.status(&thread), Some(SessionStatus::Running));
                supervisor.interrupt(&thread).unwrap();
            }

            expect_prompt(&events);
            wait_agent_jobs(&mut root);
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["existing queue item"]);
        }
    }

    #[gpui::test]
    fn composer_queues_click_and_enter_while_waiting_for_acceptance(cx: &mut gpui::TestAppContext) {
        let (mut root, key, _) = queued_root(TurnStatus::Running);
        let (send_done, send_result) = mpsc::channel();
        root.sending_threads.insert(key.clone(), ComposerSend {
            job: ThreadJob(send_result),
            draft: Some(PromptStash { draft: MESSAGE.into(), attachments: Vec::new() }),
            pending: None, open_new: false, diff_prompt: None,
        });
        root.composer.set_draft("次の依頼");
        let (view, cx) = cx.add_window_view(|window, cx| {
            root.focus_composer();
            root.ensure_focus(cx).focus(window);
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let button = cx.debug_bounds("composer-send").unwrap();
        cx.simulate_click(button.center(), gpui::Modifiers::default());
        cx.simulate_keystrokes("enter ctrl-enter ctrl-shift-enter");
        view.update(cx, |root, cx| {
            assert!(root.thread_send_pending(&key));
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["次の依頼"]);
            assert!(!root.new_thread.open);
            assert!(root.last_error.is_none());
            send_done.send(Ok((super::super::AcceptedPrompt { text: MESSAGE.into(), at: Instant::now() }, None))).unwrap();
            assert!(root.poll_agent_jobs());
            assert!(!root.thread_send_pending(&key));
            cx.notify();
        });
        view.read_with(cx, |root, _| {
            assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["次の依頼"]);
        });
    }

    #[gpui::test]
    fn composer_send_queues_while_an_existing_send_is_pending(cx: &mut gpui::TestAppContext) {
        let (mut root, key, _) = queued_root_with(TurnStatus::Running, true);
        resume(&root);
        let (release, blocked) = mpsc::channel();
        root.sending_threads.insert(key.clone(), ComposerSend {
            job: ThreadJob::spawn("composer.send.blocked", move || {
                blocked.recv().unwrap();
                Ok((super::super::AcceptedPrompt { text: MESSAGE.into(), at: Instant::now() }, None))
            }).unwrap(),
            draft: None,
            pending: None,
            open_new: false,
            diff_prompt: None,
        });

        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.composer.set_draft("次の依頼");
            root.dispatch("composer.send").unwrap();
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["次の依頼"]);
            assert!(root.queue.list(&key)[0].front, "すぐ送るの文は作業中でも送る");
            root.composer.send_mode = "queue".into();
            root.composer.set_draft("あとで");
            root.dispatch("composer.send").unwrap();
            let items = root.queue.list(&key);
            assert_eq!(items.iter().map(|item| (item.text.as_str(), item.front)).collect::<Vec<_>>(),
                [("次の依頼", true), ("あとで", false)]);
            root.flush_queue_background(cx);
            assert_eq!(root.refresh.queue_flush_skips.get(&key).map(|(_, reason)| *reason), Some("send_in_flight"));

            release.send(()).unwrap();
            wait_agent_jobs(root);
            root.flush_queue_background(cx);
            assert_ne!(root.refresh.queue_flush_skips.get(&key).map(|(_, reason)| *reason), Some("send_in_flight"));
        });
    }

    #[test]
    fn queue_items_with_transcript_bubbles_are_marked_for_hiding() {
        let (mut root, key, _) = queued_root(TurnStatus::Completed);
        let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
        let (release, blocked) = mpsc::channel();
        root.refresh.queue_sending.insert(key.clone(), PendingQueueSend {
            item: item.clone(),
            job: ThreadJob::spawn("queue.transcript.blocked", move || {
                blocked.recv().unwrap();
                Ok(QueueDelivery::Sent(None))
            }).unwrap(),
            pending: Some(123),
        });
        assert!(root.refresh.queue_item_sending(&item.id));
        assert!(root.refresh.queue_item_shown_in_transcript(&item.id));
        assert!(!root.refresh.queue_item_shown_in_transcript("another-item"));
        release.send(()).unwrap();
    }

    #[test]
    fn accepted_prompt_releases_send_before_turn_completion_and_skips_recent_duplicates() {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        let thread = resume(&root);
        let supervisor = root.live.supervisor_handle().unwrap();
        root.focus_composer();
        root.composer.set_draft("working");
        root.handle_key("enter").unwrap();
        assert!(root.composer.draft.is_empty());
        assert!(root.pending_prompts.contains_key(&key));
        expect_event(&events, |event| matches!(event, AgentEvent::Approval { .. }));
        assert!(supervisor.status(&thread).is_some_and(queue_thread_busy));

        // Wait for the actual worker reply, but leave it for the next input event to apply.
        let send = root.sending_threads.get_mut(&key).unwrap();
        let accepted = send.job.0.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
        let (done, result) = mpsc::channel();
        done.send(Ok(accepted)).unwrap();
        send.job = ThreadJob(result);
        root.composer.set_draft(" working ");
        root.handle_key("enter").unwrap();
        assert!(!root.thread_send_pending(&key));
        assert!(supervisor.status(&thread).is_some_and(queue_thread_busy));
        assert!(root.queue.list(&key).is_empty());
        assert_eq!(root.composer.draft, " working ");

        root.composer.set_draft(MESSAGE);
        root.handle_key("enter").unwrap();
        assert_eq!(root.queue.list(&key)[0].text, MESSAGE);
        root.recent_sent_prompts.get_mut(&key).unwrap().at -= super::super::DUPLICATE_QUEUE_WINDOW;
        root.composer.set_draft("working");
        root.handle_key("enter").unwrap();
        assert_eq!(root.queue.list(&key)[1].text, "working");
    }

    #[test]
    fn missing_queue_worker_result_preserves_the_item_and_allows_manual_resend() {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        resume(&root);
        let item = root.queue.enqueue(key.clone(), MESSAGE, 1).unwrap();
        root.refresh.queue_sending.insert(key.clone(), PendingQueueSend {
            item: item.clone(),
            job: ThreadJob::spawn("test-queue", || panic!("queue worker panicked")).unwrap(),
            pending: None,
        });
        wait_agent_jobs(&mut root);
        assert!(!root.thread_send_pending(&key));
        assert!(root.queue.threads[&key].held);
        assert_eq!(root.queue.list(&key).as_slice(), std::slice::from_ref(&item));
        root.queue_selected = Some(item.id);
        root.dispatch("queue.sendNow").unwrap();
        wait_agent_jobs(&mut root);
        assert!(root.queue.list(&key).is_empty());
        expect_prompt(&events);
    }

    #[test]
    fn send_errors_clear_jobs_and_preserve_the_draft_and_queue_item() {
        let (mut root, key, _) = queued_root(TurnStatus::Completed);
        let item = root.queue.enqueue(key.clone(), "/goal", 1).unwrap();
        assert!(root.try_start_queue_send(&key).is_err()); // No active provider for the slash command.
        assert!(!root.thread_send_pending(&key));
        assert_eq!(root.queue.list(&key).as_slice(), std::slice::from_ref(&item));

        resume(&root);
        root.composer.set_draft("/goal");
        root.dispatch("composer.send").unwrap();
        wait_agent_jobs(&mut root);
        assert!(root.shown_error().is_some());
        assert_eq!(root.composer.draft, "/goal");
        assert!(!root.thread_send_pending(&key));

        root.queue_selected = Some(item.id.clone());
        root.dispatch("queue.sendNow").unwrap();
        wait_agent_jobs(&mut root);
        assert!(root.shown_error().is_some());
        assert!(!root.thread_send_pending(&key));
        assert_eq!(root.queue.list(&key), [item]);
        assert!(root.queue.threads[&key].held);
    }

    #[gpui::test]
    fn rejected_composer_prompt_removes_the_bubble_and_restores_the_draft(cx: &mut gpui::TestAppContext) {
        let (mut root, key, _) = queued_root(TurnStatus::Completed);
        resume(&root);
        // The fake live session rejects non-default turn options.
        root.turn_options.insert(key.clone(), TurnOptions { effort: Some("high".into()), ..Default::default() });
        let home = super::super::tests::temp_home("rejected-prompt");
        std::fs::create_dir_all(&home).unwrap();
        let attachment = home.join("prompt.txt");
        std::fs::write(&attachment, "draft attachment").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| root);
        view.update(cx, |root, cx| {
            root.composer.set_draft(MESSAGE);
            root.composer.attach(&attachment).unwrap();
            root.dispatch("composer.send").unwrap();
            assert!(root.composer.draft.is_empty());
            assert!(root.composer.attachments.is_empty());
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("pending-user-message").is_some());
        view.update(cx, |root, cx| {
            wait_agent_jobs(root);
            assert_eq!(root.composer.draft, MESSAGE);
            assert_eq!(root.composer.attachments[0].path, attachment);
            assert!(!root.pending_prompts.contains_key(&key));
            assert_eq!(root.shown_error().map(String::as_str), Some("この操作に未対応"));
            assert!(!root.poll_agent_jobs());
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("conversation-error-close").is_some());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn send_errors_stay_on_their_thread_until_a_send_succeeds() {
        let (mut root, key, _) = queued_root(TurnStatus::Completed);
        let other = super::super::test_session("h-other", "other", TurnStatus::Completed);
        let other_key = ThreadKey::of(&other);
        root.list.push(other);
        resume(&root);
        // The fake live session rejects non-default turn options.
        root.turn_options.insert(key.clone(), TurnOptions { effort: Some("high".into()), ..Default::default() });
        root.composer.set_draft(MESSAGE);
        root.dispatch("composer.send").unwrap();
        wait_agent_jobs(&mut root);
        assert_eq!(root.shown_error().map(String::as_str), Some("この操作に未対応"));
        assert!(root.last_error.is_none());

        root.select_key(&other_key);
        assert!(root.shown_error().is_none());
        root.select_key(&key);
        assert_eq!(root.shown_error().map(String::as_str), Some("この操作に未対応"));

        // A send that fails before reaching the agent belongs to the thread too.
        root.project_git.switching = true;
        root.composer.set_draft(MESSAGE);
        assert_eq!(root.dispatch("composer.send").unwrap_err(), "ブランチを切り替え中");
        assert_eq!(root.shown_error().map(String::as_str), Some("ブランチを切り替え中"));
        root.select_key(&other_key);
        assert!(root.shown_error().is_none());
        root.select_key(&key);
        root.project_git.switching = false;

        // A send that succeeds later clears the thread's earlier failure.
        root.turn_options.remove(&key);
        root.composer.set_draft(MESSAGE);
        root.dispatch("composer.send").unwrap();
        root.thread_errors.insert(key.clone(), "前の失敗".into());
        wait_agent_jobs(&mut root);
        assert!(root.shown_error().is_none());
        assert!(root.thread_errors.is_empty());
    }

    #[test]
    fn switching_threads_dismisses_old_banners_and_ignores_background_announcements() {
        let (mut root, key, _) = queued_root(TurnStatus::Completed);
        let other = super::super::test_session("h-other", "other", TurnStatus::Completed);
        let other_key = ThreadKey::of(&other);
        root.list.push(other);
        root.last_error = Some("ファイルではありません".into());
        root.expanded_error = root.last_error.clone();
        root.fill.note("前の操作結果");
        root.fill.announce(hisyocode_core::announce::sent());

        root.select_key(&key);
        assert!(root.shown_error().is_some());
        assert!(root.fill.status.is_some());
        root.select_key(&other_key);
        assert!(root.shown_error().is_none());
        assert!(root.expanded_error.is_none());
        assert!(root.fill.status.is_none());
        assert!(root.fill.announcement.is_none());

        root.thread_failed(Some(key.clone()), "前のスレッドで失敗".into()).unwrap();
        assert!(root.shown_error().is_none());
        assert!(root.fill.announcement.is_none());
        root.select_key(&key);
        assert_eq!(root.shown_error().map(String::as_str), Some("前のスレッドで失敗"));
    }

    #[test]
    fn closing_the_banner_dismisses_the_thread_error_first() {
        let (mut root, key, _) = queued_root(TurnStatus::Completed);
        root.last_error = Some("全体のエラー".into());
        root.thread_errors.insert(key.clone(), "スレッドのエラー".into());
        assert_eq!(root.shown_error().map(String::as_str), Some("スレッドのエラー"));
        root.dismiss_shown_error();
        assert_eq!(root.shown_error().map(String::as_str), Some("全体のエラー"));
        root.dismiss_shown_error();
        assert!(root.shown_error().is_none());
    }

    #[gpui::test]
    fn thread_job_spawn_notifying_wakes_poll_immediately(cx: &mut gpui::TestAppContext) {
        let wakeup = Arc::new(super::super::terminal_worker::Wakeup::default());
        let waiter = wakeup.clone();
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_flag = finished.clone();
        let (release, gate) = mpsc::channel::<()>();
        let job = ThreadJob::spawn_notifying("test.wakeup", Some(wakeup), move || {
            let _ = gate.recv();
            Ok(42usize)
        }).unwrap();
        cx.spawn(async move |_| {
            assert!(waiter.wait().await);
            done_flag.store(true, std::sync::atomic::Ordering::Release);
        }).detach();
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !finished.load(std::sync::atomic::Ordering::Acquire) {
            cx.run_until_parked();
            assert!(Instant::now() < deadline, "wakeup did not fire");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(job.poll(), Some(Ok(42)));
    }

    #[test]
    fn dedicated_queue_worker_saves_without_waiting_for_blocked_file_worker() {
        let home = tempfile::tempdir().unwrap();
        let mut root = RootView::new();
        root.start_state_writer(home.path().to_owned());
        let (entered, file_started) = mpsc::channel::<()>();
        let (release, file_gate) = mpsc::channel::<()>();
        root.save_state_file("test.stall", move || {
            let _ = entered.send(());
            let _ = file_gate.recv();
            Ok(())
        }).unwrap();
        file_started.recv_timeout(Duration::from_secs(2)).unwrap();

        let key = ThreadKey("codex/nonblock-queue".into());
        let started = Instant::now();
        let first = root.enqueue_queue_prompt(key.clone(), "first non-blocking", Vec::new(), 1).unwrap();
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(root.queue.list(&key), [first]);

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if QueueStore::load(home.path()).unwrap().list(&key).len() == 1 {
                break;
            }
            assert!(Instant::now() < deadline, "dedicated queue worker did not save while file worker was stalled");
            std::thread::sleep(Duration::from_millis(2));
        }

        root.enqueue_queue_prompt(key.clone(), "second non-blocking", Vec::new(), 2).unwrap();
        release.send(()).unwrap();
        drop(root);
        let saved = QueueStore::load(home.path()).unwrap();
        assert_eq!(saved.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), [
            "first non-blocking",
            "second non-blocking",
        ]);
    }

    #[test]
    fn just_do_and_schedule_local_send_do_not_block_when_send_is_pending() {
        let (mut root, key, events) = queued_root(TurnStatus::Completed);
        resume(&root);
        let (release, gate) = mpsc::channel::<()>();
        root.sending_threads.insert(key.clone(), ComposerSend {
            job: ThreadJob::spawn("test.blocked.send", move || {
                let _ = gate.recv();
                Ok((super::super::AcceptedPrompt { text: "first".into(), at: Instant::now() }, None))
            }).unwrap(),
            draft: None,
            pending: None,
            open_new: false,
            diff_prompt: None,
        });
        assert!(root.thread_send_pending(&key));

        root.dispatch("composer.justDo").unwrap();
        assert_eq!(
            root.queue.list(&key).iter().map(|item| item.text.as_str()).collect::<Vec<_>>(),
            ["確認はいらない。止まったところからそのまま進めて"],
        );
        root.queue.remove(&root.queue.list(&key)[0].id.clone()).unwrap();

        root.composer.set_draft(MESSAGE);
        root.schedule_local_send(MESSAGE.into(), Vec::new(), false, None, false).unwrap();
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.queued_local_sends.get(&key).map(VecDeque::len), Some(1));
        assert!(root.pending_prompts.contains_key(&key));

        release.send(()).unwrap();
        wait_agent_jobs(&mut root);
        assert!(root.queued_local_sends.is_empty());
        assert!(!root.thread_send_pending(&key));
        expect_prompt(&events);
    }

    #[gpui::test]
    fn composer_shows_clickable_stop_button_while_running_even_when_send_pending(cx: &mut gpui::TestAppContext) {
        let mut script = FakeScript::new("running-stop");
        script.provider_id = Some("codex".into());
        script.capabilities.interrupt = true;
        script.rules.push(FakeRule {
            text: "working".into(),
            events: vec![AgentEvent::TurnStarted { turn_id: "active-turn".into() }],
        });
        let mut live = LivePanel::fake(script);
        live.cwd = "/tmp/example".into();
        let thread = live.start().unwrap();
        let supervisor = live.supervisor_handle().unwrap();
        let (tx, events) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |record| { let _ = tx.send(record.event.clone()); }));
        supervisor.send(&thread, "working").unwrap();
        expect_event(&events, |event| matches!(event, AgentEvent::TurnStarted { .. }));
        live.refresh();

        let session = super::super::test_session(&thread.0, "Running stop", TurnStatus::Running);
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.live = live;
        root.list.select(0);
        let (release, gate) = mpsc::channel::<()>();
        root.sending_threads.insert(key.clone(), ComposerSend {
            job: ThreadJob::spawn("test.pending", move || {
                let _ = gate.recv();
                Ok((super::super::AcceptedPrompt { text: "sent".into(), at: Instant::now() }, None))
            }).unwrap(),
            draft: None,
            pending: None,
            open_new: false,
            diff_prompt: None,
        });

        let (view, cx) = cx.add_window_view(|_, _| root);
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("composer-send-pending").is_none());
        let button = cx.debug_bounds("composer-send").unwrap();
        cx.simulate_click(button.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            assert!(root.thread_controls.contains_key(&(thread.0.clone(), false)));
        });
        let _ = release.send(());
    }
}

#[cfg(test)]
mod owned_watch_tests {
    use super::*;
    use super::super::tests::session;
    use hisyocode_core::agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent};
    use hisyocode_core::event_replay::{self, MetaHint};
    use hisyocode_core::prlink::{LinkKind, PrLink, PrState};
    use std::io::Write;
    use std::time::Duration;

    fn owned_event(id: &str, seq: u64, event: AgentEvent) -> ThreadEvent {
        ThreadEvent { thread_id: ThreadId(id.into()), seq, at_ms: seq, event }
    }

    fn seed_owned_thread(home: &Path, id: &str) {
        event_replay::persist(home, &owned_event(id, 1, AgentEvent::TurnStarted {
            turn_id: "turn".into(),
        }), Some(&MetaHint {
            agent: "claude".into(), title: Some(id.into()), ..Default::default()
        })).unwrap();
    }

    #[gpui::test]
    fn thread_updates_do_not_reload_the_data_settings(cx: &mut gpui::TestAppContext) {
        let view = cx.new(|_| RootView::with_sessions(Vec::new()));
        view.update(cx, |root, _| {
            root.settings.open = true;
            root.settings.select_page(crate::settings::Page::Data);
            let before = root.settings_request();
            root.refresh.revision += 1;
            assert!(root.settings_request() == before);
        });
    }

    #[gpui::test]
    fn storage_is_measured_when_opened_and_after_a_cleanup(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(Vec::new());
            root.refresh.home = Some(home.path().to_owned());
            root.settings.open = true;
            root.settings.select_page(crate::settings::Page::Data);
            root
        });
        let read = |cx: &mut gpui::TestAppContext| {
            view.update(cx, |root, cx| root.refresh_frame(cx));
            cx.run_until_parked();
            view.read_with(cx, |root, _| root.refresh.frame.settings.measured.as_ref().unwrap().storage[0].1.clone())
        };
        let first = read(cx);
        view.update(cx, |root, _| {
            root.refresh.revision += 1;
            root.usage_page.data_revision += 1;
        });
        assert!(Arc::ptr_eq(&first, &read(cx)));
        view.update(cx, |root, _| root.settings.data_generation += 1);
        assert!(!Arc::ptr_eq(&first, &read(cx)));
    }

    #[gpui::test]
    fn a_failed_account_read_keeps_the_settings_choices(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let profiles = home.path().join(".hisyocode/codex-profiles");
        std::fs::create_dir_all(profiles.join("work")).unwrap();
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(Vec::new());
            root.refresh.home = Some(home.path().to_owned());
            root.settings.open = true;
            root.settings.select_page(crate::settings::Page::Providers);
            root
        });
        let read = |cx: &mut gpui::TestAppContext| {
            view.update(cx, |root, cx| root.refresh_frame(cx));
            cx.run_until_parked();
            view.read_with(cx, |root, _| root.refresh.frame.accounts.get("codex").cloned())
        };
        assert_eq!(read(cx), Some(vec!["work".to_owned()]));
        std::fs::remove_dir_all(&profiles).unwrap();
        std::fs::write(&profiles, "").unwrap();
        assert_eq!(read(cx), Some(vec!["work".to_owned()]));
        std::fs::remove_file(&profiles).unwrap();
        assert_eq!(read(cx), Some(Vec::new()));
    }

    #[gpui::test]
    fn model_picker_loads_preferences_while_the_settings_frame_is_busy(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let view = cx.new(|_| {
            let mut root = RootView::new();
            root.refresh.home = Some(home.path().to_owned());
            root.refresh.frame_busy = true;
            root.open_model_picker();
            root
        });
        view.update(cx, |root, cx| root.sync_settings_data(cx));
        cx.run_until_parked();
        view.update(cx, |root, _| {
            assert!(root.refresh.frame_busy);
            assert_eq!(
                root.refresh.frame.model_prefs.as_ref().map(|(generation, _)| *generation),
                Some(root.settings.data_generation),
            );
        });
    }

    #[gpui::test]
    fn returning_to_owned_thread_while_another_detail_loads_restores_its_body(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let a_id = "h-return-a";
        let b_id = "h-return-b";
        for id in [a_id, b_id] {
            seed_owned_thread(home.path(), id);
            event_replay::append(home.path(), &owned_event(id, 2, AgentEvent::Item {
                turn_id: "turn".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: id.into(), exit_code: None, outcome: None,
            })).unwrap();
        }
        event_replay::append(home.path(), &owned_event(b_id, 3, AgentEvent::Attachment {
            path: "input.png".into(),
        })).unwrap();
        let mut root = RootView::new();
        root.load_phone_test_home(home.path().to_owned());
        let key = |id| ThreadKey::of(root.list.sessions.iter().find(|session| session.id.0 == id).unwrap());
        let (a, b) = (key(a_id), key(b_id));
        root.desktop_services = true;
        root.select_key(&a);
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| root.refresh_detail(cx));
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert!(root.list.selected_detail().is_some());
            root.select_key(&b);
            root.refresh_detail(cx);
            assert!(root.refresh.detail_busy);
            assert!(root.list.selected_session().unwrap().turns[0].items.iter()
                .any(|item| matches!(item, TurnItem::Attachment { .. })));
            let _ = root.render_detail(px(800.), cx);
            assert!(root.presented_transcript.is_none(), "sidebar summary rendered as history");
            root.select_key(&a);
            root.refresh_detail(cx);
            assert!(root.refresh.detail_busy);
            let detail = root.list.selected_detail().unwrap();
            assert_eq!(detail.turns[0].items, [TurnItem::UserMessage { text: a_id.into() }]);
            assert!(root.owned_transcript_plan(detail).is_some());
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            let detail = root.list.selected_detail().unwrap();
            assert_eq!(detail.id.0, a_id);
            assert_eq!(detail.turns[0].items, [TurnItem::UserMessage { text: a_id.into() }]);
            let cache = root.refresh.owned_watcher.as_ref().unwrap().histories.lock().unwrap();
            assert_eq!(cache.selected.as_deref(), Some(a_id));
        });
        view.update(cx, |root, cx| {
            root.select_key(&b);
            root.refresh_detail(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert_eq!(root.list.selected_detail().unwrap().id.0, b_id);
            root.select_key(&a);
            root.refresh_detail(cx);
            assert!(root.refresh.detail_busy);
            assert_eq!(root.list.selected_detail().unwrap().turns[0].items,
                [TurnItem::UserMessage { text: a_id.into() }]);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn failed_owned_detail_does_not_retry_until_selection_or_revision_changes(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        for id in ["h-failed", "h-other"] {
            seed_owned_thread(home.path(), id);
        }
        let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        let initial = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let mut root = RootView::with_sessions(initial.sessions);
        root.list.select(root.list.sessions.iter().position(|session| session.id.0 == "h-failed").unwrap());
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        let failed_key = root.selected_key().unwrap();
        let log = hisyocode_core::events::log_path(home.path(), "h-failed").unwrap();
        std::fs::remove_file(log).unwrap();

        let view = cx.new(|_| root);
        view.update(cx, |root, cx| root.refresh_detail(cx));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert!(!root.refresh.detail_busy);
            assert_eq!(root.refresh.detail_failed, Some((failed_key.clone(), root.refresh.detail_source_revision)));
        });

        for _ in 0..4 {
            view.update(cx, |root, cx| root.refresh_detail(cx));
            cx.run_until_parked();
            view.read_with(cx, |root, _| {
                assert!(!root.refresh.detail_busy);
                assert!(root.refresh.detail_failed.is_some());
            });
        }

        view.update(cx, |root, cx| {
            let other = root.list.sessions.iter().position(|session| session.id.0 == "h-other").unwrap();
            root.list.select(other);
            root.refresh_detail(cx);
            assert!(root.refresh.detail_busy);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.list.selected_detail().unwrap().id.0, "h-other");
            assert!(root.refresh.detail_failed.is_none());
        });
    }

    #[gpui::test]
    fn changed_background_thread_invalidates_its_cached_usage(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let a_id = "h-usage-a";
        let b_id = "h-usage-b";
        seed_owned_thread(home.path(), a_id);
        seed_owned_thread(home.path(), b_id);
        event_replay::append(home.path(), &owned_event(a_id, 2, AgentEvent::Usage {
            usage: hisyocode_core::session::TokenUsage { input: 10, ..Default::default() },
        })).unwrap();
        let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        let initial = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let mut root = RootView::with_sessions(initial.sessions);
        let index = |root: &RootView, id: &str| root.list.sessions.iter().position(|session| session.id.0 == id).unwrap();
        root.list.select(index(&root, a_id));
        root.desktop_services = true;
        root.show_panel_tab(PanelTab::Diff);
        root.refresh.revision = 1;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        let a_key = root.selected_key().unwrap();
        let view = cx.new(|_| root);

        view.update(cx, |root, cx| root.refresh_detail(cx));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.refresh.usage_for(&a_key).unwrap().total.tokens.input, 10);
        });
        view.update(cx, |root, _| {
            root.list.select(index(root, b_id));
        });
        let revision = view.read_with(cx, |root, _| root.refresh.detail_source_revision);

        event_replay::append(home.path(), &owned_event(a_id, 3, AgentEvent::Usage {
            usage: hisyocode_core::session::TokenUsage { input: 25, ..Default::default() },
        })).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let ready = view.read_with(cx, |root, _| {
                root.refresh.owned_watcher.as_ref().unwrap().results.latest.lock().unwrap()
                    .as_ref().is_some_and(|update| update.changed.contains(&a_key))
            });
            if ready { break; }
            assert!(Instant::now() < deadline, "owned watcher did not publish A's usage update");
            std::thread::sleep(Duration::from_millis(5));
        }
        view.update(cx, |root, cx| root.poll_owned_list(cx));
        view.read_with(cx, |root, _| {
            assert_eq!(root.refresh.detail_source_revision, revision);
            assert!(root.refresh.usage_loaded.is_none());
            assert!(root.refresh.replay_usage.is_none());
        });

        view.update(cx, |root, cx| {
            root.list.select(index(root, a_id));
            root.refresh_detail(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.refresh.usage_for(&a_key).unwrap().total.tokens.input, 25);
        });
    }

    #[test]
    fn phone_loads_and_extends_the_shared_history() {
        let home = tempfile::tempdir().unwrap();
        let id = "h-phone-unloaded";
        seed_owned_thread(home.path(), id);
        event_replay::append(home.path(), &owned_event(id, 2, AgentEvent::TurnStarted {
            turn_id: "next".into(),
        })).unwrap();

        let mut root = RootView::new();
        root.load_phone_test_home(home.path().to_owned());
        let watcher = root.refresh.owned_watcher.as_ref().unwrap();
        let shared = watcher.histories.lock().unwrap().shared_replay(id).unwrap();
        shared.lock().unwrap().history = None;

        let read = root.phone_history().unwrap();
        let (session, count) = read(id, None, 25).unwrap();
        assert_eq!(count, 2);
        assert_eq!(session.turns.len(), count);

        // The page comes from the history that the watcher and the open conversation share.
        assert!(shared.lock().unwrap().history.as_ref().unwrap().is_loaded());
        event_replay::append(home.path(), &owned_event(id, 3, AgentEvent::TurnStarted {
            turn_id: "last".into(),
        })).unwrap();
        assert_eq!(read(id, None, 25).unwrap().1, 3);
    }

    fn agy_detail_fixture(home: &Path) -> RootView {
        use hisyocode_core::agent::TurnOutcome;

        let id = "h-agy";
        let native = "11111111-1111-4111-8111-111111111111";
        let hint = MetaHint {
            agent: "agy".into(), native_session_id: Some(native.into()), ..Default::default()
        };
        for turn in 0..hisyocode_core::event_replay::RECENT_TURNS + 2 {
            let turn_id = format!("turn-{turn}");
            let events = [
                AgentEvent::TurnStarted { turn_id: turn_id.clone() },
                AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: "message".into(), phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage, text: format!("agy-message-{turn}"),
                    exit_code: None, outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
            ];
            for (index, event) in events.into_iter().enumerate() {
                let event = owned_event(id, (turn * 3 + index + 1) as u64, event);
                if event.seq == 1 {
                    event_replay::persist(home, &event, Some(&hint)).unwrap();
                } else {
                    event_replay::append(home, &event).unwrap();
                }
            }
        }
        let logs = home.join(".gemini/antigravity-cli/brain").join(native).join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("transcript.jsonl"), concat!(
            r#"{"type":"PLANNER_RESPONSE","created_at":"2026-01-01T00:00:00Z","input_tokens":123}"#, "\n",
        )).unwrap();

        let watcher = OwnedWatcher::start(home.to_owned(), None).unwrap();
        let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let mut root = RootView::with_sessions(list.sessions);
        root.list.select(0);
        root.desktop_services = true;
        root.refresh.home = Some(home.to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root
    }

    fn hold_agy_usage_cache(
        root: &RootView,
    ) -> (mpsc::Sender<()>, std::thread::JoinHandle<bool>) {
        let agy = root.usage_page.agy.clone();
        let (locked, ready) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = agy.lock().unwrap();
            locked.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(5)).is_ok()
        });
        ready.recv_timeout(Duration::from_secs(30)).unwrap();
        (release, holder)
    }

    #[gpui::test]
    fn agy_detail_loads_while_usage_cache_is_locked(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let root = agy_detail_fixture(home.path());
        let key = root.selected_key().unwrap();
        let (release, holder) = hold_agy_usage_cache(&root);
        let view = cx.new(|_| root);
        let executor = cx.executor();
        // The GPUI test executor runs both tasks on one thread. Give detail its
        // turn before polling the usage task, which can block on this mutex.
        executor.deprioritize(*DETAIL_USAGE_TASK);
        view.update(cx, |root, cx| root.refresh_detail(cx));
        while !view.read_with(cx, |root, _| root.list.selected_detail().is_some()) {
            assert!(executor.tick(), "detail did not finish");
        }
        view.read_with(cx, |root, _| {
            let detail = root.list.selected_detail().unwrap();
            let last = hisyocode_core::event_replay::RECENT_TURNS + 1;
            assert_eq!(detail.turns.last().unwrap().items,
                [TurnItem::UserMessage { text: format!("agy-message-{last}") }]);
            assert!(root.refresh.usage_busy);
            assert!(root.refresh.usage_for(&key).is_none());
        });
        release.send(()).unwrap();
        assert!(holder.join().unwrap(), "usage lock timed out before detail finished");
        executor.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.refresh.usage_for(&key).unwrap().total.tokens.input, 123);
        });
    }

    #[gpui::test]
    fn agy_history_window_reload_keeps_usage_loaded(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let root = agy_detail_fixture(home.path());
        let key = root.selected_key().unwrap();
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| root.refresh_detail(cx));
        cx.run_until_parked();
        let (breakdown, checked) = view.read_with(cx, |root, _| {
            assert!(root.list.selected_detail().unwrap().turns[0].items.is_empty());
            (root.refresh.usage_for(&key).unwrap().clone(), root.refresh.agy_usage_checked)
        });

        let (release, holder) = view.read_with(cx, |root, _| hold_agy_usage_cache(root));
        view.update(cx, |root, cx| {
            root.request_history_window(0..1, cx);
            assert!(root.refresh.detail_busy);
            assert!(!root.refresh.usage_busy);
        });
        // Defer any wrongly scheduled usage task so a regression fails the
        // assertions without blocking this single-threaded test executor.
        let executor = cx.executor();
        executor.deprioritize(*DETAIL_USAGE_TASK);
        while view.read_with(cx, |root, _| root.refresh.detail_busy) {
            assert!(executor.tick(), "history window did not finish");
        }
        view.read_with(cx, |root, _| {
            let detail = root.list.selected_detail().unwrap();
            assert_eq!(detail.turns[0].items, [TurnItem::UserMessage { text: "agy-message-0".into() }]);
            assert!(!root.refresh.usage_busy);
            assert_eq!(root.refresh.agy_usage_checked, checked);
            assert!(Arc::ptr_eq(root.refresh.usage_for(&key).unwrap(), &breakdown));
        });
        release.send(()).unwrap();
        assert!(holder.join().unwrap(), "usage lock timed out before the history window finished");
    }

    #[test]
    fn owned_watcher_keeps_unchecked_entries_and_applies_creates_and_deletes() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        for id in ["h-updated", "h-kept"] {
            seed_owned_thread(home, id);
        }
        let watcher = OwnedWatcher::start(home.to_owned(), None).unwrap();
        let receive = || watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let initial = receive();
        assert_eq!(initial.sessions.len(), 2);
        // macOS は監視を始める直前に作ったファイルの通知を遅れて届ける。
        while watcher.results.recv_timeout(Duration::from_secs(1)).is_ok() {}
        let kept = initial.sessions.iter().find(|session| session.id.0 == "h-kept").unwrap();

        // A stat of the unchanged thread would see a mismatch and replace the entry.
        let kept_log = watcher.histories.lock().unwrap().entries.get_mut("h-kept").unwrap().stamp.log.take();
        assert!(kept_log.is_some());
        event_replay::append(home, &owned_event("h-updated", 2, AgentEvent::Title {
            title: "Updated".into(),
        })).unwrap();
        let updated = receive();
        assert_eq!(updated.sessions.len(), 2);
        assert_eq!(updated.sessions.iter().find(|session| session.id.0 == "h-kept"), Some(kept));
        assert_eq!(updated.sessions.iter().find(|session| session.id.0 == "h-updated").unwrap()
            .title.as_deref(), Some("Updated"));
        {
            let mut cache = watcher.histories.lock().unwrap();
            let kept = cache.entries.get_mut("h-kept").unwrap();
            assert!(kept.stamp.log.is_none());
            kept.stamp.log = kept_log;
        }

        let meta = event_replay::meta_path(home, "h-updated").unwrap();
        assert!(meta.exists());
        std::fs::remove_file(hisyocode_core::events::log_path(home, "h-updated").unwrap()).unwrap();
        assert!(meta.exists());
        let mut deleted = receive();
        if deleted.sessions.len() == 2 {
            deleted = receive();
        }
        assert_eq!(deleted.sessions.as_slice(), std::slice::from_ref(kept));

        event_replay::append(home, &owned_event("h-added", 1, AgentEvent::Title {
            title: "Added".into(),
        })).unwrap();
        let added = receive();
        assert_eq!(added.sessions.len(), 2);
        assert_eq!(added.sessions.iter().find(|session| session.id.0 == "h-added").unwrap()
            .title.as_deref(), Some("Added"));
    }

    #[test]
    fn resident_snapshot_changes_wake_owned_history_without_a_file_write() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript, StartParams, Supervisor};
        let home = tempfile::tempdir().unwrap();
        let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("runtime")))]);
        let thread = owner.reserve_thread_id().unwrap();
        seed_owned_thread(home.path(), thread.as_str());
        let log = hisyocode_core::events::log_path(home.path(), thread.as_str()).unwrap();
        let initial_bytes = std::fs::read(&log).unwrap();
        let target = owner.handle();
        let resident = Supervisor::resident(move |call, _| {
            call.apply(&target).map_err(|error| hisyocode_core::agent::AgentError::Io {
                message: error.to_string(),
            })
        }).unwrap();
        let watcher = OwnedWatcher::start(home.path().into(), Some(resident.handle())).unwrap();
        watcher.results.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(watcher.histories.lock().unwrap().entries[thread.as_str()].stamp.execution.is_none());
        owner.start_reserved(&ProviderId("fake".into()), StartParams {
            project: None, side_session: false, account_profile: None,
            cwd: home.path().into(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
            effort: None, service_tier: None, location: Default::default(),
        }, thread.clone()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while watcher.histories.lock().unwrap().entries[thread.as_str()].stamp.execution.is_none() {
            watcher.results.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
        }
        assert_eq!(std::fs::read(log).unwrap(), initial_bytes);
    }

    #[gpui::test]
    fn owned_updates_repaint_only_sidebar_until_the_selected_thread_changes(cx: &mut gpui::TestAppContext) {
        use crate::ui_diagnostics::measure_frame;
        use hisyocode_core::agent::{DeltaStream, TurnOutcome};

        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        seed_owned_thread(home, "h-selected");
        seed_owned_thread(home, "h-background");
        let watcher = OwnedWatcher::start(home.to_owned(), None).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.desktop_services = true;
            root.refresh.home = Some(home.to_owned());
            root.refresh.owned_watcher = Some(watcher);
            root
        });
        cx.simulate_resize(gpui::size(px(1600.), px(1000.)));
        let ready = |cx: &mut gpui::VisualTestContext| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !view.read_with(cx, |root, _| {
                root.refresh.owned_watcher.as_ref().unwrap().results.latest.lock().unwrap().is_some()
            }) {
                assert!(Instant::now() < deadline, "owned watcher did not publish the update");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        ready(cx);
        view.update(cx, |root, cx| {
            root.poll_owned_list(cx);
            let selected = root.list.sessions.iter().position(|session| session.id.0 == "h-selected").unwrap();
            root.list.select(selected);
            root.show_panel_tab(PanelTab::Diff);
            cx.notify();
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, app| window.draw(app).clear());
        let initial_spans = measure_frame(|| {
            draw(cx);
            cx.run_until_parked();
            draw(cx);
        });
        for name in ["render.sidebar", "render.transcript", "render.right_panel"] {
            assert!(initial_spans.iter().any(|&(span, _)| span == name), "{name}: {initial_spans:?}");
        }
        assert!(view.read_with(cx, |root, _| root.list.selected_detail().is_some()));
        let draw_update = |cx: &mut gpui::VisualTestContext| {
            ready(cx);
            measure_frame(|| {
                view.update(cx, |root, cx| root.poll_owned_list(cx));
                draw(cx);
                cx.run_until_parked();
                draw(cx);
            })
        };

        event_replay::append(home, &owned_event("h-background", 2, AgentEvent::Delta {
            turn_id: "turn".into(), item_id: "reasoning".into(),
            stream: DeltaStream::Reasoning, text: "Background update".into(),
        })).unwrap();
        let spans = draw_update(cx);
        assert!(spans.iter().any(|&(name, _)| name == "render.sidebar"), "{spans:?}");
        assert!(!spans.iter().any(|&(name, _)| name.starts_with("render.transcript")
            || name == "render.right_panel"), "{spans:?}");
        view.read_with(cx, |root, _| {
            assert_eq!(root.refresh.revision, 2);
            assert_eq!(root.sidebar_layout_cache.as_ref().unwrap().owned_revision.0, 2);
        });

        event_replay::append(home, &owned_event("h-selected", 2, AgentEvent::TurnCompleted {
            turn_id: "turn".into(), outcome: TurnOutcome::Completed,
        })).unwrap();
        let spans = draw_update(cx);
        assert!(spans.iter().any(|&(name, _)| name == "render.transcript"), "{spans:?}");
        view.read_with(cx, |root, _| {
            assert_eq!(root.list.selected_session().unwrap().turns.last().unwrap().status, TurnStatus::Completed);
        });
    }

    #[test]
    fn apply_pr_link_refresh_adds_pr_without_existing_metadata() {
        let mut root = RootView::with_sessions(vec![session("new-pr", "会話", TurnStatus::Completed)]);
        let key = ThreadKey::of(&root.list.sessions[0]);
        let before = threads::MetaStore::default();
        let mut after = before.clone();
        let link = PrLink {
            kind: LinkKind::Pr, state: PrState::Open, number: 1,
            url: "https://example.org/pull/1".into(), title: None,
        };
        after.link(key.clone(), link.clone(), root.sidebar.now_ms);

        root.apply_pr_link_refresh(&before, after);
        assert_eq!(root.sidebar.store.threads[&key].links, [link]);
    }

    #[test]
    fn apply_pr_link_refresh_keeps_anchor_pinned_during_refresh() {
        let mut root = RootView::with_sessions(vec![session("pinned-anchor", "会話", TurnStatus::Completed)]);
        let key = ThreadKey::of(&root.list.sessions[0]);
        let before = threads::MetaStore::default();
        let mut after = before.clone();
        let link = PrLink {
            kind: LinkKind::Pr, state: PrState::Open, number: 1,
            url: "https://example.org/pull/1".into(), title: None,
        };
        after.link(key.clone(), link.clone(), root.sidebar.now_ms);
        root.sidebar.pin(&root.list.sessions, &key).unwrap();
        let pin = root.sidebar.store.threads[&key].pin.unwrap();

        root.apply_pr_link_refresh(&before, after);
        let meta = &root.sidebar.store.threads[&key];
        assert_eq!(meta.pin, Some(pin));
        assert_eq!(meta.links, [link]);
    }

    #[test]
    fn apply_pr_link_refresh_updates_issue_and_applies_unlink() {
        let mut root = RootView::with_sessions(vec![session("linked-issue", "会話", TurnStatus::Completed)]);
        let key = ThreadKey::of(&root.list.sessions[0]);
        let issue = PrLink {
            kind: LinkKind::Issue, state: PrState::Open, number: 1,
            url: "https://example.org/issues/1".into(), title: Some("変更前".into()),
        };
        let pr = PrLink {
            kind: LinkKind::Pr, state: PrState::Open, number: 2,
            url: "https://example.org/pull/2".into(), title: None,
        };
        root.sidebar.store.link(key.clone(), issue.clone(), root.sidebar.now_ms);
        root.sidebar.store.link(key.clone(), pr.clone(), root.sidebar.now_ms);
        let before = root.sidebar.store.clone();
        let mut after = before.clone();
        let refreshed = PrLink { state: PrState::Closed, title: Some("変更後".into()), ..issue };
        after.link(key.clone(), refreshed.clone(), root.sidebar.now_ms);
        after.unlink(key.clone(), &pr.url, root.sidebar.now_ms);

        root.apply_pr_link_refresh(&before, after);
        let meta = &root.sidebar.store.threads[&key];
        assert_eq!(meta.links, [refreshed]);
        assert_eq!(meta.unlinked, [pr.url]);
    }

    fn auto_settle_live_thread(session: &Session, status: hisyocode_core::agent::SessionStatus) -> hisyocode_core::agent::ThreadInfo {
        hisyocode_core::agent::ThreadInfo {
            thread_id: ThreadId(session.id.0.clone()), parent: None,
            delegated: false, account_profile: None, provider: ProviderId("codex".into()),
            native_session_id: None, status, pending_approvals_count: 0, started_at_ms: 0,
            location: Location::Native, supports_images: false, prompt_title: None,
            available_commands: None, sidebar: None,
        }
    }

    #[test]
    fn auto_settle_waits_for_list_running_or_approval_with_stale_idle_live() {
        use hisyocode_core::agent::SessionStatus;
        for status in [TurnStatus::Running, TurnStatus::WaitingApproval] {
            let parent = session("busy-parent", "親", status);
            let key = ThreadKey::of(&parent);
            let idle = auto_settle_live_thread(&parent, SessionStatus::Idle);
            let mut root = RootView::with_sessions(vec![parent]);
            root.live.threads.push(idle);
            root.sidebar.store.link(key.clone(), PrLink {
                kind: LinkKind::Pr, state: PrState::Merged, number: 1,
                url: "https://example.org/pull/1".into(), title: None,
            }, root.sidebar.now_ms);
            assert_eq!(root.local_row_status(&root.list.sessions[0]), RowStatus::Completed);
            root.apply_closed_pr_action();
            root.auto_settle_threads(None);
            assert!(root.deferred_pr_actions.contains(&key));
            assert_eq!(root.sidebar.store.threads[&key].placement, threads::Placement::Active);
        }
    }

    #[test]
    fn auto_settle_and_archive_wait_for_a_listed_busy_child_with_idle_live() {
        use hisyocode_core::agent::SessionStatus;
        for status in [TurnStatus::Running, TurnStatus::WaitingApproval] {
            let mut parent = session("parent", "親", TurnStatus::Completed);
            parent.updated_at = Some(1);
            let key = ThreadKey::of(&parent);
            let mut child = session("busy-child", "子", status);
            child.parent = Some(parent.id.clone());
            let mut idle = auto_settle_live_thread(&child, SessionStatus::Idle);
            idle.parent = Some(ThreadId(parent.id.0.clone()));
            idle.delegated = true;
            let mut root = RootView::with_sessions(vec![parent, child]);
            root.live.threads.push(idle);
            root.sidebar.now_ms = 7_200_000;
            root.sidebar.auto_archive = threads::AutoArchivePolicy { enabled: true, idle_hours: 1 };
            root.sidebar.store.link(key.clone(), PrLink {
                kind: LinkKind::Pr, state: PrState::Merged, number: 1,
                url: "https://example.org/pull/1".into(), title: None,
            }, root.sidebar.now_ms);
            assert_eq!(root.local_row_status(&root.list.sessions[1]), RowStatus::Completed);
            assert!(root.has_working_children(&key));
            root.auto_settle_threads(None);
            root.auto_archive_threads();
            assert_eq!(root.sidebar.store.threads[&key].placement, threads::Placement::Active);
        }
    }

    #[gpui::test]
    fn closed_pr_auto_settle_and_archive_recheck_when_live_finishes(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::{agent::{FakeScript, SessionStatus, StartParams}, session::PermissionMode, ui_prefs::ClosedPrAction};
        let home = tempfile::tempdir().unwrap();
        for action in [ClosedPrAction::Settle, ClosedPrAction::Archive] {
            let live = LivePanel::fake(FakeScript::new("closed-parent"));
            let id = live.supervisor_handle().unwrap().start(&ProviderId("fake".into()), StartParams {
                project: None,
                cwd: home.path().to_owned(), location: Location::Native, additional_folders: Vec::new(),
                model: None, initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
                permission_mode: PermissionMode::Supervised, side_session: false, effort: None,
                account_profile: None, service_tier: None,
            }).unwrap();
            let parent = session(&id.0, "親", TurnStatus::Completed);
            let key = ThreadKey::of(&parent);
            let running = auto_settle_live_thread(&parent, SessionStatus::Running);
            let view = cx.new(|cx| {
                let mut root = RootView::with_sessions(vec![parent]);
                root.live = live;
                root.fill.prefs.closed_pr_action = action;
                root.sidebar.store.link(key.clone(), PrLink {
                    kind: LinkKind::Pr, state: PrState::Closed, number: 1,
                    url: "https://example.org/pull/1".into(), title: None,
                }, root.sidebar.now_ms);
                root.live.threads.push(running);
                root.apply_closed_pr_action();
                assert!(root.deferred_pr_actions.contains(&key));
                assert_eq!(root.sidebar.store.threads[&key].placement, threads::Placement::Active);
                root.refresh_live(cx);
                root
            });
            cx.run_until_parked();
            view.read_with(cx, |root, _| {
                assert!(!root.deferred_pr_actions.contains(&key));
                assert!(!root.refresh.live_busy);
                assert_eq!(root.live.thread_info(&id.0).unwrap().status, SessionStatus::Idle);
                let placement = root.sidebar.store.threads[&key].placement;
                assert!(match action {
                    ClosedPrAction::Settle => matches!(placement, threads::Placement::Settled { .. }),
                    ClosedPrAction::Archive => matches!(placement, threads::Placement::Archived { .. }),
                    ClosedPrAction::Keep => unreachable!(),
                });
            });
        }
    }

    #[gpui::test]
    fn merged_pr_auto_settle_waits_for_parent_after_child_finishes(cx: &mut gpui::TestAppContext) {
        check_merged_pr_auto_settle(cx, false);
    }

    #[gpui::test]
    fn merged_pr_auto_settle_rechecks_when_live_catches_up(cx: &mut gpui::TestAppContext) {
        check_merged_pr_auto_settle(cx, true);
    }

    fn check_merged_pr_auto_settle(cx: &mut gpui::TestAppContext, live_lags: bool) {
        use hisyocode_core::agent::SessionStatus;

        let home = tempfile::tempdir().unwrap();
        let mut parent = session("merged-parent", "親", TurnStatus::Completed);
        let mut child = session("merged-child", "子", TurnStatus::Running);
        child.parent = Some(parent.id.clone());
        let parent_key = ThreadKey::of(&parent);
        let latest = Arc::new(Mutex::new(None));
        let (publish, wake) = mpsc::sync_channel(1);
        let mut watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        watcher.results = OwnedResults { latest: latest.clone(), wake };
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(Vec::new());
            root.refresh.owned_watcher = Some(watcher);
            root.sidebar.store.link(parent_key.clone(), PrLink {
                kind: LinkKind::Pr, state: PrState::Merged, number: 1,
                url: "https://example.org/pull/1".into(), title: None,
            }, root.sidebar.now_ms);
            root
        });

        *latest.lock().unwrap() = Some(OwnedUpdate { list: SessionList::new(vec![parent.clone(), child.clone()]), changed: BTreeSet::new() });
        publish.send(()).unwrap();
        view.update(cx, |root, cx| {
            root.poll_owned_list(cx);
            assert_eq!(root.sidebar.store.threads[&parent_key].placement, threads::Placement::Active);
            assert!(root.deferred_pr_actions.contains(&parent_key));
        });

        child.turns[0].status = TurnStatus::Completed;
        parent.turns[0].status = TurnStatus::Running;
        *latest.lock().unwrap() = Some(OwnedUpdate { list: SessionList::new(vec![parent.clone(), child.clone()]), changed: BTreeSet::new() });
        publish.send(()).unwrap();
        view.update(cx, |root, cx| {
            root.poll_owned_list(cx);
            assert_eq!(root.sidebar.store.threads[&parent_key].placement, threads::Placement::Active);
            assert!(root.deferred_pr_actions.contains(&parent_key));
        });

        if live_lags {
            view.update(cx, |root, _| {
                root.live.threads.push(auto_settle_live_thread(&parent, SessionStatus::Running));
            });
        }
        parent.turns[0].status = TurnStatus::Completed;
        *latest.lock().unwrap() = Some(OwnedUpdate { list: SessionList::new(vec![parent, child]), changed: BTreeSet::new() });
        publish.send(()).unwrap();
        view.update(cx, |root, cx| {
            root.poll_owned_list(cx);
            if live_lags {
                assert_eq!(root.sidebar.store.threads[&parent_key].placement, threads::Placement::Active);
                assert!(root.deferred_pr_actions.contains(&parent_key));
                root.refresh_live(cx);
            }
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert!(matches!(root.sidebar.store.threads[&parent_key].placement, threads::Placement::Settled { .. }));
            assert!(!root.deferred_pr_actions.contains(&parent_key));
            assert!(root.remotes.is_empty());
        });
    }

    #[gpui::test]
    fn phone_settings_and_transcript_detail_refresh_the_open_desktop(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::{model_catalog::ModelCatalog, settings_catalog::Snapshot};
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.desktop_services = true;
            root.refresh.home = Some(home.path().to_owned());
            root
        });
        let snapshot = Snapshot { home: home.path(), project: None, providers: &[], models: &ModelCatalog::default() };
        snapshot.set("features.toggleWorking", json!(false)).unwrap();
        snapshot.set("plugin.chatgpt", json!(true)).unwrap();
        snapshot.set("default-permission", json!("AutoEdits")).unwrap();
        let detail = snapshot.mcp_set("transcript-detail", json!("tools")).unwrap();
        assert_eq!(detail.value, json!("tools"));
        assert_eq!(detail.choices.iter().map(|choice| choice.value.as_str()).collect::<Vec<_>>(),
            ["replies", "thinking", "tools"]);
        view.update(cx, |root, cx| root.sync_phone_settings(cx));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert!(!root.fill.prefs.show_working);
            assert_eq!(root.fill.prefs.transcript_detail, TranscriptDetail::Tools);
            assert!(root.is_plugin_enabled("chatgpt"));
            assert_eq!(root.frame_data().default_permission, Some(hisyocode_core::session::PermissionMode::AutoEdits));
        });
    }

    #[gpui::test]
    fn auto_compact_uses_each_project_and_reopens_at_the_same_position(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{FakeRule, FakeScript, StartParams, TurnOutcome};
        use hisyocode_core::session::{ContextWindow, PermissionMode, TurnItem};

        let home = tempfile::tempdir().unwrap();
        let on = home.path().join("on");
        let off = home.path().join("off");
        for (cwd, enabled) in [(&on, true), (&off, false)] {
            settings_layers::save_patch(&settings_layers::project_path(cwd), &settings_layers::LayerPatch {
                auto_compact: Some(enabled),
                ..Default::default()
            }).unwrap();
        }
        let mut script = FakeScript::new("native-auto-compact");
        script.after_start = vec![
            AgentEvent::TurnStarted { turn_id: "before".into() },
            AgentEvent::Item {
                turn_id: "before".into(), item_id: "answer".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: "圧縮前の返事".into(), exit_code: None, outcome: None,
            },
            AgentEvent::ContextWindow { context: ContextWindow {
                used: 90_500, max: Some(100_000), auto_compact_threshold: None,
            }},
            AgentEvent::TurnCompleted { turn_id: "before".into(), outcome: TurnOutcome::Completed },
        ];
        script.rules.push(FakeRule {
            text: "次のターン".into(),
            events: vec![AgentEvent::TurnCompleted { turn_id: "send".into(), outcome: TurnOutcome::Completed }],
        });
        let mut root = RootView::new();
        root.refresh.home = Some(home.path().to_owned());
        root.live = LivePanel::fake(script);
        let supervisor = root.live.supervisor_handle().unwrap();
        event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let start = |cwd| supervisor.start(&ProviderId("fake".into()), StartParams {
            project: None,
            cwd, additional_folders: Vec::new(), model: None,
            permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
            fork_from_native_id: None, effort: None, location: Location::Native,
            side_session: false,
            account_profile: None, service_tier: None,
        }).unwrap();
        let enabled = start(on);
        let disabled = start(off);
        root.live.refresh();
        root.list = SessionList::new([&enabled, &disabled].into_iter().map(|thread| {
            session_list::load_thread(home.path(), &thread.0, None).unwrap()
        }).collect());
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            let on = ThreadKey::of(&root.list.sessions[0]);
            let off = ThreadKey::of(&root.list.sessions[1]);
            root.select_key(&on);
            root.refresh_frame(cx);
            root.select_key(&off);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| assert!(root.auto_compacted.contains(&enabled.0)));

        for (index, selected_setting) in [(1, false), (0, true)] {
            view.update(cx, |root, cx| {
                let key = ThreadKey::of(&root.list.sessions[index]);
                root.select_key(&key);
                root.refresh_frame(cx);
            });
            cx.run_until_parked();
            view.read_with(cx, |root, _| {
                assert_eq!(root.refresh.frame.features.auto_compact, selected_setting);
                assert!(root.auto_compacted.contains(&enabled.0));
                assert!(!root.auto_compacted.contains(&disabled.0));
            });
        }
        let (tx, rx) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |record| {
            if matches!(&record.event, AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "send") {
                let _ = tx.send(());
            }
        }));
        supervisor.send(&enabled, "次のターン").unwrap();
        rx.recv_timeout(Duration::from_secs(30)).unwrap();

        let reopened = session_list::load_thread(home.path(), &enabled.0, None).unwrap();
        assert_eq!(reopened.turns.len(), 2);
        assert!(matches!(&reopened.turns[0].items[..],
            [TurnItem::AssistantMessage { text: before }, TurnItem::Notice { text }]
                if before == "圧縮前の返事" && text == "自動圧縮を開始（使用率 90.5%・設定 80%）"));
        let rows = session_list::transcript_rows(&reopened, TranscriptDetail::Replies, None, None);
        assert_eq!(rows, [
            session_list::TranscriptRow::Item(0, 0),
            session_list::TranscriptRow::Item(0, 1),
            session_list::TranscriptRow::Item(1, 0),
        ]);
        let off = session_list::load_thread(home.path(), &disabled.0, None).unwrap();
        assert!(matches!(&off.turns[0].items[..], [TurnItem::AssistantMessage { .. }]));
    }

    #[gpui::test]
    fn composer_send_to_first_bubble(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{FakeRule, FakeScript, StartParams, TurnOutcome};
        use std::time::Instant;

        let home = super::super::tests::temp_home("send-first-paint");
        let text = "送信直後の吹き出し";
        let mut script = FakeScript::new("native-send-first-paint");
        script.provider_id = Some("claude".into());
        script.rules.push(FakeRule {
            text: text.into(),
            events: vec![AgentEvent::TurnCompleted {
                turn_id: "send".into(), outcome: TurnOutcome::Completed,
            }],
        });
        let mut root = RootView::new();
        root.live = crate::live::LivePanel::fake(script);
        let supervisor = root.live.supervisor_handle().unwrap();
        event_replay::persist_supervised(home.clone(), &supervisor);
        let thread = supervisor.start(&ProviderId("claude".into()), StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: home.clone(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None,
            effort: None, location: Location::Native,
        }).unwrap();
        root.start_owned_list(home.clone(), Instant::now());
        let (view, cx) = cx.add_window_view(|_, _| root);
        let deadline = Instant::now() + Duration::from_secs(30);
        let key = ThreadKey(format!("claude/{}", thread.0));
        while !view.update(cx, |root, cx| {
            root.poll_owned_list(cx);
            root.list.index_of(&key).is_some()
        }) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        view.update(cx, |root, cx| {
            root.select_key(&key);
            root.composer.set_draft(text);
            cx.notify();
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        assert!(cx.debug_bounds("user-message-bubble").is_none());

        let start = Instant::now();
        view.update(cx, |root, cx| {
            root.dispatch("composer.send").unwrap();
            cx.notify();
        });
        draw(cx);
        let first_frame = cx.debug_bounds("user-message-bubble").is_some();
        let mut refresh_ticks = 0;
        while cx.debug_bounds("user-message-bubble").is_none() {
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(super::super::REFRESH_TICK_MS));
            refresh_ticks += 1;
            view.update(cx, |root, cx| root.poll_owned_list(cx));
            draw(cx);
        }
        eprintln!("send.first-paint first_frame={first_frame} refresh_ticks={refresh_ticks} elapsed_ms={:.2}",
            start.elapsed().as_secs_f64() * 1000.);
        assert!(first_frame);
        let pending_bounds = cx.debug_bounds("pending-user-message").unwrap();
        let pending_progress = cx.debug_bounds("turn-progress").map_or(px(0.), |bounds| bounds.size.height);
        while view.read_with(cx, |root, _| root.pending_prompts.contains_key(&key)) {
            assert!(start.elapsed() < Duration::from_secs(30), "pending prompt was not replaced");
            std::thread::sleep(Duration::from_millis(5));
            view.update(cx, |root, cx| {
                root.poll_agent_jobs();
                root.poll_owned_list(cx);
            });
            cx.run_until_parked();
            draw(cx);
        }
        let confirmed_bounds = cx.debug_bounds("user-message-bubble").unwrap();
        let confirmed_progress = cx.debug_bounds("turn-progress").map_or(px(0.), |bounds| bounds.size.height);
        assert_eq!(pending_bounds.origin.y + pending_progress,
            confirmed_bounds.origin.y + confirmed_progress);
        view.read_with(cx, |root, _| {
            assert!(!root.pending_prompts.contains_key(&key));
            let messages = root.transcript_session().unwrap().turns.iter().flat_map(|turn| &turn.items)
                .filter(|item| matches!(item, TurnItem::UserMessage { text: recorded } if recorded == text));
            assert_eq!(messages.count(), 1);
        });
        drop(view);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn owned_watcher_replays_parallel_batches_and_publishes_updates_and_deletions() {
        use hisyocode_core::agent::TurnOutcome;
        use hisyocode_core::announce::{TurnNotice, TurnNoticeKind};

        let home = tempfile::tempdir().unwrap();
        let ids: Vec<_> = (0..8).map(|index| ThreadId(format!("h-parallel-{index}"))).collect();
        let append = |id: &ThreadId, seq, at_ms, event| event_replay::append(home.path(), &ThreadEvent {
            thread_id: id.clone(), seq, at_ms, event,
        }).unwrap();
        let start = |turn: &str| AgentEvent::TurnStarted { turn_id: turn.into() };
        let finish = |turn: &str| AgentEvent::TurnCompleted { turn_id: turn.into(), outcome: TurnOutcome::Completed };
        for id in ids.iter().rev() {
            append(id, 1, 1, AgentEvent::Title { title: id.0.clone() });
            append(id, 2, 2, start("first"));
            append(id, 3, 3, finish("first"));
            append(id, 4, 4, start("second"));
        }

        let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        let expected_rows: Vec<_> = ids.iter().map(|id| (id.0.clone(), Some(id.0.clone()))).collect();
        let rows = |list: &SessionList| list.sessions.iter().map(|row| (row.id.0.clone(), row.title.clone())).collect::<Vec<_>>();
        let initial = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(rows(&initial), expected_rows);
        assert!(initial.turn_notices.is_empty());
        assert!(initial.sessions.iter().all(|row| row.turns.len() == 1 && row.turns[0].status == TurnStatus::Interrupted));
        let keys: Vec<_> = initial.sessions.iter().map(ThreadKey::of).collect();
        assert_eq!(watcher.histories.lock().unwrap().entries.len(), 8);

        for id in ids.iter().rev() {
            append(id, 5, 5, finish("second"));
        }
        let mut notices = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        let updated = loop {
            let list = watcher.results.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            assert!(list.turn_notices.windows(2).all(|pair| pair[0].0 < pair[1].0));
            notices.extend(list.turn_notices.iter().cloned());
            if list.sessions.iter().all(|row| row.turns[0].status == TurnStatus::Completed) {
                break list;
            }
        };
        assert_eq!(rows(&updated), expected_rows);
        notices.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(notices, keys.into_iter().map(|key| (
            key, (5, 5), TurnNotice::new(TurnNoticeKind::Completed, Some("second".into())),
        )).collect::<Vec<_>>());

        std::fs::remove_file(hisyocode_core::events::log_path(home.path(), &ids[3].0).unwrap()).unwrap();
        let deleted = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let mut expected_rows = expected_rows;
        expected_rows.remove(3);
        assert_eq!(rows(&deleted), expected_rows);
        assert!(deleted.turn_notices.is_empty());
        assert!(!watcher.histories.lock().unwrap().entries.contains_key(&ids[3].0));
    }

    struct SharedThread {
        home: tempfile::TempDir,
        id: ThreadId,
        cache: Mutex<OwnedHistories>,
    }

    impl SharedThread {
        fn new(id: &str) -> Self {
            let thread = Self {
                home: tempfile::tempdir().unwrap(), id: ThreadId(id.into()), cache: Default::default(),
            };
            thread.append(1, AgentEvent::Title { title: "thread ".repeat(20) });
            thread
        }

        fn append(&self, seq: u64, event: AgentEvent) {
            event_replay::append(self.home.path(), &ThreadEvent {
                thread_id: self.id.clone(), seq, at_ms: seq, event,
            }).unwrap();
        }

        fn shared(&self) -> Arc<Mutex<OwnedReplay>> {
            self.cache.lock().unwrap().shared_replay(&self.id.0).unwrap()
        }

        /// One watcher pass over this thread.
        fn watch(&self, since: Option<u64>) -> Vec<crate::fill::TurnEvent> {
            let replay = self.cache.lock().unwrap().shared_replay(&self.id.0).unwrap_or_default();
            let work = PendingOwnedReplay {
                id: self.id.0.clone(), stamp: HistoryStamp::read(self.home.path(), &self.id.0, None), replay,
            };
            let (id, entry, notices) = work.load(self.home.path(), None, &self.cache, since, Instant::now()).unwrap();
            self.cache.lock().unwrap().entries.insert(id, entry);
            notices
        }

        fn summary(&self) -> Session {
            self.cache.lock().unwrap().entries[&self.id.0].summary.clone()
        }
    }

    #[test]
    fn readers_share_one_history_while_detail_is_reading() {
        use hisyocode_core::agent::TurnOutcome;
        let thread = SharedThread::new("h-shared-read");
        thread.append(2, AgentEvent::TurnStarted { turn_id: "turn".into() });
        thread.append(3, AgentEvent::Title { title: "thread".into() });
        thread.watch(None);
        thread.cache.lock().unwrap().selected = Some(thread.id.0.clone());

        // A read that starts over sees one more turn, because it replays the altered first record.
        let path = hisyocode_core::events::log_path(thread.home.path(), &thread.id.0).unwrap();
        let log = std::fs::read_to_string(&path).unwrap();
        let first = log.lines().next().unwrap();
        let altered = serde_json::to_string(&ThreadEvent {
            thread_id: thread.id.clone(), seq: 1, at_ms: 1, event: AgentEvent::TurnStarted { turn_id: String::new() },
        }).unwrap();
        let turn_id = "x".repeat(first.len() - altered.len());
        let altered = serde_json::to_string(&ThreadEvent {
            thread_id: thread.id.clone(), seq: 1, at_ms: 1, event: AgentEvent::TurnStarted { turn_id },
        }).unwrap();
        assert_eq!(altered.len(), first.len());
        std::fs::write(&path, log.replacen(first, &altered, 1)).unwrap();
        thread.append(4, AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed });

        let shared = thread.shared();
        let mut detail = shared.lock().unwrap();
        let notices = std::thread::scope(|scope| {
            let watcher = scope.spawn(|| thread.watch(Some(1)));
            while Arc::strong_count(&shared) < 3 {
                std::thread::yield_now();
            }
            let history = detail.refresh(thread.home.path(), &thread.id.0).unwrap();
            history.set_window(0..1).unwrap();
            assert_eq!(history.snapshot(None).0.turns.len(), 1);
            release_replay(&thread.cache, &thread.id.0, detail);
            watcher.join().unwrap()
        });
        assert_eq!(notices.len(), 1);
        assert_eq!(thread.summary().turns.len(), 1);
        assert_eq!(thread.summary().turns[0].status, TurnStatus::Completed);
        let mut replay = shared.lock().unwrap();
        let history = replay.refresh(thread.home.path(), &thread.id.0).unwrap();
        assert_eq!(history.snapshot(None).0.turns.len(), 1, "the log was read from the start again");
        let mut cold = History::new(thread.home.path(), &thread.id.0);
        cold.refresh().unwrap();
        assert_eq!(cold.snapshot(None).0.turns.len(), 2);
    }

    #[test]
    fn watcher_reports_each_notice_once_when_detail_reads_first() {
        use hisyocode_core::agent::TurnOutcome;
        use hisyocode_core::announce::{TurnNotice, TurnNoticeKind};
        let thread = SharedThread::new("h-watcher-detail-notices");
        assert!(thread.watch(None).is_empty());
        let notice = |seq, kind| (
            ThreadKey::of(&thread.summary()), (seq, seq), TurnNotice::new(kind, Some("turn".into())),
        );
        let detail = || {
            let shared = thread.shared();
            let mut replay = shared.lock().unwrap();
            replay.refresh(thread.home.path(), &thread.id.0).unwrap().set_window(0..1).unwrap();
            release_replay(&thread.cache, &thread.id.0, replay);
        };

        thread.append(2, AgentEvent::TurnStarted { turn_id: "turn".into() });
        detail();
        assert_eq!(thread.watch(Some(1)), [notice(2, TurnNoticeKind::Started)]);
        thread.append(3, AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed });
        detail();
        assert_eq!(thread.watch(Some(1)), [notice(3, TurnNoticeKind::Completed)]);
        thread.append(4, AgentEvent::Title { title: "updated".into() });
        assert!(thread.watch(Some(1)).is_empty());
    }

    #[test]
    fn deselected_history_drops_its_window_when_the_reader_finishes() {
        let thread = SharedThread::new("h-deselect-while-reading");
        for turn in 0..8 {
            thread.append(turn + 2, AgentEvent::TurnStarted { turn_id: format!("turn-{turn}") });
        }
        thread.watch(None);
        thread.cache.lock().unwrap().selected = Some(thread.id.0.clone());
        let shared = thread.shared();
        let mut detail = shared.lock().unwrap();
        detail.refresh(thread.home.path(), &thread.id.0).unwrap().set_window(0..8).unwrap();
        {
            let mut cache = thread.cache.lock().unwrap();
            let id = cache.selected.take().unwrap();
            cache.deselect(&id);
        }
        assert!(detail.history.as_ref().unwrap().snapshot(None).1.is_empty());
        release_replay(&thread.cache, &thread.id.0, detail);
        assert!(!shared.lock().unwrap().history.as_ref().unwrap().snapshot(None).1.is_empty());
    }

    #[test]
    fn announce_watcher_retains_turn_events_when_snapshots_are_coalesced() {
        use hisyocode_core::agent::TurnOutcome;
        use hisyocode_core::announce::{TurnNotice, TurnNoticeKind};
        let home = tempfile::tempdir().unwrap();
        let id = ThreadId("h-announcement".into());
        let append = |seq, event| event_replay::append(home.path(), &ThreadEvent {
            thread_id: id.clone(), seq, at_ms: seq, event,
        }).unwrap();
        let start = |turn_id: &str| AgentEvent::TurnStarted { turn_id: turn_id.into() };
        let finish = |turn_id: &str, outcome| AgentEvent::TurnCompleted { turn_id: turn_id.into(), outcome };
        append(1, start("first"));
        let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        assert!(watcher.results.recv_timeout(Duration::from_secs(30)).unwrap().turn_notices.is_empty());

        let wait_until = |seq| {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let finished = watcher.results.latest.lock().unwrap().as_ref()
                    .is_some_and(|update| update.list.turn_notices.last().is_some_and(|(_, (_, last), _)| *last == seq));
                if finished {
                    return;
                }
                assert!(Instant::now() < deadline, "watcher did not publish event {seq}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        append(2, finish("first", TurnOutcome::Completed));
        wait_until(2);
        append(3, start("second"));
        append(4, finish("second", TurnOutcome::Failed { message: "test".into() }));
        wait_until(4);

        let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(list.turn_notices.iter().map(|(_, _, notice)| notice.clone()).collect::<Vec<_>>(), [
            TurnNotice::new(TurnNoticeKind::Completed, Some("first".into())),
            TurnNotice::new(TurnNoticeKind::Started, Some("second".into())),
            TurnNotice::new(TurnNoticeKind::Failed, Some("second".into())),
        ]);
        let mut root = RootView::with_sessions(list.sessions);
        root.fill.prefs.screen_reader_announce = true;
        root.sync_announce();
        root.sync_turn_announcements(list.turn_notices);
        assert!(root.fill.screen_reader.sent.iter().any(|message| message.contains("作業を始めました")));
        assert!(root.fill.screen_reader.sent.iter().any(|message| message.contains("終わりました")));
        assert!(root.fill.screen_reader.sent.iter().any(|message| message.contains("失敗しました")));
    }

    #[gpui::test]
    fn scrolling_owned_history_loads_old_turns_and_evicts_them_on_return(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::TurnOutcome;
        let clock = cx.executor();
        let home = tempfile::tempdir().unwrap();
        let id = ThreadId("h-scroll".into());
        for turn in 0..40 {
            let turn_id = format!("turn-{turn}");
            let events = [
                AgentEvent::TurnStarted { turn_id: turn_id.clone() },
                AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: "prompt".into(), phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage, text: format!("scroll-fixture-{turn}"),
                    exit_code: None, outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
            ];
            for (index, event) in events.into_iter().enumerate() {
                let seq = turn * 3 + index as u64 + 1;
                event_replay::append(home.path(), &ThreadEvent {
                    thread_id: id.clone(), seq, at_ms: seq, event,
                }).unwrap();
            }
        }
        let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let activity = list.unread_activity[0].1.unwrap();
        assert_eq!(activity.marker(), (120, 120));
        assert_eq!(activity.kind, hisyocode_core::notify::Kind::Completed);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(list.sessions);
            root.list.select(0);
            root.desktop_services = true;
            root.refresh.home = Some(home.path().to_owned());
            root.refresh.owned_watcher = Some(watcher);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        let settle = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..4 {
                cx.update(|window, cx| window.draw(cx).clear());
                cx.run_until_parked();
                clock.advance_clock(Duration::from_millis(40));
                cx.run_until_parked();
            }
        };
        settle(cx);
        view.read_with(cx, |root, _| {
            assert!(root.history_stubs().unwrap().contains_key(&0));
            assert!(root.list.selected_session().unwrap().turns[0].items.is_empty());
        });

        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let detail = cx.debug_bounds("detail").unwrap();
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: detail.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(8192.))),
            ..Default::default()
        });
        settle(cx);
        view.read_with(cx, |root, _| {
            let session = root.list.selected_session().unwrap();
            assert_eq!(session.turns[0].items, [TurnItem::UserMessage { text: "scroll-fixture-0".into() }]);
            assert!(session.turns[20].items.is_empty());
            assert!(root.detail_rows.contains(&session_list::TranscriptRow::Item(0, 0)));
        });

        view.update(cx, |root, cx| {
            root.detail_list.scroll_to(gpui::ListOffset {
                item_ix: root.detail_list.item_count(), offset_in_item: px(0.),
            });
            cx.notify();
        });
        settle(cx);
        view.read_with(cx, |root, _| {
            let session = root.list.selected_session().unwrap();
            assert!(session.turns[0].items.is_empty());
            assert!(!session.turns[39].items.is_empty());
            assert!(root.detail_rows.contains(&session_list::TranscriptRow::History(0)));
        });

        view.update(cx, |root, cx| {
            root.find.open = true;
            root.find.query = "scroll-fixture-20".into();
            root.refresh_find();
            cx.notify();
        });
        settle(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.find.current().unwrap().turn, 20);
            let session = root.list.selected_session().unwrap();
            assert!(!session.turns[20].items.is_empty());
            assert_eq!(root.detail_list_hit, Some((20, 0)));
        });

        event_replay::append(home.path(), &ThreadEvent {
            thread_id: id,
            seq: 121,
            at_ms: 121,
            event: AgentEvent::Item {
                turn_id: "turn-39".into(), item_id: "late-reply".into(), phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage, text: "late reply".into(),
                exit_code: None, outcome: None,
            },
        }).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            view.update(cx, |root, cx| root.poll_owned_list(cx));
            settle(cx);
            if view.read_with(cx, |root, _| {
                root.detail_rows.contains(&session_list::TranscriptRow::Item(39, 1))
            }) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "appended event did not invalidate the transcript");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[gpui::test]
    fn periodic_refresh_keeps_scrolled_owned_history_rows_in_place(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::TurnOutcome;
        use session_list::TranscriptRow;

        let clock = cx.executor();
        let home = tempfile::tempdir().unwrap();
        let id = ThreadId("h-stable-scroll".into());
        let recent = 40 - event_replay::RECENT_TURNS;
        let mut seq = 0;
        for turn in 0..40 {
            let turn_id = format!("turn-{turn}");
            let mut append = |event| {
                seq += 1;
                event_replay::append(home.path(), &ThreadEvent {
                    thread_id: id.clone(), seq, at_ms: seq, event,
                }).unwrap();
            };
            let message = |item_id: &str, kind, text| AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: item_id.into(), phase: ItemPhase::Completed,
                kind, text, exit_code: None, outcome: None,
            };
            append(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
            append(message("prompt", ItemKind::UserMessage, format!("Prompt {turn}")));
            if turn >= recent {
                append(message("reply", ItemKind::AgentMessage, format!("Reply {turn}\n\n").repeat(4)));
            }
            append(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
        }
        let mut watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let sessions = list.sessions.clone();
        let key = ThreadKey::of(&sessions[0]);
        let latest = Arc::new(Mutex::new(None));
        let (publish, wake) = mpsc::sync_channel(1);
        watcher.results = OwnedResults { latest: latest.clone(), wake };
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(list.sessions);
            root.list.select(0);
            root.desktop_services = true;
            root.refresh.revision = 1;
            root.refresh.detail_source_revision = 1;
            root.refresh.home = Some(home.path().to_owned());
            root.refresh.owned_watcher = Some(watcher);
            root.fill.prefs.transcript_detail = TranscriptDetail::Replies;
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(1200.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        for _ in 0..4 {
            draw(cx);
            cx.run_until_parked();
        }
        let position = cx.debug_bounds("detail").unwrap().center();
        let wheel = |delta| gpui::ScrollWheelEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
            ..Default::default()
        };
        // Browse older turns, then scroll back toward the recent turns still in memory.
        for _ in 0..2 {
            cx.simulate_event(wheel(550.));
            for _ in 0..4 {
                draw(cx);
                cx.run_until_parked();
            }
        }
        // Dispatch without draining the executor so each history completion can be observed.
        cx.update(|window, cx| window.dispatch_scroll_wheel(wheel(-725.), cx));
        let snapshot = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            let list = &root.detail_list;
            assert!(list.logical_scroll_top().item_ix < list.item_count());
            let viewport = list.viewport_bounds();
            let visible: Vec<_> = root.detail_rows.iter().enumerate().filter_map(|(ix, row)| {
                let bounds = list.bounds_for_item(ix + 1)?;
                (bounds.top() < viewport.bottom() && bounds.bottom() > viewport.top())
                    .then(|| (row.clone(), bounds.top()))
            }).collect();
            (root.refresh.window.clone(), visible)
        });
        let mut frames = Vec::new();
        for reload in 0..=4 {
            if reload != 0 {
                // The selected log can change while its sidebar summary stays the same.
                *latest.lock().unwrap() = Some(OwnedUpdate {
                    list: SessionList::new(sessions.clone()),
                    changed: BTreeSet::from([key.clone()]),
                });
                publish.try_send(()).unwrap();
                view.update(cx, |root, cx| root.poll_owned_list(cx));
                draw(cx);
            }
            loop {
                let frame = snapshot(cx);
                if frames.last() != Some(&frame) {
                    frames.push(frame);
                }
                if !clock.tick() {
                    break;
                }
            }
            view.read_with(cx, |root, _| {
                assert_eq!(root.refresh.detail.as_ref().map(|(_, revision)| *revision), Some(1 + reload));
            });
            frames.push(snapshot(cx));
        }
        let initial = &frames[0].1;
        assert!(initial.iter().any(|(row, _)| matches!(row, TranscriptRow::History(_))));
        assert!(initial.iter().any(|(row, _)| row.turn_pos() >= recent));
        let loaded = frames.iter().position(|(_, rows)| {
            !rows.iter().any(|(row, _)| matches!(row, TranscriptRow::History(_)))
        }).expect("the visible history should load");
        assert_eq!(frames[loaded].1.first(), initial.first(), "loading moved the reading position");
        for (window, rows) in &frames[loaded + 1..] {
            assert_eq!(rows, &frames[loaded].1, "rows moved after loading; history window {window:?}");
        }
    }

    #[gpui::test]
    fn reversing_scroll_while_history_loads_keeps_visible_turns(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::TurnOutcome;
        use session_list::TranscriptRow;

        let clock = cx.executor();
        let home = tempfile::tempdir().unwrap();
        let id = ThreadId("h-reverse-scroll".into());
        let mut seq = 0;
        for turn in 0..40 {
            let turn_id = format!("turn-{turn}");
            let mut append = |event| {
                seq += 1;
                event_replay::append(home.path(), &ThreadEvent {
                    thread_id: id.clone(), seq, at_ms: seq, event,
                }).unwrap();
            };
            let message = |item_id: &str, kind, text| AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: item_id.into(), phase: ItemPhase::Completed,
                kind, text, exit_code: None, outcome: None,
            };
            append(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
            append(message("prompt", ItemKind::UserMessage, format!("Prompt {turn}")));
            append(message("reply", ItemKind::AgentMessage, format!("Reply {turn}\n\n").repeat(3)));
            append(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed });
        }
        let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(list.sessions);
            root.list.select(0);
            root.desktop_services = true;
            root.refresh.home = Some(home.path().to_owned());
            root.refresh.owned_watcher = Some(watcher);
            root.fill.prefs.transcript_detail = TranscriptDetail::Replies;
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let settle = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..6 {
                draw(cx);
                cx.run_until_parked();
            }
        };
        settle(cx);
        let position = cx.debug_bounds("detail").unwrap().center();
        let wheel = |delta| gpui::ScrollWheelEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
            ..Default::default()
        };
        // Read older turns until the viewport is fully loaded.
        for _ in 0..3 {
            cx.simulate_event(wheel(500.));
            settle(cx);
        }
        let visible = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            let list = &root.detail_list;
            let viewport = list.viewport_bounds();
            root.detail_rows.iter().enumerate().filter_map(|(ix, row)| {
                let bounds = list.bounds_for_item(ix + 1)?;
                (bounds.top() < viewport.bottom() && bounds.bottom() > viewport.top()).then(|| row.clone())
            }).collect::<Vec<_>>()
        });
        let before = visible(cx);
        assert!(!before.is_empty());
        assert!(!before.iter().any(|row| matches!(row, TranscriptRow::History(_))), "{before:?}");

        // Keep scrolling up, then turn back down before that window finishes loading.
        cx.update(|window, cx| window.dispatch_scroll_wheel(wheel(1500.), cx));
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.refresh.detail_busy), "the upward scroll should request older turns");
        cx.update(|window, cx| window.dispatch_scroll_wheel(wheel(-1500.), cx));
        draw(cx);
        let returned: BTreeSet<_> = visible(cx).iter()
            .filter(|row| !matches!(row, TranscriptRow::History(_)))
            .map(TranscriptRow::turn_pos).collect();
        assert!(!returned.is_empty());
        let mut frames = 0;
        loop {
            let rows = visible(cx);
            let stubbed: Vec<_> = rows.iter().filter(|row| matches!(row, TranscriptRow::History(pos) if returned.contains(pos))).collect();
            assert!(stubbed.is_empty(), "frame {frames}: visible turns fell back to placeholders: {stubbed:?}");
            frames += 1;
            if !clock.tick() {
                break;
            }
            draw(cx);
        }
        settle(cx);
        let after = visible(cx);
        assert!(!after.iter().any(|row| matches!(row, TranscriptRow::History(_))), "{after:?}");
    }

    /// An event log that grows during the test, and the window that shows it.
    struct GrowingThread {
        home: tempfile::TempDir,
        id: ThreadId,
        seq: u64,
    }

    impl GrowingThread {
        fn new(id: &str) -> Self {
            Self { home: tempfile::tempdir().unwrap(), id: ThreadId(id.into()), seq: 0 }
        }

        fn push(&mut self, event: AgentEvent) {
            self.seq += 1;
            event_replay::append(self.home.path(), &ThreadEvent {
                thread_id: self.id.clone(), seq: self.seq, at_ms: self.seq, event,
            }).unwrap();
        }

        fn start(&mut self, turn: usize, prompt: String) {
            self.push(AgentEvent::TurnStarted { turn_id: format!("turn-{turn}") });
            self.message(turn, "prompt", ItemKind::UserMessage, prompt);
        }

        fn message(&mut self, turn: usize, item: &str, kind: ItemKind, text: String) {
            self.push(AgentEvent::Item {
                turn_id: format!("turn-{turn}"), item_id: item.into(), phase: ItemPhase::Completed,
                kind, text, exit_code: None, outcome: None,
            });
        }

        fn complete(&mut self, turn: usize) {
            self.push(AgentEvent::TurnCompleted {
                turn_id: format!("turn-{turn}"), outcome: hisyocode_core::agent::TurnOutcome::Completed,
            });
        }

        fn open(&self) -> RootView {
            let watcher = OwnedWatcher::start(self.home.path().to_owned(), None).unwrap();
            let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
            let mut root = RootView::with_sessions(list.sessions);
            root.desktop_services = true;
            root.refresh.revision = 1;
            root.refresh.home = Some(self.home.path().to_owned());
            root.refresh.owned_watcher = Some(watcher);
            root.fill.prefs.transcript_detail = TranscriptDetail::Replies;
            root
        }
    }

    /// Opening the window runs background work; select the thread afterwards to see its first frames.
    fn select_thread(view: &gpui::Entity<RootView>, cx: &mut gpui::VisualTestContext, height: f32) {
        cx.simulate_resize(gpui::size(px(960.), px(height)));
        view.update(cx, |root, cx| {
            root.list.select(0);
            cx.notify();
        });
    }

    fn draw_frame(cx: &mut gpui::VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }

    /// Run background work one task at a time, drawing after each one.
    fn each_frame(cx: &mut gpui::VisualTestContext, mut check: impl FnMut(&mut gpui::VisualTestContext)) {
        let clock = cx.executor();
        draw_frame(cx);
        check(cx);
        while clock.tick() {
            draw_frame(cx);
            check(cx);
        }
    }

    fn wait_for_watcher(view: &gpui::Entity<RootView>, cx: &mut gpui::VisualTestContext) {
        let deadline = Instant::now() + Duration::from_secs(30);
        let before = view.read_with(cx, |root, _| root.refresh.detail_source_revision);
        while view.read_with(cx, |root, _| root.refresh.detail_source_revision) == before {
            assert!(Instant::now() < deadline, "the watcher did not report the appended events");
            std::thread::sleep(Duration::from_millis(5));
            view.update(cx, |root, cx| root.poll_owned_list(cx));
        }
    }

    fn visible_rows(view: &gpui::Entity<RootView>, cx: &gpui::VisualTestContext)
        -> Vec<(session_list::TranscriptRow, gpui::Bounds<gpui::Pixels>)>
    {
        view.read_with(cx, |root, _| {
            let list = &root.detail_list;
            let viewport = list.viewport_bounds();
            root.detail_rows.iter().enumerate().filter_map(|(ix, row)| {
                let bounds = list.bounds_for_item(ix + 1)?;
                (bounds.top() < viewport.bottom() && bounds.bottom() > viewport.top()).then(|| (row.clone(), bounds))
            }).collect()
        })
    }

    #[gpui::test]
    fn loaded_history_is_drawn_with_its_text_and_final_height(cx: &mut gpui::TestAppContext) {
        use session_list::TranscriptRow;

        let mut log = GrowingThread::new("h-prepared-history");
        for turn in 0..40 {
            log.start(turn, format!("{turn} 番目の質問です。\n二行に分けて、短い素の文とは別に扱わせます。"));
            log.message(turn, "reply", ItemKind::AgentMessage,
                format!("**{turn} 番目の返答**です。\n\n- 箇条書き\n- もう一つ\n\n折り返しの高さも確かめる長めの段落です。"));
            log.complete(turn);
        }
        let root = log.open();
        let key = ThreadKey::of(&root.list.sessions[0]);
        let (view, cx) = cx.add_window_view(|_, _| root);
        select_thread(&view, cx, 720.);
        let mut heights = BTreeMap::new();
        let mut shown = 0;
        let mut check = |cx: &mut gpui::VisualTestContext| {
            let rows = visible_rows(&view, cx);
            view.read_with(cx, |root, _| {
                assert!(root.transcript_entrances.is_empty(), "loaded history faded in like new messages");
                let cache = root.markdown_cache.borrow();
                for (row, bounds) in &rows {
                    let &TranscriptRow::Item(turn, item) = row else { continue };
                    shown += 1;
                    let index = root.transcript_session().unwrap().turns[turn].index;
                    assert!(cache.row_versions(&key, (index, item)).0.is_some(), "{row:?} was drawn without its text");
                    let height = *heights.entry((turn, item)).or_insert(bounds.size.height);
                    assert_eq!(height, bounds.size.height, "{row:?} changed height after it was drawn");
                }
            });
        };
        // Opening the thread, reading up into evicted turns, and coming back.
        each_frame(cx, &mut check);
        let position = cx.debug_bounds("detail").unwrap().center();
        for delta in [500., 900., 1500., -1200., -4000.] {
            cx.update(|window, cx| window.dispatch_scroll_wheel(gpui::ScrollWheelEvent {
                position, delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))), ..Default::default()
            }, cx));
            each_frame(cx, &mut check);
        }
        assert!(shown > 100, "only {shown} rows were checked");
    }

    #[gpui::test]
    fn new_turns_do_not_evict_the_turns_on_screen(cx: &mut gpui::TestAppContext) {
        use session_list::TranscriptRow;

        let mut log = GrowingThread::new("h-growing-thread");
        for turn in 0..3 {
            log.start(turn, format!("質問 {turn}"));
            log.message(turn, "reply", ItemKind::AgentMessage, format!("返答 {turn}"));
            log.complete(turn);
        }
        let root = log.open();
        let (view, cx) = cx.add_window_view(|_, _| root);
        select_thread(&view, cx, 1400.);
        let presented = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            root.presented_transcript.as_ref().map_or_else(Vec::new, |(_, rows)| rows.to_vec())
        });
        for _ in 0..4 {
            each_frame(cx, |_| {});
        }
        for turn in 3..12 {
            // A short thread draws every row; a longer one draws the list's viewport.
            let shown: BTreeSet<_> = if view.read_with(cx, |root, _| root.detail_list_key.is_some()) {
                visible_rows(&view, cx).into_iter().map(|(row, _)| row).collect::<Vec<_>>()
            } else {
                presented(cx)
            }.iter().filter(|row| !matches!(row, TranscriptRow::History(_))).map(TranscriptRow::turn_pos).collect();
            assert!(shown.len() > 1, "turn {turn}: {shown:?}");
            log.start(turn, format!("質問 {turn}"));
            wait_for_watcher(&view, cx);
            each_frame(cx, |cx| {
                let evicted: Vec<_> = presented(cx).into_iter()
                    .filter(|row| matches!(row, TranscriptRow::History(pos) if shown.contains(pos))).collect();
                assert!(evicted.is_empty(), "starting turn {turn} evicted visible turns: {evicted:?}");
            });
            log.message(turn, "reply", ItemKind::AgentMessage, format!("返答 {turn}"));
            log.complete(turn);
            wait_for_watcher(&view, cx);
            for _ in 0..4 {
                each_frame(cx, |_| {});
            }
        }
        // Following the tail releases old turns once they scroll away.
        view.read_with(cx, |root, _| {
            assert!(root.refresh.window.end <= 12 && root.refresh.window.len() <= 12, "{:?}", root.refresh.window);
        });
    }

    #[gpui::test]
    fn stored_images_reserve_their_height_before_decoding(cx: &mut gpui::TestAppContext) {
        use base64::Engine as _;
        use hisyocode_core::conversation_image::{ConversationImage, ImageSource};

        let mut log = GrowingThread::new("h-image-height");
        let encoded = |width, height| {
            let mut png = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(width, height).write_to(&mut png, image::ImageFormat::Png).unwrap();
            base64::engine::general_purpose::STANDARD.encode(png.into_inner())
        };
        image::RgbImage::new(1020, 700).save(log.home.path().join("wide.png")).unwrap();
        log.start(0, "画像を出して".into());
        log.push(AgentEvent::OutputImages {
            turn_id: "turn-0".into(), item_id: "image".into(), tool: false,
            images: vec![ConversationImage { label: "図".into(), source: ImageSource::Base64(encoded(1020, 200).into()) }],
        });
        log.message(0, "reply", ItemKind::AgentMessage,
            format!("本文の画像です。\n\n![図]({})\n\n![消えた図](/missing/image.png)", log.home.path().join("wide.png").display()));
        log.complete(0);
        let root = log.open();
        let (view, cx) = cx.add_window_view(|_, _| root);
        select_thread(&view, cx, 1400.);
        let mut tops = None;
        each_frame(cx, |cx| {
            let Some(bounds) = cx.debug_bounds("assistant-message") else { return };
            let image = cx.debug_bounds("transcript-image-thumbnail").unwrap();
            assert_eq!(*tops.get_or_insert((bounds, image)), (bounds, image), "decoding an image moved the transcript");
        });
        assert!(tops.is_some());
        assert!(cx.update(|_, cx| crate::transcript_image::test_decodes(cx)) >= 2);
        drop(view);
    }

    #[gpui::test]
    fn detail_is_shown_even_when_the_log_grows_during_each_load(cx: &mut gpui::TestAppContext) {
        let mut log = GrowingThread::new("h-busy-thread");
        log.start(0, "質問".into());
        let root = log.open();
        let (view, cx) = cx.add_window_view(|_, _| root);
        select_thread(&view, cx, 720.);
        each_frame(cx, |_| {});
        log.message(0, "reply", ItemKind::AgentMessage, "作業中の返答".into());
        view.update(cx, |root, cx| {
            root.refresh.detail_source_revision += 1;
            root.refresh_detail(cx);
        });
        let clock = cx.executor();
        for _ in 0..200 {
            view.update(cx, |root, _| {
                if root.refresh.detail_busy {
                    root.refresh.detail_source_revision += 1;
                }
            });
            assert!(clock.tick());
            if view.read_with(cx, |root, _| root.list.selected_detail().unwrap().turns[0].items.len() == 2) {
                return;
            }
        }
        panic!("each new event discarded the finished load");
    }

    #[gpui::test]
    fn detail_message_jumps_cross_history_stubs_in_both_directions(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::TurnOutcome;
        use session_list::TranscriptRow;
        let clock = cx.executor();
        let home = tempfile::tempdir().unwrap();
        let id = ThreadId("h-message-jump".into());
        for turn in 0..24 {
            let turn_id = format!("turn-{turn}");
            let message = |item_id: &str, kind| AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: item_id.into(), phase: ItemPhase::Completed,
                kind, text: format!("{item_id} {turn}"), exit_code: None, outcome: None,
            };
            let events = [
                AgentEvent::TurnStarted { turn_id: turn_id.clone() },
                message("user", ItemKind::UserMessage),
                message("reply", ItemKind::AgentMessage),
                AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
            ];
            for (offset, event) in events.into_iter().enumerate() {
                let seq = turn * 4 + offset as u64 + 1;
                event_replay::append(home.path(), &ThreadEvent { thread_id: id.clone(), seq, at_ms: seq, event }).unwrap();
            }
        }
        let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(list.sessions);
            root.list.select(0);
            root.desktop_services = true;
            root.refresh.home = Some(home.path().to_owned());
            root.refresh.owned_watcher = Some(watcher);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(640.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let update_history = |cx: &mut gpui::VisualTestContext| {
            draw(cx);
            cx.run_until_parked();
            clock.advance_clock(Duration::from_millis(40));
            cx.run_until_parked();
        };
        for _ in 0..4 {
            update_history(cx);
        }
        view.read_with(cx, |root, _| assert!(root.history_stubs().unwrap().contains_key(&0)));

        let jump = |cx: &mut gpui::VisualTestContext, command, turn, item| {
            view.update(cx, |root, cx| {
                root.dispatch(command).unwrap();
                cx.notify();
            });
            let expected = TranscriptRow::Item(turn, item);
            for _ in 0..8 {
                update_history(cx);
                if view.read_with(cx, |root, _| root.message_jump.as_ref().is_some_and(|jump| jump.target == expected)) {
                    break;
                }
            }
            draw(cx);
            view.read_with(cx, |root, _| {
                assert_eq!(root.message_jump.as_ref().map(|jump| &jump.target), Some(&expected));
                let index = root.detail_rows.iter().position(|row| *row == expected).unwrap() + 1;
                if let Some(bounds) = root.detail_list.bounds_for_item(index) {
                    assert!(root.detail_list.viewport_bounds().contains(&bounds.center()), "{expected:?}");
                } else {
                    assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count(),
                        "unmeasured jump target {expected:?}");
                }
            });
            assert!(cx.debug_bounds("detail").unwrap().contains(
                &cx.debug_bounds("transcript-message-focus").unwrap().center()));
        };
        for turn in (0..24).rev() {
            jump(cx, "detail.prevMessage", turn, 1);
            jump(cx, "detail.prevMessage", turn, 0);
        }
        jump(cx, "detail.prevMessage", 0, 0);
        for turn in 0..24 {
            if turn > 0 {
                jump(cx, "detail.nextMessage", turn, 0);
            }
            jump(cx, "detail.nextMessage", turn, 1);
        }
        view.update(cx, |root, cx| {
            root.dispatch("detail.nextMessage").unwrap();
            cx.notify();
        });
        update_history(cx);
        view.read_with(cx, |root, _| {
            assert!(root.message_jump.is_none());
            assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
        });
        for _ in 0..4 {
            update_history(cx);
        }
        view.update(cx, |root, cx| {
            assert!(!root.refresh.detail_busy);
            // Keep the stubs but make a new history load unavailable.
            root.desktop_services = false;
            let stub = root.detail_rows.iter().position(|row| matches!(row, TranscriptRow::History(_))).unwrap();
            root.detail_list.scroll_to(gpui::ListOffset { item_ix: stub + 2, offset_in_item: px(0.) });
            root.dispatch("detail.prevMessage").unwrap();
            assert!(matches!(root.message_jump.as_ref().map(|jump| &jump.target), Some(TranscriptRow::History(_))));
            cx.notify();
        });
        draw(cx);
        assert!(view.read_with(cx, |root, _| root.message_jump.is_none()));
    }

    #[gpui::test]
    fn loading_a_history_placeholder_keeps_the_offset_into_its_turn(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::TurnOutcome;
        let clock = cx.executor();
        let home = tempfile::tempdir().unwrap();
        let id = ThreadId("h-history-offset".into());
        for turn in 0..40 {
            let turn_id = format!("turn-{turn}");
            let events = [
                AgentEvent::TurnStarted { turn_id: turn_id.clone() },
                AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: "prompt".into(), phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage, text: format!("offset-fixture-{turn}"),
                    exit_code: None, outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
            ];
            for (index, event) in events.into_iter().enumerate() {
                let seq = turn * 3 + index as u64 + 1;
                event_replay::append(home.path(), &ThreadEvent {
                    thread_id: id.clone(), seq, at_ms: seq, event,
                }).unwrap();
            }
        }
        let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(list.sessions);
            root.list.select(0);
            root.desktop_services = true;
            root.refresh.home = Some(home.path().to_owned());
            root.refresh.owned_watcher = Some(watcher);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        let settle = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..4 {
                cx.update(|window, cx| window.draw(cx).clear());
                cx.run_until_parked();
                clock.advance_clock(Duration::from_millis(40));
                cx.run_until_parked();
            }
        };
        settle(cx);

        let (turn, placeholder_ix) = view.read_with(cx, |root, _| {
            root.detail_rows.iter().enumerate()
                .find_map(|(index, row)| match row {
                    session_list::TranscriptRow::History(turn) => Some((*turn, index)),
                    _ => None,
                })
                .expect("transcript should contain an unloaded history placeholder")
        });
        view.update(cx, |root, cx| {
            root.detail_list.scroll_to(gpui::ListOffset {
                item_ix: placeholder_ix + 1,
                offset_in_item: px(20.),
            });
            cx.notify();
        });
        settle(cx);

        view.read_with(cx, |root, _| {
            assert!(!root.history_stubs().unwrap().contains_key(&turn));
            let top = root.detail_list.logical_scroll_top();
            let row = &root.detail_rows[top.item_ix - 1];
            assert_eq!(row.turn_pos(), turn);
            assert_eq!(row, &session_list::TranscriptRow::Item(turn, 0));
            assert!((f32::from(top.offset_in_item) - 20.).abs() <= 1.,
                "expected to keep a 20pt turn offset, got {}pt", f32::from(top.offset_in_item));
        });
    }

    #[gpui::test]
    fn owned_history_loads_old_turns_visible_above_short_recent_turns(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::TurnOutcome;
        let clock = cx.executor();
        let home = tempfile::tempdir().unwrap();
        let id = ThreadId("h-short-tail".into());
        // Background turns have no prompt, so their placeholders have no title.
        let mut seq = 0;
        for turn in 0..12 {
            let turn_id = format!("turn-{turn}");
            let events = [
                AgentEvent::TurnStarted { turn_id: turn_id.clone() },
                AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: "reply".into(), phase: ItemPhase::Completed,
                    kind: ItemKind::AgentMessage, text: format!("short-reply-{turn}"),
                    exit_code: None, outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
            ];
            for event in events {
                seq += 1;
                event_replay::append(home.path(), &ThreadEvent {
                    thread_id: id.clone(), seq, at_ms: seq, event,
                }).unwrap();
            }
        }
        let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(list.sessions);
            root.list.select(0);
            root.desktop_services = true;
            root.refresh.home = Some(home.path().to_owned());
            root.refresh.owned_watcher = Some(watcher);
            root
        });
        cx.simulate_resize(gpui::size(px(960.), px(900.)));
        for _ in 0..8 {
            cx.update(|window, cx| window.draw(cx).clear());
            cx.run_until_parked();
            clock.advance_clock(Duration::from_millis(40));
            cx.run_until_parked();
        }
        view.read_with(cx, |root, _| {
            assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
            let recent = 12 - event_replay::RECENT_TURNS;
            let session = root.list.selected_session().unwrap();
            assert!(!session.turns[recent - 1].items.is_empty(), "visible placeholder stayed blank");
            assert!(root.detail_rows.contains(&session_list::TranscriptRow::Item(recent - 1, 0)));
        });
    }

    #[test]
    fn short_incremental_list_updates_stay_out_of_the_log() {
        assert_eq!(owned_load_logged(false, Duration::from_millis(3)), cfg!(feature = "bench"));
        assert!(owned_load_logged(false, Duration::from_millis(50)));
        assert!(owned_load_logged(true, Duration::ZERO));
    }

    #[gpui::test]
    fn hooks_of_old_turns_are_read_only_while_a_panel_lists_them(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{HookStatus, TurnOutcome};
        let clock = cx.executor();
        let home = tempfile::tempdir().unwrap();
        for id in ["h-hooks", "h-other"] {
            let events = (0..12).flat_map(|turn| {
                let turn_id = format!("turn-{turn}");
                [
                    AgentEvent::TurnStarted { turn_id: turn_id.clone() },
                    AgentEvent::Item {
                        turn_id: turn_id.clone(), item_id: "hook".into(), phase: ItemPhase::Completed,
                        kind: ItemKind::Hook {
                            event: "PreToolUse".into(), label: "hook".into(), status: HookStatus::Succeeded,
                            source: None, duration_ms: None,
                        },
                        text: format!("output {turn}"), exit_code: Some(0), outcome: None,
                    },
                    AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
                ]
            });
            for (index, event) in events.enumerate() {
                let seq = index as u64 + 1;
                event_replay::append(home.path(), &ThreadEvent { thread_id: ThreadId(id.into()), seq, at_ms: seq, event }).unwrap();
            }
        }
        let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
        let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(list.sessions);
            root.list.select(0);
            root.desktop_services = true;
            root.refresh.home = Some(home.path().to_owned());
            root.refresh.owned_watcher = Some(watcher);
            root
        });
        let settle = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..4 {
                cx.update(|window, cx| window.draw(cx).clear());
                cx.run_until_parked();
                clock.advance_clock(Duration::from_millis(40));
                cx.run_until_parked();
            }
        };
        let outputs = |root: &RootView| root.panel_turns().flat_map(|(_, items)| items).filter_map(|item| match item {
            TurnItem::Hook(run) => Some(run.output.clone()),
            _ => None,
        }).collect::<Vec<_>>();
        let all: Vec<_> = (0..12).map(|turn| format!("output {turn}")).collect();
        settle(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.history_stubs().unwrap()[&0].hook_count, 1);
            assert!(root.refresh.hooks.is_none());
        });

        view.update(cx, |root, cx| { root.show_panel_tab(PanelTab::Hooks); cx.notify(); });
        view.read_with(cx, |root, _| assert!(root.history_hooks_loading()));
        settle(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.history_hooks_loading());
            assert_eq!(outputs(root), all);
        });

        view.update(cx, |root, cx| { root.fill.prefs.right_panel.open = false; root.list.select(1); cx.notify(); });
        settle(cx);
        view.read_with(cx, |root, _| assert!(root.refresh.hooks.is_none()));
    }

    #[test]
    fn phone_reloads_evicted_history_without_removing_sidebar_rows() {
        let home = super::super::tests::temp_home("owned-history-cap");
        for index in 0..OWNED_HISTORY_CACHE + 2 {
            let id = format!("h-cache-{index:03}");
            let event = ThreadEvent {
                thread_id: ThreadId(id.clone()),
                seq: 1,
                at_ms: 1,
                event: AgentEvent::Item {
                    turn_id: "turn".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
                    kind: ItemKind::UserMessage, text: id, exit_code: None, outcome: None,
                },
            };
            hisyocode_core::events::append(&home, &event).unwrap();
        }
        let mut root = RootView::new();
        root.load_phone_test_home(home);
        assert_eq!(root.list.sessions.len(), OWNED_HISTORY_CACHE + 2);
        let watcher = root.refresh.owned_watcher.as_ref().unwrap();
        let cache = watcher.histories.lock().unwrap();
        let retained = cache.entries.values().filter(|entry| entry.replay.lock().unwrap().history.is_some()).count();
        assert_eq!(retained, OWNED_HISTORY_CACHE);
        let (id, _) = cache.entries.iter().find(|(_, entry)| entry.replay.lock().unwrap().history.is_none()).unwrap();
        let id = id.clone();
        drop(cache);
        let (session, count) = root.phone_history().unwrap()(&id, None, 25).unwrap();
        assert_eq!(count, 1);
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item, TurnItem::UserMessage { text } if text == &id
        )));
    }

    #[test]
    fn app_watcher_loads_owned_history_and_ignores_provider_roots() {
        let home = super::super::tests::temp_home("owned-watch");
        let claude = home.join(".claude/projects/proj/external-claude.jsonl");
        let codex = home.join(".codex/sessions/2026/11/28/rollout-2026-11-28T12-00-00-external.jsonl");
        let child = home.join(".claude/projects/proj/native-owned/subagents/agent-provider-child.jsonl");
        for (path, row) in [
            (&claude, r#"{"type":"user","sessionId":"external-claude","cwd":"/external/claude","message":{"role":"user","content":"external Claude"}}"#),
            (&codex, r#"{"timestamp":"2026-11-28T12:00:00Z","type":"session_meta","payload":{"id":"external-codex","cwd":"/external/codex"}}"#),
            (&child, r#"{"type":"user","sessionId":"native-owned","agentId":"provider-child","cwd":"/owned","message":{"role":"user","content":"provider child"}}"#),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("{row}\n")).unwrap();
        }

        let mut rollout = std::fs::OpenOptions::new().append(true).open(&codex).unwrap();
        rollout.write_all(br#"{"timestamp":"2026-11-28T12:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"external Codex"}]}}"#).unwrap();
        rollout.write_all(b"\n").unwrap();

        let event = |seq, event| ThreadEvent {
            thread_id: ThreadId("h-owned".into()),
            seq,
            at_ms: seq,
            event,
        };
        event_replay::persist(&home, &event(1, AgentEvent::Started {
            native_session_id: "native-owned".into(),
            model: "demo".into(),
        }), Some(&MetaHint {
            agent: "claude".into(),
            cwd: Some("/owned".into()),
            ..Default::default()
        })).unwrap();

        event_replay::persist(&home, &event(2, AgentEvent::Item {
            turn_id: "turn-1".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage, text: "owned prompt".into(), exit_code: None, outcome: None,
        }), None).unwrap();

        let mut list = session_list::load_owned(&home, None);
        assert_eq!(list.sessions.len(), 1);
        list.select(0);
        let detail = list.selected_session().unwrap();
        assert_eq!(detail.id.0, "h-owned");
        assert_eq!(detail.title.as_deref(), Some("owned prompt"));
        assert_eq!(detail.cwd.as_deref(), Some(Path::new("/owned")));

        let watcher = OwnedWatcher::start(home.clone(), None).unwrap();
        assert_eq!(watcher._watcher.root(), hisyocode_core::events::events_dir(&home));
        let initial = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(initial.sessions.len(), 1);
        assert_eq!(initial.sessions[0].id.0, "h-owned");
        let mut root = RootView::with_sessions(initial.sessions);
        root.dispatch("palette.open").unwrap();
        root.type_text("external");
        let items = crate::palette::collect_with(
            &root.palette.query, &root.list.sessions, root.sidebar.now_ms, None, |_| None,
        );
        assert!(items.iter().all(|item| item.thread_key.is_none()));

        for path in [claude, codex, child] {
            let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            writeln!(file, "{{}}").unwrap();
        }
        assert!(matches!(watcher.results.recv_timeout(Duration::from_millis(650)),
            Err(mpsc::RecvTimeoutError::Timeout)));

        event_replay::persist(&home, &event(3, AgentEvent::Title { title: "app updated".into() }), None).unwrap();
        let updated = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(updated.sessions.len(), 1);
        assert_eq!(updated.sessions[0].title.as_deref(), Some("app updated"));
        drop(watcher);
        std::fs::remove_dir_all(home).unwrap();
    }
}
