use super::*;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};

use hisyocode_core::{diff_comments, extra, project_meta, settings_layers};
use hisyocode_core::usage_history::ThreadBreakdown;

#[derive(Default)]
pub(super) struct RefreshState {
    owned_watcher: Option<OwnedWatcher>,
    first_list_paint: Option<std::time::Instant>,
    pub revision: u64,
    pub(super) reconnecting: BTreeSet<ThreadKey>,
    last_connection_selection: Option<ThreadKey>,
    home: Option<PathBuf>,
    detail_busy: bool,
    detail: Option<(ThreadKey, u64)>,
    detail_has_rates: bool,
    prices: Arc<Mutex<crate::usage_pricing::PriceMemo>>,
    remote_prices: Arc<Mutex<crate::usage_pricing::PriceMemo>>,
    remote_price_busy: bool,
    pub remote_usage: Option<(ThreadKey, Arc<ThreadBreakdown>)>,
    pub usage: Option<Arc<ThreadBreakdown>>,
    pub compact_threshold: Option<u64>,
    thresholds: Arc<Mutex<Thresholds>>,
    frame_busy: bool,
    pub frame: FrameData,
    project_revision: u64,
    live_busy: bool,
    schedule_busy: bool,
    git_busy: bool,
    pr_busy: BTreeSet<(PathBuf, u64)>,
    terminals_saving: bool,
    pub(super) queue_sending: Option<String>,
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
    results: mpsc::Receiver<SessionList>,
}

#[derive(PartialEq, Eq)]
struct HistoryStamp {
    log: Option<(u64, std::time::SystemTime)>,
    meta: Option<(u64, std::time::SystemTime)>,
    pending: Option<BTreeSet<String>>,
}

impl HistoryStamp {
    fn read(home: &Path, id: &str, supervisor: Option<&hisyocode_core::agent::Supervisor>) -> Self {
        let stamp = |path: Result<PathBuf, &'static str>| {
            let meta = std::fs::metadata(path.ok()?).ok()?;
            Some((meta.len(), meta.modified().ok()?))
        };
        Self {
            log: stamp(hisyocode_core::events::log_path(home, id)),
            meta: stamp(hisyocode_core::event_replay::meta_path(home, id)),
            pending: supervisor.and_then(|supervisor| supervisor.pending_ids(&ThreadId(id.to_owned()))),
        }
    }
}

impl OwnedWatcher {
    fn start(home: PathBuf, supervisor: Option<hisyocode_core::agent::Supervisor>) -> std::io::Result<Self> {
        let (finished, results) = mpsc::channel();
        let mut cache = BTreeMap::<String, (HistoryStamp, Session, bool)>::new();
        let mut first = true;
        let watcher = hisyocode_core::watch::start_owned(home.clone(), move || {
            let started = std::time::Instant::now();
            let mut next = BTreeMap::new();
            let mut replayed = 0;
            for id in hisyocode_core::event_replay::list_thread_ids(&home) {
                let stamp = HistoryStamp::read(&home, &id, supervisor.as_ref());
                let entry = match cache.remove(&id) {
                    Some(entry) if entry.0 == stamp => Some(entry),
                    _ => {
                        replayed += 1;
                        session_list::load_owned_thread(&home, &id, supervisor.as_ref())
                            .map(|(session, reconnectable)| (stamp, session, reconnectable))
                    }
                };
                if let Some(entry) = entry {
                    next.insert(id, entry);
                }
            }
            let changed = std::mem::take(&mut first) || replayed != 0 || !cache.is_empty();
            cache = next;
            if !changed {
                return true;
            }
            let mut list = SessionList::new(Vec::with_capacity(cache.len()));
            for (_, session, reconnectable) in cache.values() {
                if *reconnectable {
                    list.reconnectable.insert(ThreadKey::of(session));
                }
                list.sessions.push(session.clone());
            }
            hisyocode_core::dlog::kv("app.owned.load", &[
                ("n", &list.sessions.len().to_string()),
                ("replayed", &replayed.to_string()),
                ("ms", &started.elapsed().as_millis().to_string()),
            ]);
            finished.send(list).is_ok()
        })?;
        hisyocode_core::dlog::kv("app.owned.watch", &[("root", &watcher.root().to_string_lossy())]);
        Ok(Self { _watcher: watcher, results })
    }
}

