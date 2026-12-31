use super::*;

pub(super) struct OwnedWatcher {
    pub(super) _watcher: hisyocode_core::watch::OwnedEventWatcher,
    pub(super) resident_changes: Option<(hisyocode_core::agent::Supervisor, hisyocode_core::agent::SubscriptionId)>,
    pub(super) results: OwnedResults,
    pub(super) histories: Arc<Mutex<OwnedHistories>>,
}

impl Drop for OwnedWatcher {
    fn drop(&mut self) {
        if let Some((supervisor, subscription)) = &self.resident_changes {
            supervisor.unsubscribe(*subscription);
        }
    }
}

pub(super) struct OwnedUpdate {
    pub(super) list: SessionList,
    pub(super) changed: BTreeSet<ThreadKey>,
}

pub(super) struct OwnedResults {
    pub(super) latest: Arc<Mutex<Option<OwnedUpdate>>>,
    pub(super) wake: mpsc::Receiver<()>,
    pub(super) previews: mpsc::Receiver<Session>,
}

impl OwnedResults {
    pub(super) fn try_recv(&self) -> Result<OwnedUpdate, mpsc::TryRecvError> {
        loop {
            self.wake.try_recv()?;
            if let Some(update) = self.latest.lock().unwrap().take() {
                return Ok(update);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn recv_timeout(&self, timeout: Duration) -> Result<SessionList, mpsc::RecvTimeoutError> {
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
pub(super) struct OwnedHistories {
    pub(super) entries: BTreeMap<String, OwnedEntry>,
    pub(super) selected: Option<String>,
    pub(super) selected_replay: Option<Arc<Mutex<OwnedReplay>>>,
    pub(super) selection_revision: u64,
}

pub(super) const OWNED_HISTORY_CACHE: usize = 48;

pub(super) type OwnedNotice = ((u64, u64), TurnNotice);

impl OwnedHistories {
    pub(super) fn shared_replay(&mut self, id: &str) -> Option<Arc<Mutex<OwnedReplay>>> {
        let entry = self.entries.get_mut(id)?;
        entry.used = Instant::now();
        Some(entry.replay.clone())
    }

    /// A reader holding this history drops the window itself in `release_replay`.
    pub(super) fn deselect(&self, id: &str) {
        let Some(entry) = self.entries.get(id) else { return };
        if let Ok(mut replay) = entry.replay.try_lock() {
            replay.deselect();
        }
    }

    pub(super) fn trim(&self, limit: usize) -> usize {
        let mut retained: Vec<_> = self.entries.iter()
            .filter(|(id, entry)| {
                self.selected.as_ref() != Some(*id)
                    && !entry.stamp.execution.is_some_and(|(status, _)| !status.is_exited())
            })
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
pub(super) fn release_replay(histories: &Mutex<OwnedHistories>, id: &str, mut replay: MutexGuard<'_, OwnedReplay>) {
    let cache = histories.lock().unwrap();
    if cache.selected.as_deref() != Some(id) {
        replay.deselect();
    }
    drop(replay);
}

/// One thread's history. The watcher, the open conversation and the phone take turns updating it,
/// so each of them reads only what was appended. Never wait for it while holding `OwnedHistories`.
#[derive(Default)]
pub(super) struct OwnedReplay {
    pub(super) history: Option<History>,
    pub(super) last_event: Option<(u64, u64)>,
    pub(super) notified_event: Option<(u64, u64)>,
    pub(super) pending_notices: Vec<OwnedNotice>,
}

impl OwnedReplay {
    pub(super) fn deselect(&mut self) {
        if let Some(history) = &mut self.history {
            history.deselect();
        }
    }

    pub(super) fn refresh(&mut self, home: &Path, id: &str) -> Result<&mut History, String> {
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

pub(super) struct OwnedEntry {
    pub(super) replay: Arc<Mutex<OwnedReplay>>,
    pub(super) stamp: HistoryStamp,
    pub(super) summary: Session,
    pub(super) reconnectable: bool,
    pub(super) activity: Option<hisyocode_core::desktop::notify::Activity>,
    pub(super) title_input: hisyocode_core::session::titles::Input,
    pub(super) used: Instant,
    pub(super) external_writer: Option<ExternalWriter>,
}

#[derive(Clone)]
pub(super) struct ExternalWriter {
    pub(super) provider: String,
    pub(super) location: hisyocode_core::agent::location::Location,
    pub(super) native_id: String,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct HistoryStamp {
    pub(super) log: Option<(u64, std::time::SystemTime, u64)>,
    pub(super) meta: Option<(u64, std::time::SystemTime, u64)>,
    pub(super) pending: Result<Option<BTreeSet<String>>, hisyocode_core::agent::AgentError>,
    pub(super) execution: Option<(hisyocode_core::agent::SessionStatus, u64)>,
}

impl HistoryStamp {
    pub(super) fn read(home: &Path, id: &str, supervisor: Option<&hisyocode_core::agent::Supervisor>) -> Self {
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

pub(super) struct PendingOwnedReplay {
    pub(super) id: String,
    pub(super) stamp: HistoryStamp,
    pub(super) replay: Arc<Mutex<OwnedReplay>>,
}

impl PendingOwnedReplay {
    /// Returns nothing when the log cannot be read. The next change retries it.
    pub(super) fn load(
        self, home: &Path, supervisor: Option<&hisyocode_core::agent::Supervisor>,
        histories: &Mutex<OwnedHistories>, notice_since: Option<u64>, started: Instant,
    ) -> Option<(String, OwnedEntry, Vec<crate::fill::TurnEvent>)> {
        let Self { id, stamp, replay: shared } = self;
        let mut replay = shared.lock().unwrap();
        let initial = notice_since.is_none() && replay.history.is_none();
        let preview = if initial { History::initial_summary(home, &id) } else { Ok(None) };
        let read = preview.and_then(|preview| {
            if let Some(initial) = preview {
                replay.last_event = initial.marker;
                replay.notified_event = initial.marker;
                return Ok((initial.summary, initial.process_started_seq, initial.activity, initial.title_input, initial.meta));
            }
            replay.refresh(home, &id).map(|history| {
                let (summary, process_started_seq) = history.summary_raw();
                (summary, process_started_seq, history.activity(), history.title_input().clone(), history.meta().cloned())
            })
        });
        let notices = if read.is_ok() { replay.take_notices(notice_since) } else { Vec::new() };
        release_replay(histories, &id, replay);
        let (mut summary, process_started_seq, activity, title_input, meta) = match read {
            Ok(read) => read,
            Err(error) => {
                hisyocode_core::dlog::err("app.owned.read", &error);
                return None;
            }
        };
        let provider = summary.agent.runtime_name().to_owned();
        let location = summary.location.clone().unwrap_or_default();
        let native_id = summary.id.0.clone();
        let supervisor_owns = stamp.execution.is_some_and(|(status, _)| !status.is_exited());
        let external_writer = (!supervisor_owns && hisyocode_core::agent::history_writer_active(
            home, &id, &provider, &location, &native_id,
        )).then_some(ExternalWriter { provider, location, native_id });
        if notice_since.is_none() {
            let supervisor = if initial && matches!(&stamp.pending, Ok(None)) && !supervisor_owns {
                None
            } else {
                supervisor
            };
            hisyocode_core::event_replay::finish_initial_summary(home, &id, supervisor, &mut summary, process_started_seq);
        } else if summary.agent == hisyocode_core::session::AgentKind::Claude {
            hisyocode_core::event_replay::finish_summary(home, &id, meta.as_ref(), supervisor, &mut summary, process_started_seq);
        } else {
            hisyocode_core::event_replay::finish_summary_pending(home, &id, meta.as_ref(), &stamp.pending, &mut summary);
        }
        let (mut summary, reconnectable) = if notice_since.is_none() {
            session_list::finish_owned_summary_thread(home, &id, summary)
        } else {
            session_list::finish_owned_thread(home, &id, summary)
        };
        let key = ThreadKey::of(&summary);
        let notices = notices.into_iter().map(|(marker, notice)| (key.clone(), marker, notice)).collect();
        if summary.turns.len() > 1 {
            summary.turns = summary.turns.pop().into_iter().collect();
        }
        Some((id, OwnedEntry {
            replay: shared, stamp, summary, reconnectable, activity, title_input, used: started, external_writer,
        }, notices))
    }
}

fn external_writer_recheck_after(histories: &Mutex<OwnedHistories>) -> Option<Duration> {
    histories.lock().unwrap().entries.values().any(|entry| entry.external_writer.is_some())
        .then_some(Duration::from_millis(750))
}

impl OwnedWatcher {
    pub(in crate::root) fn recheck_thread(&self, id: String) -> bool {
        let known = {
            let mut histories = self.histories.lock().unwrap();
            if let Some(entry) = histories.entries.get_mut(&id) {
                entry.stamp.log = None;
                true
            } else {
                false
            }
        };
        if known {
            let notify = self._watcher.change_notifier();
            notify(hisyocode_core::watch::OwnedChanges { ids: BTreeSet::from([id]), full: false });
        }
        known
    }

    pub(super) fn start(home: PathBuf, supervisor: Option<hisyocode_core::agent::Supervisor>) -> std::io::Result<Self> {
        let (finished, wake) = mpsc::sync_channel(1);
        let latest: Arc<Mutex<Option<OwnedUpdate>>> = Arc::new(Mutex::new(None));
        let (preview_tx, preview_rx) = mpsc::channel();
        let published = latest.clone();
        let histories = Arc::new(Mutex::new(OwnedHistories::default()));
        let watched = histories.clone();
        let mut first = true;
        let started_at = hisyocode_core::sys::now_ms();
        let subscription_owner = supervisor.as_ref().map(|supervisor| supervisor.handle());
        let watcher = hisyocode_core::watch::start_owned_changes(home.clone(), move |changes| {
            let started = Instant::now();
            let mut changed = BTreeSet::new();
            let mut force_recheck = BTreeSet::new();
            let timer_recheck = !changes.full && changes.ids.is_empty();
            if timer_recheck {
                let writers = watched.lock().unwrap().entries.iter()
                    .filter_map(|(id, entry)| entry.external_writer.as_ref().map(|writer| (
                        id.clone(), writer.provider.clone(), writer.location.clone(), writer.native_id.clone(),
                    )))
                    .collect::<Vec<_>>();
                for (id, provider, location, native_id) in writers {
                    if !hisyocode_core::agent::history_writer_active(&home, &id, &provider, &location, &native_id) {
                        force_recheck.insert(id);
                    }
                }
            }
            let full = changes.full;
            let ids = if timer_recheck {
                Vec::new()
            } else if full {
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
            if full && first {
                for id in ids.iter().rev() {
                    if let Some(meta) = hisyocode_core::event_replay::load_meta(&home, id) {
                        let mut session = hisyocode_core::event_replay::session_from_events(id, Some(&meta), &[]);
                        session.id.0 = id.clone();
                        session.started_at = hisyocode_core::events::log_path(&home, id).ok()
                            .and_then(|path| std::fs::metadata(path).ok())
                            .and_then(|metadata| metadata.created().ok())
                            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|elapsed| elapsed.as_millis() as u64);
                        let _ = preview_tx.send(session);
                    }
                }
            }
            let mut ids = ids;
            ids.extend(force_recheck.iter().cloned());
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
                    } else if force_recheck.contains(&id) || cache.entries.get(&id).is_none_or(|entry| entry.stamp != stamp) {
                        pending.push((id, stamp));
                    }
                }
                (pending, changed.len())
            };
            let stat_time = stat_started.elapsed();
            let replay_started = Instant::now();
            let first_pass = std::mem::take(&mut first);
            if pending.is_empty() && !first_pass && deleted == 0 {
                return (true, external_writer_recheck_after(&watched));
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
                let results: Vec<_> = if work.len() < 2 {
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
                    if cache.selected.as_deref() == Some(&id) {
                        if let Some(replay) = cache.selected_replay.take() {
                            entry.replay = replay;
                        }
                    }
                    replaced.extend(cache.entries.insert(id, entry));
                }
                cache.trim(OWNED_HISTORY_CACHE);
                drop(cache);
                drop(replaced);
            }
            if !first_pass && replayed == 0 && deleted == 0 {
                return (true, external_writer_recheck_after(&watched));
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
                if entry.external_writer.is_some() {
                    list.external_writers.insert(ThreadKey::of(&entry.summary));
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
            (
                !matches!(finished.try_send(()), Err(mpsc::TrySendError::Disconnected(_))),
                external_writer_recheck_after(&watched),
            )
        })?;
        hisyocode_core::dlog::kv("app.owned.watch", &[("root", &watcher.root().to_string_lossy())]);
        let resident_changes = subscription_owner.and_then(|supervisor| {
            supervisor.subscribe_history_changes(watcher.change_notifier())
                .map(|subscription| (supervisor, subscription))
        });
        Ok(Self { _watcher: watcher, resident_changes, results: OwnedResults { latest, wake, previews: preview_rx }, histories })
    }
}

/// A short incremental update runs about once a second. The bench counts every update from the log.
pub(super) fn owned_load_logged(full: bool, elapsed: Duration) -> bool {
    cfg!(feature = "bench") || full || elapsed >= Duration::from_millis(50)
}

#[cfg(test)]
mod trim_tests {
    use super::*;
    use hisyocode_core::agent::SessionStatus;

    fn make_entry(home: &Path, id: &str, status: Option<SessionStatus>, used: Instant) -> OwnedEntry {
        let history = History::new(home, id);
        let summary = history.summary_raw().0;
        let replay = Arc::new(Mutex::new(OwnedReplay {
            history: Some(history),
            ..Default::default()
        }));
        OwnedEntry {
            replay,
            stamp: HistoryStamp {
                log: None,
                meta: None,
                pending: Ok(None),
                execution: status.map(|status| (status, 1)),
            },
            summary,
            reconnectable: false,
            activity: None,
            title_input: Default::default(),
            used,
            external_writer: None,
        }
    }

    #[test]
    fn trim_pins_non_exited_threads_and_evicts_oldest_exited_threads() {
        let home = tempfile::tempdir().unwrap();
        let base = Instant::now();
        let mut cache = OwnedHistories::default();
        cache.entries.insert("active".into(), make_entry(home.path(), "active", Some(SessionStatus::Running), base));
        cache.entries.insert("idle".into(), make_entry(home.path(), "idle", Some(SessionStatus::Idle), base + Duration::from_secs(1)));
        cache.entries.insert("exited-old".into(), make_entry(home.path(), "exited-old", Some(SessionStatus::Exited { code: Some(0) }), base + Duration::from_secs(2)));
        cache.entries.insert("exited-new".into(), make_entry(home.path(), "exited-new", None, base + Duration::from_secs(3)));

        assert_eq!(cache.trim(1), 1);
        assert!(cache.entries["active"].replay.lock().unwrap().history.is_some());
        assert!(cache.entries["idle"].replay.lock().unwrap().history.is_some());
        assert!(cache.entries["exited-old"].replay.lock().unwrap().history.is_none());
        assert!(cache.entries["exited-new"].replay.lock().unwrap().history.is_some());
    }
}