#[derive(Default)]
pub(crate) struct FrameData {
    pub features: extra::Features,
    pub resolved: Option<settings_layers::Resolved>,
    pub projects: project_meta::Store,
    pub comment_cwd: Option<PathBuf>,
    pub comments: Vec<diff_comments::DiffComment>,
    pub key_bindings: keys::UserKeys,
    pub settings: crate::settings::PanelData,
}

impl RootView {
    pub(super) fn initial_list_pending(&self) -> bool {
        self.refresh.revision == 0 && self.refresh.owned_watcher.is_some()
    }

    pub(super) fn start_owned_list(&mut self, home: PathBuf, started: std::time::Instant) {
        self.refresh.home = Some(home.clone());
        self.desktop_services = true;
        match OwnedWatcher::start(home.clone(), self.live.client().supervisor_handle()) {
            Ok(watcher) => {
                self.refresh.first_list_paint = Some(started);
                self.refresh.owned_watcher = Some(watcher);
            }
            Err(error) => {
                hisyocode_core::dlog::err("app.owned.watch", &error.to_string());
                self.last_error = Some("一覧の変更を見張れない".into());
                self.list = session_list::load_owned(&home, self.live.client().supervisor_handle().as_ref());
                self.refresh.revision += 1;
                self.refresh.first_list_paint = Some(started);
            }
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
        let Some(watcher) = self.refresh.owned_watcher.as_mut() else {
            return;
        };
        let next = match watcher.results.try_recv() {
            Ok(list) => watcher.results.try_iter().last().unwrap_or(list),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.refresh.owned_watcher = None;
                self.last_error = Some("一覧を読み直せない".into());
                cx.notify();
                return;
            }
        };
        let first = self.refresh.revision == 0;
        let selected = self.selected_key();
        let mut old = std::mem::replace(&mut self.list, next);
        self.refresh.revision += 1;
        self.reconcile_owned_list();
        if let Some(key) = selected {
            if let Some(index) = self.list.index_of(&key) {
                self.list.select(index);
                if let Some(detail) = old.take_detail() {
                    if ThreadKey::of(&detail) == key && old.selected_summary() == self.list.selected_summary() {
                        self.list.set_detail(detail);
                    }
                }
            }
        }
        self.refresh_find();
        if first {
            let lost: Vec<_> = self.list.sessions.iter()
                .filter(|session| acp_lost_turn(session))
                .map(ThreadKey::of)
                .collect();
            for key in lost {
                self.reconnect_acp(&key, cx);
            }
        }
        if first && self.term_base.is_some() {
            self.start_meta_hooks(cx);
        }
        cx.notify();
    }

    pub(super) fn can_reconnect_acp(&self, key: &ThreadKey) -> bool {
        self.list.reconnectable.contains(key)
            && !self.refresh.reconnecting.contains(key)
            && !threads::is_deleted(self.sidebar.store.threads.get(key))
            && self.list.index_of(key).is_some_and(|index| {
                self.live.thread_info(&self.list.sessions[index].id.0)
                    .is_none_or(|thread| thread.status.is_exited())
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
            self.reconnect_acp(&key, cx);
        }
    }

    pub(super) fn reconnect_acp(&mut self, key: &ThreadKey, cx: &mut Context<Self>) {
        if !self.can_reconnect_acp(key) {
            return;
        }
        let (Some(index), Some(supervisor), Some(home)) = (
            self.list.index_of(key), self.live.supervisor_handle(), self.refresh.home.clone(),
        ) else { return };
        let session = self.list.sessions[index].clone();
        let id = ThreadId(session.id.0.clone());
        if supervisor.pending_ids(&id).is_some() {
            return;
        }
        // アプリを起動し直すと前回の起動情報が無いので、スレッドに保存した承認方法で再開する。
        let permission = self.session_permission(&session);
        self.refresh.reconnecting.insert(key.clone());
        let key = key.clone();
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move {
                let started = std::time::Instant::now();
                let provider = ProviderId(session_list::runtime_name(&session.agent).into());
                let previous = supervisor.start_meta(&id);
                let result = (|| {
                    let (mut params, seq) = hisyocode_core::event_replay::owned_start_params(
                        &home, &id, &session, permission, &TurnOptions::default(), true,
                    )?;
                    if let Some((_, previous, _)) = previous {
                        params.additional_folders = previous.additional_folders;
                    }
                    supervisor.resume_owned(&provider, params, id.clone(), seq).map_err(|error| error.to_string())
                })();
                hisyocode_core::dlog::kv("agent.acp.reconnect", &[
                    ("thread", &id.0), ("provider", &provider.0),
                    ("result", if result.is_ok() { "connected" } else { "failed" }),
                    ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                ]);
                result
            }).await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.reconnecting.remove(&key);
                match result {
                    Ok(_) => root.refresh_live(cx),
                    Err(error) if root.selected_key().as_ref() == Some(&key) => {
                        root.last_error = Some(error);
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    pub(super) fn refresh_detail(&mut self, cx: &mut Context<Self>) {
        if !self.desktop_services || self.refresh.detail_busy {
            return;
        }
        if self.list.selected_session().is_some_and(|session| {
            self.provisional_owned.contains_key(&session.id.0)
                || self.fresh_launches.contains_key(&ThreadKey::of(session))
        }) {
            return;
        }
        let Some(session) = self.list.selected_session() else {
            return;
        };
        let key = ThreadKey::of(session);
        let revision = self.refresh.revision;
        let has_rates = crate::usage_pricing::rates().is_some();
        if self
            .refresh
            .detail
            .as_ref()
            .is_some_and(|(loaded, rev)| *loaded == key && *rev == revision && self.refresh.detail_has_rates == has_rates)
        {
            return;
        }
        self.refresh.detail_busy = true;
        let home = self
            .refresh
            .home
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let session = session.clone();
        let prices = self.refresh.prices.clone();
        let thresholds = self.refresh.thresholds.clone();
        cx.spawn(async move |this, cx| {
            let (usage, threshold) = cx
                .background_executor()
                .spawn(async move {
                    let prefs = hisyocode_core::model_prefs::load_from(&home);
                    let history = usage_view::load_thread_usage(&home, &session.id.0).ok()
                        .filter(|(replayed, _)| session.usage == replayed.usage)
                        .map(|(_, history)| Arc::new(history));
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
                    (usage, threshold)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                let _span = ui_diagnostics::span("owned.detail.apply");
                root.refresh.detail_busy = false;
                if root.selected_key().as_ref() == Some(&key) {
                    root.refresh.detail = Some((key, revision));
                    root.refresh.detail_has_rates = has_rates;
                    root.refresh.usage = Some(usage);
                    root.refresh.compact_threshold = threshold;
                    root.refresh_suggestions();
                }
                cx.notify();
            });
        })
        .detach();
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

    pub(crate) fn refresh_frame(&mut self, cx: &mut Context<Self>) {
        if self.refresh.frame_busy {
            return;
        }
        self.refresh.frame_busy = true;
        let home = self
            .refresh
            .home
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let cwd = self.active_cwd();
        let comment_cwd = self
            .list
            .selected_session()
            .and_then(|session| session.cwd.clone());
        let settings_open = self.settings.open;
        let settings_cwd = settings_open.then(|| self.settings_project_path()).flatten();
        let project_revision = self.refresh.project_revision;
        cx.spawn(async move |this, cx| {
            let mut frame = cx
                .background_executor()
                .spawn(async move {
                    let resolved = settings_layers::resolve_in(&home, cwd.as_deref());
                    let mut features = extra::get_in(&home);
                    resolved.apply_to(&mut features);
                    let projects = project_meta::load(&home);
                    let comments = comment_cwd
                        .as_deref()
                        .map(|cwd| diff_comments::list(&home, cwd))
                        .unwrap_or_default();
                    let settings = if settings_open {
                        crate::settings::PanelData::load(&home, settings_cwd.as_deref())
                    } else {
                        Default::default()
                    };
                    FrameData {
                        features,
                        resolved: Some(resolved),
                        projects,
                        comment_cwd,
                        comments,
                        key_bindings: keys::load(&home),
                        settings,
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.frame_busy = false;
                if root.refresh.project_revision != project_revision {
                    frame.projects = std::mem::take(&mut root.refresh.frame.projects);
                }
                root.refresh.frame = frame;
                let features = &root.refresh.frame.features;
                root.sidebar.auto_settle_enabled = features.auto_settle;
                root.live
                    .enable_os_notify(features.notify && root.term_base.is_some());
                root.refresh_suggestions();
                root.auto_compact_background(cx);
                cx.notify();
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
        cx.spawn(async move |this, cx| {
            let snapshot = cx
                .background_executor()
                .spawn(async move { poll.fetch() })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.live_busy = false;
                let before = root.live.pending.clone();
                let usage = root.live.usage.clone();
                let threads = root.live.threads.clone();
                if !root.live.finish_poll(snapshot) {
                    return;
                }
                if let Some(session) = root.list.selected_session().filter(|_| root.live.selected_thread.is_none()) {
                    root.live.selected_thread = root.live.threads.iter()
                        .position(|thread| thread.thread_id.0 == session.id.0);
                }
                let provisional = root.refresh_provisional_owned();
                if root.sync_announce() || root.live.pending != before || root.live.usage != usage || root.live.threads != threads || provisional {
                    cx.notify();
                }
                root.flush_queue_background(cx);
            });
        })
        .detach();
    }

    pub(super) fn refresh_schedule_background(&mut self, cx: &mut Context<Self>) {
        if self.refresh.schedule_busy {
            return;
        }
        let Some(cwd) = self.active_cwd() else {
            return;
        };
        self.refresh.schedule_busy = true;
        let now = self.sidebar.now_ms;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { run_schedule(&cwd, now) })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.schedule_busy = false;
                if let Some((action, label)) = result {
                    root.last_action = Some(action);
                    root.last_schedule = Some(label);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_pr_watches(&mut self, ticks: u64, cx: &mut Context<Self>) {
        for watch in &self.pr_watches {
            let key = (watch.cwd.clone(), watch.number);
            if ticks < self.pr_watch_next_tick.get(&key).copied().unwrap_or(0)
                || !self.refresh.pr_busy.insert(key.clone())
            {
                continue;
            }
            self.pr_watch_next_tick
                .insert(key.clone(), ticks.wrapping_add(120));
            cx.spawn(async move |this, cx| {
                let (cwd, number) = key;
                let poll_cwd = cwd.clone();
                let status = cx
                    .background_executor()
                    .spawn(async move { hisyocode_core::pr_open::status(&poll_cwd, Some(number)) })
                    .await;
                let notice = this.update(cx, |root, cx| {
                    root.refresh.pr_busy.remove(&(cwd.clone(), number));
                    let status = status.ok()?;
                    let index = root
                        .pr_watches
                        .iter()
                        .position(|watch| watch.cwd == cwd && watch.number == number)?;
                    if matches!(status.state.as_str(), "MERGED" | "CLOSED") {
                        root.pr_watches.remove(index);
                        root.pr_watch_next_tick.remove(&(cwd, number));
                        return None;
                    }
                    let event = root.pr_watches[index].step(&status)?;
                    use hisyocode_core::notify::Kind;
                    use hisyocode_core::pr_watch::WatchEvent;
                    let (kind, text) = match event {
                        WatchEvent::ChecksDone { passed, failed } if failed.is_empty() => (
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
                    };
                    root.fill.note(text.clone());
                    cx.notify();
                    (root.refresh.frame.features.notify && hisyocode_core::notify::os_enabled()).then_some((kind, text))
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
                && self.sidebar.now_ms.saturating_sub(self.git_status_at) < 3_000)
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
                if root
                    .list
                    .selected_session()
                    .and_then(|session| session.cwd.as_ref())
                    == Some(&cwd)
                {
                    root.git_status_cwd = Some(cwd);
                    root.git_status = Some(status);
                    root.git_status_at = root.sidebar.now_ms;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn poll_terminals_background(&mut self, cx: &mut Context<Self>) {
        for terminal in self.login_terminals.values_mut() {
            let _ = terminal.poll(); // PTY の読み取りはノンブロッキング。
        }
        if self.refresh.terminals_saving || self.login_terminals.is_empty() {
            return;
        }
        let Some(home) = self.term_base.clone() else {
            return;
        };
        let saved: Vec<_> = self
            .login_terminals
            .values()
            .map(|terminal| terminal.saved())
            .collect();
        self.refresh.terminals_saving = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .spawn(async move {
                    for entry in saved {
                        let _ = hisyocode_core::terminal::save(&home, &entry);
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.terminals_saving = false;
                cx.notify();
            });
        })
        .detach();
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

pub(super) fn run_schedule(
    cwd: &Path,
    now: u64,
) -> Option<(hisyocode_core::project_actions::ActionOutput, String)> {
    use hisyocode_core::{project_actions, schedule};
    let jobs = schedule::load(cwd);
    let mut result = None;
    for due in schedule::due(&jobs, now) {
        let current = schedule::load(cwd);
        let Some(job) = current.jobs.iter().find(|job| job.id == due.id) else {
            continue;
        };
        if let Ok(out) = project_actions::run(cwd, &job.action_id) {
            result = Some((out, format!("実行 {}", job.id)));
        }
        let _ = schedule::advance(cwd, &job.id, now);
    }
    result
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

    pub fn usage_for(&self, key: &ThreadKey) -> Option<&Arc<ThreadBreakdown>> {
        self.detail
            .as_ref()
            .filter(|(loaded, _)| loaded == key)
            .and(self.usage.as_ref())
    }

    pub fn compact_threshold_for(&self, key: &ThreadKey) -> Option<u64> {
        self.detail
            .as_ref()
            .filter(|(loaded, _)| loaded == key)
            .and(self.compact_threshold)
    }
}

enum StateSave {
    Queue(QueueStore),
    Preferences(Box<hisyocode_core::ui_prefs::UiPrefs>),
}

pub(super) struct StateWriter {
    sender: Option<mpsc::Sender<StateSave>>,
    errors: mpsc::Receiver<String>,
    worker: Option<std::thread::JoinHandle<()>>,
    queue_loaded: bool,
}

impl StateWriter {
    pub fn save_queue(&self, queue: &QueueStore) {
        if let Some(sender) = self.sender.as_ref().filter(|_| self.queue_loaded) {
            let _ = sender.send(StateSave::Queue(queue.clone()));
        }
    }
}

impl Drop for StateWriter {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl RootView {
    pub(super) fn start_state_writer(&mut self, home: PathBuf) {
        let queue_loaded = match QueueStore::load(&home) {
            Ok(queue) => {
                self.queue = queue;
                true
            }
            Err(error) => {
                hisyocode_core::dlog::err("queue.load", error);
                self.last_error = Some("キューを読めない".into());
                false
            }
        };
        let (sender, snapshots) = mpsc::channel();
        let (errors, received_errors) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            while let Ok(save) = snapshots.recv() {
                match save {
                    StateSave::Queue(queue) => {
                        let _timer = hisyocode_core::dlog::slow("queue.write");
                        if let Err(error) = queue.save(&home) {
                            hisyocode_core::dlog::err("queue.save", error);
                        }
                    }
                    StateSave::Preferences(prefs) => {
                        if let Err(error) = hisyocode_core::ui_prefs::save(&home, &prefs) {
                            let _ = errors.send(error);
                        }
                    }
                }
            }
        });
        self.state_writer = Some(StateWriter {
            sender: Some(sender),
            errors: received_errors,
            worker: Some(worker),
            queue_loaded,
        });
    }

    pub(crate) fn save_ui_preferences(&self) -> Result<(), String> {
        let _span = ui_diagnostics::span("preferences.save");
        if let Some(sender) = self.state_writer.as_ref().and_then(|writer| writer.sender.as_ref()) {
            sender.send(StateSave::Preferences(Box::new(self.fill.prefs.clone())))
                .map_err(|_| "設定を保存できない".into())
        } else {
            hisyocode_core::ui_prefs::save(&hisyocode_core::sys::home_dir(), &self.fill.prefs)
        }
    }

    pub(super) fn poll_state_save(&mut self, cx: &mut Context<Self>) {
        if let Some(error) = self.state_writer.as_ref().and_then(|writer| writer.errors.try_iter().last()) {
            self.last_error = Some(error);
            cx.notify();
        }
    }

    pub(super) fn start_desktop_services(&mut self, cx: &mut Context<Self>) {
        self.live = LivePanel::desktop();
        let client = self.live.client();
        let home = self
            .term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        cx.spawn(async move |this, cx| {
            let (providers, locations, skills) = cx
                .background_executor()
                .spawn(async move {
                    let providers = client.providers();
                    let locations = client.locations();
                    let skills = if extra::get_in(&home).skills {
                        hisyocode_core::skills::list()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|skill| skill.enabled)
                            .map(|skill| (skill.id, skill.description))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    (providers, locations, skills)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                match providers {
                    Ok(providers) => root.live.providers = providers,
                    Err(error) => root.live.last_error = Some(error),
                }
                match locations {
                    Ok(locations) => {
                        root.live.locations = locations;
                        if root.settings.open && root.settings.page() == crate::settings::Page::Providers {
                            root.extend_provider_status(cx);
                        }
                    }
                    Err(error) => root.live.last_error = Some(error),
                }
                root.slash_skills = skills;
                cx.notify();
            });
        })
        .detach();
    }

    fn start_meta_hooks(&mut self, cx: &mut Context<Self>) {
        let Some(home) = self.term_base.clone() else {
            return;
        };
        let before = self.sidebar.store.clone();
        let now = self.sidebar.now_ms;
        let sessions = self.list.sessions.clone();
        let cwd = self.active_cwd();
        cx.spawn(async move |this, cx| {
            let (before, after, auto_settle) = cx
                .background_executor()
                .spawn(async move {
                    let features = settings_layers::resolve_in(&home, cwd.as_deref());
                    let mut after = before.clone();
                    for session in &sessions {
                        let _ = hisyocode_core::titles::apply_auto(
                            session,
                            &mut after,
                            features.auto_title.value,
                            now,
                        );
                    }
                    hisyocode_core::prlink::refresh(
                        &sessions,
                        &mut after,
                        features.auto_pr_link.value,
                        now,
                        &hisyocode_core::prlink::SystemGh,
                    );
                    let _ = hisyocode_core::events::prune(
                        &home,
                        now,
                        hisyocode_core::events::Retention::default(),
                    );
                    (before, after, features.auto_settle.value)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                let mut changed = false;
                for (key, meta) in after.threads {
                    let old = before.threads.get(&key);
                    if root.sidebar.store.threads.get(&key) != old || old == Some(&meta) {
                        continue;
                    }
                    root.sidebar.store.threads.insert(key, meta);
                    changed = true;
                }
                if changed {
                    root.sidebar.persist_now();
                }
                root.sidebar.auto_settle_enabled = auto_settle;
                root.sidebar.auto_settle(&root.list.sessions);
                cx.notify();
            });
        })
        .detach();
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

    fn auto_compact_background(&mut self, cx: &mut Context<Self>) {
        if !self.refresh.frame.features.auto_compact {
            self.auto_compacted.clear();
            return;
        }
        let targets = self.auto_compact_targets(self.refresh.frame.features.clone());
        if targets.is_empty() {
            return;
        }
        self.auto_compacted
            .extend(targets.iter().map(|(id, _)| id.clone()));
        let client = self.live.client();
        cx.spawn(async move |this, cx| {
            let results = cx
                .background_executor()
                .spawn(async move {
                    targets
                        .into_iter()
                        .map(|(id, thread)| (id, client.compact(&thread)))
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                for (id, result) in results {
                    if result.is_ok() {
                        root.did_auto_compact(id);
                    } else {
                        root.auto_compacted.remove(&id);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn flush_queue_background(&mut self, cx: &mut Context<Self>) {
        use hisyocode_core::agent::SessionStatus;
        let _span = ui_diagnostics::span("queue.flush");
        if self.refresh.queue_sending.is_some() || self.project_git.switching || self.queue.threads.is_empty() {
            return;
        }
        let Some(supervisor) = self.live.supervisor_handle() else { return };
        let selected = self.queue_key();
        let mut keys = selected.iter().cloned().collect::<Vec<_>>();
        keys.extend(self.queue.threads.keys().filter(|key| Some(*key) != selected.as_ref()).cloned());
        let target = keys.into_iter().find_map(|key| {
            if self.refresh.reconnecting.contains(&key) || self.fresh_launch_waiting(&key)
                || threads::is_deleted(self.sidebar.store.threads.get(&key)) {
                return None;
            }
            let session = self.list.sessions.get(self.list.index_of(&key)?)?;
            let thread = ThreadId(session.id.0.clone());
            if self.sending_threads.contains(&key)
                || self.thread_controls.keys().any(|(id, _)| id == &thread.0)
            {
                return None;
            }
            let status = self.live.thread_info(&thread.0).map(|info| info.status);
            let active = status.is_some_and(|status| !status.is_exited());
            let busy = matches!(status, Some(SessionStatus::Running | SessionStatus::WaitingApproval));
            if !active && (selected.as_ref() != Some(&key) || self.is_selected_busy()) {
                return None;
            }
            let state = if busy { ThreadState::Busy } else { ThreadState::Idle };
            self.next_queued_prompt(&key, state).map(|item| (item, thread, active, state))
        });
        let Some((item, thread, active, state)) = target else { return };
        self.refresh.queue_sending = Some(item.id.clone());
        self.sending_threads.insert(item.thread.clone());
        cx.notify();
        if state == ThreadState::Busy {
            cx.spawn(async move |this, cx| {
                let (item, result) = cx.background_executor().spawn(async move {
                    let result = force_queued_prompt(&supervisor, &thread, &item);
                    (item, result)
                }).await;
                let _ = this.update(cx, |root, cx| {
                    root.refresh.queue_sending = None;
                    root.sending_threads.remove(&item.thread);
                    root.finish_forced_queue_send(&item, result);
                    cx.notify();
                });
            }).detach();
            return;
        }

        let options = self.thread_turn_options(&item.thread);
        let target = if active {
            Ok(LocalSendTarget::Active(thread))
        } else {
            self.local_send_target(&item.text)
        };
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                self.refresh.queue_sending = None;
                self.queue_send_now_held.remove(&item.thread);
                self.sending_threads.remove(&item.thread);
                self.queue.hold(&item.thread);
                self.persist_queue();
                self.fill.announce(hisyocode_core::announce::error(&error));
                self.last_error = Some(error);
                cx.notify();
                return;
            }
        };
        let client = self.live.client();
        cx.spawn(async move |this, cx| {
            let (item, result) = cx.background_executor().spawn(async move {
                let result = target.send(client.as_ref(), &item.text, &item.images, options);
                (item, result)
            }).await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.queue_sending = None;
                root.sending_threads.remove(&item.thread);
                if root.queue_send_now_held.get(&item.thread) == Some(&item.id) {
                    root.queue_send_now_held.remove(&item.thread);
                }
                if let Err(error) = result {
                    root.queue.requeue_front(item);
                    root.fill.announce(hisyocode_core::announce::error(&error));
                    root.last_error = Some(error);
                } else {
                    let _ = root.queue.remove(&item.id);
                }
                root.persist_queue();
                cx.notify();
            });
        }).detach();
    }
}

#[cfg(test)]
mod owned_watch_tests {
    use super::*;
    use hisyocode_core::agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent};
    use hisyocode_core::event_replay::{self, MetaHint};
    use std::io::Write;
    use std::time::Duration;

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
        writeln!(rollout, "{}", r#"{"timestamp":"2026-11-28T12:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"external Codex"}]}}"#).unwrap();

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
        let initial = watcher.results.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(initial.sessions.len(), 1);
        assert_eq!(initial.sessions[0].id.0, "h-owned");
        let mut root = RootView::with_sessions(initial.sessions);
        root.dispatch("palette.open").unwrap();
        root.type_text("external");
        assert!(root.palette.items.iter().all(|item| item.thread_key.is_none()));

        for path in [claude, codex, child] {
            let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            writeln!(file, "{{}}").unwrap();
        }
        assert!(matches!(watcher.results.recv_timeout(Duration::from_millis(650)),
            Err(mpsc::RecvTimeoutError::Timeout)));

        event_replay::persist(&home, &event(3, AgentEvent::Title { title: "app updated".into() }), None).unwrap();
        let updated = watcher.results.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(updated.sessions.len(), 1);
        assert_eq!(updated.sessions[0].title.as_deref(), Some("app updated"));
        drop(watcher);
        std::fs::remove_dir_all(home).unwrap();
    }
}
