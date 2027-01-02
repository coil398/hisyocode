use super::*;

pub(crate) enum RemoteState {
    Connected,
    Unreachable { backoff: Backoff, next_try_ms: u64 },
}

#[derive(Debug, Clone)]
pub(crate) enum SidebarChange {
    Pin(ThreadPin),
    Read { unread: bool, observed: Option<Marker> },
}

pub(crate) fn sidebar_threads(threads: &[ThreadInfo]) -> impl Iterator<Item = &ThreadInfo> {
    // The supervisor lists segments in creation order. Only the newest segment
    // represents the conversation in the sidebar, while RPCs still address each ID.
    let latest: HashMap<_, _> = threads.iter().filter_map(|info| {
        Some((&info.sidebar.as_ref()?.key, &info.thread_id))
    }).collect();
    threads.iter().filter(move |info| {
        info.sidebar.as_ref().is_none_or(|state| latest[&state.key] == &info.thread_id)
    })
}

pub(crate) struct RemotePanel {
    pub remote: Remote,
    pub(super) route: Route,
    pub(super) requested_route: Option<Route>,
    pub(super) route_failures: usize,
    /// つながったまま、今の経路の代わりに試している経路。
    pub(super) trying: Option<Route>,
    pub(super) agent: RemoteAgent,
    pub panel: LivePanel,
    pub models: ModelCatalog,
    pub(super) refresh_models: bool,
    pub(super) sidebar_changes: Vec<(ThreadId, SidebarChange)>,
    pub(super) last_sidebar_reads: HashMap<ThreadKey, (bool, Option<Marker>)>,
    pub(super) sending_sidebar_changes: Vec<(ThreadId, SidebarChange)>,
    pub(super) saved_pin_changes: Vec<(ThreadId, SidebarChange)>,
    pub state: RemoteState,
    /// 一覧に出る内容が変わると増える。
    pub(crate) sidebar_revision: u64,
    pub(crate) polls_finished: u64,
    pub(crate) has_history: bool,
    pub(super) displays: HashMap<ThreadId, Arc<RemoteThreadDisplay>>,
    // 履歴を読むのはバックグラウンドの RemotePoll だけ。
    pub(super) history_worker: Arc<Mutex<RemoteHistoryWorker>>,
    pub(crate) generation: u64,
    pub(super) refreshing: bool,
    pub(super) poll_revision: u64,
    pub(super) child_queue_waiting: HashMap<ThreadId, u64>,
    pub(super) port_forwards: Arc<Mutex<PortForwards>>,
    pub(super) next_poll_ms: u64,
    pub(crate) app_version: Option<(String, bool)>,
    pub(crate) updating: Option<Instant>,
    pub(crate) update_error: Option<String>,
    pub(super) next_version_ms: u64,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RemoteThread {
    pub(super) remote_id: String,
    pub(super) generation: u64,
    pub(crate) thread: ThreadId,
}

pub(super) type PortForwards = HashMap<(ThreadId, u16), PortForward>;

pub(crate) struct RemotePortQuery {
    pub(super) agent: RemoteAgent,
    pub(super) thread: ThreadId,
    pub(super) forwards: Arc<Mutex<PortForwards>>,
}

impl RemotePortQuery {
    pub(crate) fn read(self) -> Result<BTreeMap<u16, String>, String> {
        let ports: BTreeSet<u16> = self.agent.call("agent.projectPorts", json!({"threadId": self.thread}))?;
        let mut forwards = self.forwards.lock().unwrap();
        forwards.retain(|(thread, port), _| thread != &self.thread || ports.contains(port));
        ports.into_iter().map(|port| {
            let key = (self.thread.clone(), port);
            let forward = match forwards.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(PortForward::start(self.agent.clone(), self.thread.clone(), port)?)
                }
            };
            Ok((port, format!("http://127.0.0.1:{}", forward.local_port)))
        }).collect()
    }
}

pub(super) struct PortForward {
    pub(super) local_port: u16,
    pub(super) stop: Arc<AtomicBool>,
}

impl PortForward {
    pub(super) fn start(agent: RemoteAgent, thread: ThreadId, port: u16) -> Result<Self, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|error| error.to_string())?;
        let local_port = listener.local_addr().map_err(|error| error.to_string())?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        std::thread::spawn(move || {
            for browser in listener.incoming() {
                if stopping.load(Ordering::Relaxed) {
                    break;
                }
                let browser = match browser {
                    Ok(browser) => browser,
                    Err(error) => {
                        hisyocode_core::dlog::err("remote.dev_port.listen", &error.to_string());
                        break;
                    }
                };
                let (agent, thread, stopping) = (agent.clone(), thread.clone(), stopping.clone());
                std::thread::spawn(move || {
                    if let Err(error) = agent.forward_port(browser, &thread, port, &stopping) {
                        hisyocode_core::dlog::err("remote.dev_port.forward", &format!("thread={} port={port} {error}", thread.0));
                    }
                });
            }
        });
        Ok(Self { local_port, stop })
    }
}

impl Drop for PortForward {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the listener blocked in accept.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.local_port));
    }
}

pub(super) struct RemoteHistory {
    pub(super) cursor: u64,
    pub(super) rebuild: bool,
    pub(super) replay: EventReplay,
    pub(super) title: Option<String>,
    pub(super) approvals: BTreeMap<String, ApprovalRequest>,
    pub(super) activity: Option<hisyocode_core::desktop::notify::Activity>,
}

#[derive(Default)]
pub(super) struct RemoteHistoryWorker {
    pub(super) threads: HashMap<ThreadId, RemoteHistory>,
    pub(super) initialized: bool,
}

pub(super) struct RemoteThreadDisplay {
    pub(super) session: Arc<Session>,
    pub(super) usage: Arc<ThreadUsage>,
    pub(super) latest_turn_id: Option<String>,
    pub(super) progress: Option<TurnProgress>,
    pub(super) plan: crate::session_list::TranscriptPlan,
    pub(super) activity: Option<hisyocode_core::desktop::notify::Activity>,
}

pub(super) struct RemoteHistoryDiff {
    pub(super) turn_notices: Vec<crate::fill::TurnEvent>,
    pub(super) threads: Vec<ThreadInfo>,
    pub(super) changed: HashMap<ThreadId, RemoteThreadDisplay>,
    pub(super) removed: Vec<ThreadId>,
    pub(super) pending: Vec<(ThreadId, ApprovalRequest)>,
    pub(super) resolved_exit_plans: Vec<ThreadId>,
}

impl RemoteHistoryWorker {
    pub(super) fn cursor(&self, id: &ThreadId) -> u64 {
        self.threads.get(id).filter(|entry| !entry.rebuild).map_or(0, |entry| entry.cursor)
    }

    pub(super) fn cursors(&mut self, threads: &[ThreadInfo], reconnect: bool) -> Vec<AgentEventCursor> {
        if reconnect {
            // Keep the last display until each replacement window arrives.
            for entry in self.threads.values_mut() {
                entry.rebuild = true;
            }
        }
        threads
            .iter()
            .map(|info| AgentEventCursor {
                thread_id: info.thread_id.clone(),
                since_seq: self.cursor(&info.thread_id),
            })
            .collect()
    }

    pub(super) fn apply(
        &mut self,
        remote_id: &str,
        windows: Vec<(ThreadInfo, Result<EventWindow, String>)>,
    ) -> RemoteHistoryDiff {
        let _span = hisyocode_core::dlog::slow("remote.history");
        let mut diff = RemoteHistoryDiff {
            turn_notices: Vec::new(),
            threads: Vec::with_capacity(windows.len()),
            changed: HashMap::new(),
            removed: Vec::new(),
            pending: Vec::new(),
            resolved_exit_plans: Vec::new(),
        };
        let mut previous = std::mem::take(&mut self.threads);
        for (info, window) in windows {
            let id = &info.thread_id;
            let mut entry = previous.remove(id);
            match window {
                Ok(window) => {
                    let rebuild = window.truncated || entry.as_ref().is_none_or(|entry| entry.rebuild);
                    let _replay_span = rebuild.then(|| hisyocode_core::dlog::slow("remote.history.replay"));
                    let known = entry.is_some();
                    let previous_cursor = entry.as_ref().map_or(0, |entry| entry.cursor);
                    // A truncated window can contain the resolution without its approval request.
                    let mut previous_approvals = window.truncated.then(|| {
                        entry.as_mut().map(|entry| std::mem::take(&mut entry.approvals)).unwrap_or_default()
                    });
                    let entry = if rebuild {
                        entry.insert(RemoteHistory::new(&info))
                    } else {
                        entry.as_mut().unwrap()
                    };
                    let title_changed = info.prompt_title.as_ref().is_some_and(|title| {
                        entry.title.as_ref() != Some(title)
                    });
                    if rebuild || title_changed || !window.events.is_empty() {
                        let mut accepted_exit = false;
                        entry.append(&window.events, |event, accepted| {
                            // Initial and reconnect replays also include already handled resolutions.
                            if self.initialized && known && event.seq > previous_cursor {
                                if let Some(notice) = hisyocode_core::desktop::announce::TurnNotice::from_event(&event.event) {
                                    diff.turn_notices.push((
                                        ThreadKey(format!("@{remote_id}:{}", id.0)),
                                        (event.at_ms, event.seq),
                                        notice,
                                    ));
                                }
                            }
                            if self.initialized && event.seq > previous_cursor {
                                let accepted_before_truncation = previous_approvals.as_mut().is_some_and(|open| {
                                    crate::live::update_pending_approvals(open, &event.event)
                                });
                                accepted_exit |= accepted || accepted_before_truncation;
                            }
                        });
                        if accepted_exit {
                            diff.resolved_exit_plans.push(id.clone());
                        }
                        diff.changed.insert(id.clone(), entry.display(remote_id, &info));
                    }
                }
                Err(error) => {
                    hisyocode_core::dlog::kv("remote.history.read_failed", &[
                        ("remote", remote_id), ("thread", &id.0), ("error", &error),
                    ]);
                }
            }
            if let Some(entry) = entry {
                if info.pending_approvals_count > 0 {
                    diff.pending.extend(
                        entry.approvals.values().cloned().map(|request| (id.clone(), request)),
                    );
                }
                self.threads.insert(id.clone(), entry);
            }
            diff.threads.push(info);
        }
        self.initialized = true;
        diff.removed.extend(previous.into_keys());
        diff
    }
}

impl RemoteHistory {
    pub(super) fn new(info: &ThreadInfo) -> Self {
        let id = &info.thread_id.0;
        let meta = ThreadMeta {
            side_session: false,
            account_profile: info.account_profile.clone(),
            thread_id: id.clone(),
            agent: info.provider.0.clone(),
            cwd: None,
            location: Some(info.location.clone()),
            title: info.prompt_title.clone(),
            native_session_id: None,
            model: None,
            parent: info.parent.as_ref().map(|parent| parent.0.clone()),
        };
        Self {
            cursor: 0,
            rebuild: false,
            replay: EventReplay::new(id, &meta),
            title: None,
            approvals: BTreeMap::new(),
            activity: None,
        }
    }

    pub(super) fn append(&mut self, events: &[ThreadEvent], mut observe: impl FnMut(&ThreadEvent, bool)) {
        self.replay.append(events);
        for event in events {
            observe(event, crate::live::update_pending_approvals(&mut self.approvals, &event.event));
            if let Some(activity) = hisyocode_core::desktop::notify::Activity::from_event(event) {
                self.activity = Some(activity);
            }
        }
        if let Some(last) = events.last() {
            self.cursor = last.seq;
        }
    }

    pub(super) fn display(&mut self, remote_id: &str, info: &ThreadInfo) -> RemoteThreadDisplay {
        let title = info.prompt_title.as_deref().or(self.title.as_deref());
        let mut session = self.replay.snapshot(title);
        if session.title.as_deref().is_none_or(|title| title.trim().is_empty()) {
            session.title = hisyocode_core::session::titles::suggest(&session);
        }
        session.id.0 = format!("@{remote_id}:{}", info.thread_id.0);
        session.location = Some(info.location.clone());
        session.parent = info.parent.as_ref().map(|parent| hisyocode_core::session::SessionId(parent.0.clone()));
        self.title.clone_from(&session.title);
        let latest_turn_id = self.replay.latest_turn_id().map(str::to_owned);
        let progress = session.turns.last().filter(|turn| turn.status.is_active())
            .map(TurnProgress::from_turn);
        let plan = crate::session_list::TranscriptPlan::prepare(&session, None);
        RemoteThreadDisplay {
            session: Arc::new(session),
            usage: Arc::new(self.replay.usage()),
            latest_turn_id,
            progress,
            plan,
            activity: self.activity,
        }
    }
}

pub(crate) struct RemotePoll {
    pub(super) agent: RemoteAgent,
    pub(super) route: Route,
    pub(super) catalog: bool,
    pub(super) version: bool,
    pub(super) reconnect: bool,
    pub(super) verify: bool,
    pub(super) token: String,
    pub(super) models: Option<(Option<u64>, bool)>,
    pub remote_id: String,
    pub generation: u64,
    pub(super) history_worker: Arc<Mutex<RemoteHistoryWorker>>,
    pub(super) sidebar_changes: Vec<(ThreadId, SidebarChange)>,
}

pub(crate) struct RemoteSnapshot {
    pub(super) agent: Option<RemoteAgent>,
    pub(super) app_version: Option<(String, bool, Option<String>)>,
    pub(super) catalog: Option<(Vec<ProviderInfo>, Vec<Location>)>,
    pub(super) models: Option<Result<Option<ModelCatalog>, String>>,
    pub(super) history: RemoteHistoryDiff,
    pub(super) usage: Option<Vec<(ProviderId, Option<String>, UsageState)>>,
}

pub(crate) struct RemotePollResult {
    pub snapshot: Result<RemoteSnapshot, String>,
    pub(super) retry: Vec<(ThreadId, SidebarChange)>,
    pub(super) saved_pin_changes: Vec<(ThreadId, SidebarChange)>,
    pub(super) rejection: Option<String>,
}

impl RemoteAgent {
    fn change_sidebar(&self, thread: &ThreadId, change: SidebarChange) -> Result<(), RemoteStartError> {
        let (method, body) = match change {
            SidebarChange::Pin(pin) => ("agent.pinThread", json!({ "threadId": thread, "pin": pin })),
            SidebarChange::Read { unread, observed } => (
                "agent.setThreadRead", json!({ "threadId": thread, "unread": unread, "observed": observed }),
            ),
        };
        self.rpc::<Value>(method, body, IO_TIMEOUT, None, RemoteStartError::Uncertain).map(|_| ())
    }
}

impl RemotePoll {
    pub fn fetch(self) -> RemotePollResult {
        let remote_id = self.remote_id.clone();
        let kind = self.route.kind_label();
        let reconnect = self.reconnect;
        let started = Instant::now();
        let result = self.fetch_route();
        if reconnect || result.snapshot.is_err() {
            hisyocode_core::dlog::kv("remote.route", &[
                ("pc", &remote_id), ("kind", kind),
                ("result", if result.snapshot.is_ok() { "connected" } else { "failed" }),
                ("ms", &started.elapsed().as_millis().to_string()),
                ("error", result.snapshot.as_ref().err().map_or("", String::as_str)),
            ]);
        }
        result
    }

    fn fetch_route(mut self) -> RemotePollResult {
        if self.reconnect {
            match RemoteAgent::for_route(&self.route, &self.token, self.verify) {
                Ok(agent) => self.agent = agent,
                Err(error) => return RemotePollResult {
                    snapshot: Err(error),
                    retry: self.sidebar_changes,
                    rejection: None,
                    saved_pin_changes: Vec::new(),
                },
            }
        }
        // Stop at the first transport failure so subsequent edits retain their order.
        let mut changes = std::mem::take(&mut self.sidebar_changes).into_iter();
        let mut rejection = None;
        let mut saved_pin_changes = Vec::new();
        while let Some((thread, change)) = changes.next() {
            match self.agent.change_sidebar(&thread, change.clone()) {
                Ok(()) => {
                    if matches!(change, SidebarChange::Pin(_)) {
                        saved_pin_changes.push((thread, change));
                    }
                }
                Err(RemoteStartError::Rejected(error)) => {
                    hisyocode_core::dlog::err("remote.thread.sidebar", &error);
                    rejection = Some(error);
                }
                Err(RemoteStartError::Uncertain(error)) => {
                    hisyocode_core::dlog::err("remote.thread.sidebar", &error);
                    return RemotePollResult {
                        snapshot: Err(error),
                        retry: std::iter::once((thread, change)).chain(changes).collect(),
                        rejection,
                        saved_pin_changes,
                    };
                }
            }
        }
        RemotePollResult { snapshot: self.fetch_snapshot(), retry: Vec::new(), rejection, saved_pin_changes }
    }

    fn fetch_snapshot(self) -> Result<RemoteSnapshot, String> {
        let mut history = self.history_worker.lock().unwrap();
        let threads = self.agent.list()?;
        let catalog = if self.catalog {
            Some((self.agent.providers()?, self.agent.locations()?))
        } else {
            None
        };
        let cursors = history.cursors(&threads, self.reconnect);
        let mut results = if cursors.is_empty() {
            HashMap::new()
        } else {
            self.agent.events_batch(&cursors)?
        };
        let windows = threads
            .into_iter()
            .map(|info| {
                let window = event_window(results.remove(&info.thread_id));
                (info, window)
            })
            .collect();
        let models = self.models.map(|(after, refresh)| {
            self.agent.call("agent.models", json!({ "after": after, "refresh": refresh }))
        });
        let usage = self.agent.usage().ok();
        let app_version = self.version.then(|| self.agent.app_version().ok()).flatten();
        Ok(RemoteSnapshot {
            agent: self.reconnect.then_some(self.agent),
            app_version,
            catalog,
            models,
            history: history.apply(&self.remote_id, windows),
            usage,
        })
    }
}

pub(super) fn event_window(result: Option<AgentEventsResult>) -> Result<EventWindow, String> {
    match result {
        Some(AgentEventsResult::Window(window)) => Ok(window),
        Some(AgentEventsResult::Error(error)) => Err(error),
        None => Err("履歴が届きません".into()),
    }
}

impl Drop for RemotePanel {
    fn drop(&mut self) {
        if let Some(tunnel) = &self.agent.tunnel {
            tunnel.close();
        }
    }
}

impl RemotePanel {
    pub fn new(remote: Remote) -> Self {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);
        let route = remote.routes().remove(0);
        let agent = Self::disconnected_agent(&route, &remote);
        let panel = LivePanel::without_refresh(Box::new(agent.clone()));
        Self {
            remote,
            route,
            requested_route: None,
            route_failures: 0,
            trying: None,
            agent,
            panel,
            models: ModelCatalog { refreshing: true, ..ModelCatalog::default() },
            refresh_models: false,
            sidebar_changes: Vec::new(),
            last_sidebar_reads: HashMap::new(),
            sending_sidebar_changes: Vec::new(),
            saved_pin_changes: Vec::new(),
            state: RemoteState::Unreachable { backoff: Backoff::default(), next_try_ms: 0 },
            sidebar_revision: 0,
            polls_finished: 0,
            has_history: false,
            displays: HashMap::new(),
            history_worker: Arc::default(),
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            refreshing: false,
            poll_revision: 0,
            child_queue_waiting: HashMap::new(),
            port_forwards: Arc::default(),
            next_poll_ms: 0,
            app_version: None,
            updating: None,
            update_error: None,
            next_version_ms: 0,
        }
    }

    pub(crate) fn sync_conversation(&mut self, source: &Self, thread: &ThreadId) {
        self.state = if source.connected() {
            RemoteState::Connected
        } else {
            RemoteState::Unreachable { backoff: Backoff::default(), next_try_ms: 0 }
        };
        self.panel.threads = source.panel.threads.iter().filter(|info| info.thread_id == *thread).cloned().collect();
        self.panel.pending = source.panel.pending.iter().filter(|(id, _)| id == thread).cloned().collect();
        self.displays.clear();
        if let Some(display) = source.displays.get(thread) {
            self.displays.insert(thread.clone(), display.clone());
        }
    }

    pub fn agent(&self) -> RemoteAgent {
        self.agent.clone()
    }

    fn disconnected_agent(route: &Route, remote: &Remote) -> RemoteAgent {
        let origin = match route {
            Route::Url { origin, .. } if remote.routes.is_empty() => origin.as_str(),
            _ => "",
        };
        let token = if remote.routes.is_empty() { remote.token.as_str() } else { "" };
        RemoteAgent::new(origin, token)
    }

    pub(crate) fn replace_routes(&mut self, remote: Remote) {
        let routes = remote.routes();
        let requires_verification = self.remote.routes.is_empty() && !remote.routes.is_empty();
        self.remote = remote;
        self.route_failures = 0;
        let wanted = self.requested_route.as_ref().or(self.trying.as_ref()).unwrap_or(&self.route);
        if requires_verification {
            let route = routes.iter().find(|route| *route == wanted).unwrap_or(&routes[0]).clone();
            // Retire the legacy client now and discard any legacy connection returned by a running poll.
            self.port_forwards = Arc::default();
            self.requested_route = self.refreshing.then(|| route.clone());
            self.try_route(route, Backoff::default(), 0);
        } else if !routes.contains(wanted) {
            self.switch_route(routes[0].clone());
        }
    }

    pub(crate) fn switch_route(&mut self, route: Route) {
        self.route_failures = 0;
        if self.refreshing {
            self.requested_route = Some(route);
        } else {
            self.try_route(route, Backoff::default(), 0);
        }
    }

    pub(super) fn set_agent(&mut self, agent: RemoteAgent) {
        self.panel.set_remote_client(Arc::new(agent.clone()));
        self.agent = agent;
    }

    fn try_route(&mut self, route: Route, backoff: Backoff, next_try_ms: u64) {
        if self.route != route || self.agent.tunnel.is_some() {
            self.port_forwards = Arc::default();
        }
        if let Some(tunnel) = &self.agent.tunnel {
            tunnel.close();
        }
        self.set_agent(Self::disconnected_agent(&route, &self.remote));
        self.route = route;
        self.trying = None;
        self.state = RemoteState::Unreachable { backoff, next_try_ms };
        self.sidebar_revision += 1;
    }

    pub(crate) fn connected_route(&self) -> Option<&Route> {
        self.connected().then(|| self.agent.route.as_ref().unwrap_or(&self.route))
    }

    pub(crate) fn launch_route(&self) -> Option<&Route> {
        self.connected_route().or_else(|| self.remote.routes.is_empty().then_some(&self.route))
    }

    pub(crate) fn uses_route(&self, route: &Route) -> bool {
        self.connected() && &self.route == route
    }

    pub(crate) fn connection_summary(&self, lang: UiLanguage) -> String {
        let status = hisyocode_core::i18n::ui_label(lang, self.connection_label());
        match self.connected_route() {
            Some(route) => format!("{status} · {}", route.display(lang)),
            None => status.into(),
        }
    }

    pub(crate) fn destination_label(&self, location: &Location, lang: UiLanguage) -> String {
        format!("{} · {}", self.location_label(location), self.connection_summary(lang))
    }

    pub(crate) fn thread_source(&self, thread: &ThreadId) -> RemoteThread {
        RemoteThread {
            remote_id: self.remote.id.clone(), generation: self.generation, thread: thread.clone(),
        }
    }

    pub(crate) fn owns(&self, source: &RemoteThread) -> bool {
        self.remote.id == source.remote_id && self.generation == source.generation
    }

    pub(crate) fn project_ports(&self, source: &RemoteThread) -> RemotePortQuery {
        RemotePortQuery {
            agent: self.agent(), thread: source.thread.clone(), forwards: self.port_forwards.clone(),
        }
    }

    pub fn connected(&self) -> bool {
        matches!(self.state, RemoteState::Connected)
    }

    /// この PC より古いバージョンで動いているか。
    pub(crate) fn outdated(&self) -> bool {
        self.app_version.as_ref().is_some_and(|(version, updatable)| *updatable && hisyocode_core::update::release_update::is_older(version, hisyocode_core::version()))
    }

    pub(crate) fn is_updating(&self) -> bool {
        self.updating.is_some_and(|at| at.elapsed() < Duration::from_secs(180))
    }

    pub fn connection_label(&self) -> &'static str {
        if self.connected() {
            "接続中"
        } else {
            "再接続中"
        }
    }

    pub fn location_label(&self, location: &hisyocode_core::agent::location::Location) -> String {
        Self::location_label_for(&self.remote.name, location)
    }

    pub(crate) fn location_label_for(name: &str, location: &hisyocode_core::agent::location::Location) -> String {
        use hisyocode_core::agent::location::Location;
        match location {
            Location::Native => name.to_owned(),
            Location::Wsl { distro } => format!("{name} · WSL {distro}"),
        }
    }

    pub fn section(&self) -> String {
        format!("@{}", self.remote.id)
    }

    pub fn key(&self, thread: &ThreadId) -> ThreadKey {
        ThreadKey(format!("{}:{}", self.section(), thread.0))
    }

    pub fn session(&self, thread: &ThreadId) -> Option<&Session> {
        self.displays.get(thread).map(|entry| entry.session.as_ref())
    }

    pub(crate) fn display_ptr(&self, thread: &ThreadId) -> Option<usize> {
        self.displays
            .get(thread)
            .map(|entry| Arc::as_ptr(entry) as usize)
    }

    #[cfg(test)]
    pub(crate) fn insert_test_session(&mut self, thread: ThreadId, session: Session) {
        let plan = crate::session_list::TranscriptPlan::prepare(&session, None);
        let progress = session.turns.last().filter(|turn| turn.status.is_active())
            .map(TurnProgress::from_turn);
        self.displays.insert(thread, Arc::new(RemoteThreadDisplay {
            session: Arc::new(session),
            usage: Arc::default(),
            latest_turn_id: None,
            progress,
            plan,
            activity: None,
        }));
    }

    pub(crate) fn usage_history(&self, thread: &ThreadId) -> Option<Arc<ThreadUsage>> {
        self.displays.get(thread).map(|entry| entry.usage.clone())
    }

    pub(crate) fn progress(&self, thread: &ThreadId) -> Option<&TurnProgress> {
        self.displays.get(thread)?.progress.as_ref()
    }

    pub(crate) fn transcript_plan(&self, thread: &ThreadId) -> Option<&crate::session_list::TranscriptPlan> {
        self.displays.get(thread).map(|entry| &entry.plan)
    }

    pub(crate) fn thread_status(&self, thread: &ThreadId) -> crate::session_list::RowStatus {
        use crate::session_list::{row_status, AttentionReason, RowStatus};
        if !self.connected() {
            return RowStatus::Attention(AttentionReason::Disconnected);
        }
        let history = self.session(thread).map(row_status).unwrap_or(RowStatus::Completed);
        let Some(info) = self.panel.threads.iter().find(|info| &info.thread_id == thread) else {
            return history;
        };
        let live = self.panel.thread_status(info);
        // ターンの失敗理由は、ライブ状態では汎用の失敗や Idle として届く。
        if matches!(history, RowStatus::Attention(AttentionReason::Failure | AttentionReason::UsageLimit | AttentionReason::Disconnected))
            && matches!(live, RowStatus::Completed | RowStatus::Attention(AttentionReason::Failure))
        {
            history
        } else {
            live
        }
    }

    pub fn session_ref(&self, thread: &ThreadId) -> Option<Arc<Session>> {
        self.displays.get(thread).map(|entry| entry.session.clone())
    }

    pub fn latest_turn_id(&self, thread: &ThreadId) -> Option<String> {
        self.displays.get(thread)?.latest_turn_id.clone()
    }

    pub fn refresh_models(&mut self) {
        self.refresh_models = true;
    }

    pub(crate) fn effective_pins(&self) -> Vec<ThreadKey> {
        let mut pins: Vec<_> = sidebar_threads(&self.panel.threads).filter_map(|info| {
            let state = info.sidebar.as_ref()?;
            Some((state.pin?, state.key.clone()))
        }).collect();
        pins.sort_unstable();
        let mut ordered: Vec<_> = pins.into_iter().map(|(_, key)| key).collect();
        for (id, change) in self.saved_pin_changes.iter().chain(&self.sending_sidebar_changes).chain(&self.sidebar_changes) {
            let (Some(state), SidebarChange::Pin(pin)) = (self.sidebar_state(id), change) else { continue };
            match pin {
                ThreadPin::Pin if !ordered.contains(&state.key) => ordered.push(state.key.clone()),
                ThreadPin::Pin => {}
                ThreadPin::Unpin => ordered.retain(|key| key != &state.key),
                ThreadPin::Relative { target, after } => {
                    hisyocode_core::settings::sidebar_layout::move_relative(&mut ordered, &state.key, target, *after);
                }
            }
        }
        let rows: HashMap<_, _> = sidebar_threads(&self.panel.threads).filter_map(|info| {
            Some((&info.sidebar.as_ref()?.key, &info.thread_id))
        }).collect();
        ordered.iter().filter_map(|key| rows.get(key).map(|id| self.key(id))).collect()
    }

    pub(crate) fn sidebar_state(&self, thread: &ThreadId) -> Option<&ThreadSidebarState> {
        self.panel.threads.iter().find(|info| &info.thread_id == thread)?.sidebar.as_ref()
    }

    pub(crate) fn has_pending_sidebar_read(&self, state: &ThreadSidebarState) -> bool {
        self.sidebar_changes.iter().any(|(id, change)| {
            matches!(change, SidebarChange::Read { .. })
                && self.sidebar_state(id).is_some_and(|queued| queued.key == state.key)
        })
    }

    pub(crate) fn last_sidebar_read(&self, thread: &ThreadId) -> Option<(bool, Option<Marker>)> {
        self.last_sidebar_reads.get(&self.sidebar_state(thread)?.key).copied()
    }

    pub(crate) fn queue_sidebar_change(&mut self, thread: ThreadId, change: SidebarChange) {
        if let SidebarChange::Read { unread, observed } = &change {
            let request = (*unread, *observed);
            let sending = self.sending_sidebar_changes.iter().chain(&self.sidebar_changes).rev().find_map(|(id, queued)| match queued {
                SidebarChange::Read { unread, observed } if id == &thread => Some((*unread, *observed)),
                _ => None,
            });
            if sending == Some(request) {
                return;
            }
            if let Some(key) = self.sidebar_state(&thread).map(|state| state.key.clone()) {
                self.last_sidebar_reads.insert(key, request);
            }
        }
        self.sidebar_changes.push((thread, change));
        self.poll_soon();
    }

    pub(crate) fn restore_sidebar_changes(&mut self, result: &mut RemotePollResult) -> Option<String> {
        if !result.retry.is_empty() {
            result.retry.append(&mut self.sidebar_changes);
            self.sidebar_changes = std::mem::take(&mut result.retry);
        }
        if result.snapshot.is_err() {
            self.saved_pin_changes.append(&mut result.saved_pin_changes);
        }
        result.rejection.take()
    }

    pub(crate) fn poll_soon(&mut self) {
        self.next_poll_ms = 0;
    }

    pub(crate) fn wait_for_child_queue_poll(&mut self, thread: ThreadId) {
        // A poll already in progress may have read the state before the send completed.
        self.child_queue_waiting.insert(thread, self.poll_revision);
        self.poll_soon();
    }

    pub(crate) fn child_queue_waits_for_poll(&self, thread: &ThreadId) -> bool {
        self.child_queue_waiting.contains_key(thread)
    }

    pub fn begin_poll(&mut self, now: u64, models_needed: bool) -> Option<RemotePoll> {
        let next = match self.state {
            RemoteState::Connected => self.next_poll_ms,
            RemoteState::Unreachable { next_try_ms, .. } => next_try_ms,
        };
        if self.refreshing || now < next {
            return None;
        }
        self.refreshing = true;
        self.poll_revision += 1;
        self.next_poll_ms = now + 1_000;
        let reconnect = !self.connected() || self.trying.is_some();
        let catalog = self.panel.locations.is_empty() || reconnect;
        let version = catalog || self.is_updating() || now >= self.next_version_ms;
        if version {
            self.next_version_ms = now + 120_000;
        }
        let refresh = std::mem::take(&mut self.refresh_models);
        let sidebar_changes = std::mem::take(&mut self.sidebar_changes);
        self.sending_sidebar_changes.clone_from(&sidebar_changes);
        Some(RemotePoll {
            agent: self.agent(),
            route: self.trying.as_ref().unwrap_or(&self.route).clone(),
            catalog,
            version,
            reconnect,
            verify: !self.remote.routes.is_empty(),
            token: self.remote.token.clone(),
            models: (models_needed || refresh).then_some((
                (!catalog && self.models.revision != 0).then_some(self.models.revision),
                refresh,
            )),
            remote_id: self.remote.id.clone(),
            generation: self.generation,
            history_worker: self.history_worker.clone(),
            sidebar_changes,
        })
    }

    pub(crate) fn take_turn_notices(snapshot: &mut RemoteSnapshot) -> Vec<crate::fill::TurnEvent> {
        std::mem::take(&mut snapshot.history.turn_notices)
    }

    pub(crate) fn unread_activity(&self, snapshot: &RemoteSnapshot) -> Vec<(ThreadKey, Option<hisyocode_core::desktop::notify::Activity>, String)> {
        snapshot.history.changed.iter().map(|(id, display)| (
            self.key(id),
            display.activity,
            format!("{} · {}", self.remote.name, crate::session_list::display_title(&display.session)),
        )).collect()
    }

    fn route_after_failure(&mut self, routes: &[Route]) -> Route {
        self.route_failures += 1;
        let failed = self.trying.take().unwrap_or_else(|| self.route.clone());
        let next = routes.iter().position(|route| *route == failed)
            .map_or(0, |index| (index + 1) % routes.len());
        routes[next].clone()
    }

    pub fn finish_poll(
        &mut self,
        generation: u64,
        snapshot: Result<RemoteSnapshot, String>,
        now: u64,
        notify: bool,
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        self.polls_finished += 1;
        self.refreshing = false;
        let mut changed = !self.connected() || !self.has_history || self.panel.last_error.is_some()
            || !self.sending_sidebar_changes.is_empty() || !self.saved_pin_changes.is_empty();
        self.sending_sidebar_changes.clear();
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(err) => {
                let mut backoff = match self.state {
                    RemoteState::Connected => Backoff::default(),
                    RemoteState::Unreachable { backoff, .. } => backoff,
                };
                let routes = self.remote.routes();
                let next = self.route_after_failure(&routes);
                // 別の経路がすべて失敗するまでは、つながっている表示のまま試す。
                if self.connected() && self.requested_route.is_none() && self.route_failures < routes.len() {
                    self.trying = Some(next);
                    self.next_poll_ms = now;
                    return true;
                }
                let next_try_ms = if self.route_failures >= routes.len() {
                    self.route_failures = 0;
                    let next_try_ms = now + backoff.delay_ms(0);
                    backoff.fail();
                    next_try_ms
                } else {
                    now
                };
                if let Some(route) = self.requested_route.take() {
                    self.try_route(route, Backoff::default(), 0);
                } else {
                    self.try_route(next, backoff, next_try_ms);
                }
                self.panel.last_error = Some(err);
                self.models.refreshing = false;
                for entry in &mut self.models.entries {
                    entry.state = hisyocode_core::providers::model_catalog::ModelState::Unavailable;
                }
                self.models.revision = 0;
                return true;
            }
        };
        if let Some(route) = self.trying.take() {
            self.port_forwards = Arc::default();
            if let Some(tunnel) = &self.agent.tunnel {
                tunnel.close();
            }
            self.route = route;
            changed = true;
        }
        if let Some(agent) = snapshot.agent {
            self.set_agent(agent);
        }
        self.route_failures = 0;
        self.state = RemoteState::Connected;
        self.saved_pin_changes.clear();
        self.has_history = true;
        self.panel.last_error = None;
        match snapshot.models {
            Some(Ok(Some(models))) => {
                changed |= self.models != models;
                self.models = models;
            }
            Some(Err(error)) => {
                hisyocode_core::dlog::err("remote.models", &error);
                changed |= std::mem::take(&mut self.models.refreshing);
            }
            _ => {}
        }
        if let Some((providers, locations)) = snapshot.catalog {
            changed |= self.panel.providers != providers || self.panel.locations != locations;
            self.panel.providers = providers;
            self.panel.locations = locations;
        }
        if let Some(usage) = snapshot.usage {
            changed |= self.panel.usage != usage;
            self.panel.usage = usage;
        }
        if let Some((version, updatable, error)) = snapshot.app_version {
            if self.is_updating() {
                let unchanged = self.app_version.as_ref().is_some_and(|(old, _)| *old == version);
                if !unchanged || error.is_some() {
                    self.updating = None;
                    self.update_error = error;
                    changed = true;
                }
            }
            let version = Some((version, updatable));
            changed |= self.app_version != version;
            self.app_version = version;
        }
        if !snapshot.history.removed.is_empty() {
            self.port_forwards.lock().unwrap().retain(|(thread, _), _| !snapshot.history.removed.contains(thread));
        }
        changed |= !snapshot.history.removed.is_empty() || !snapshot.history.changed.is_empty()
            || self.panel.threads != snapshot.history.threads || self.panel.pending != snapshot.history.pending;
        for id in snapshot.history.removed {
            self.displays.remove(&id);
        }
        self.displays.extend(snapshot.history.changed.into_iter().map(|(id, display)| (id, Arc::new(display))));
        self.panel.threads = snapshot.history.threads;
        let waiting = self.child_queue_waiting.len();
        self.child_queue_waiting.retain(|_, revision| *revision >= self.poll_revision);
        changed |= self.child_queue_waiting.len() != waiting;
        self.panel.pending = snapshot.history.pending;
        self.panel.record_resolved_exit_plans(snapshot.history.resolved_exit_plans);
        self.panel.enable_notify(notify);
        self.panel.emit_notices(&format!("{}: ", self.remote.name));
        self.sidebar_revision += u64::from(changed);
        if let Some(route) = self.requested_route.take() {
            self.try_route(route, Backoff::default(), 0);
        }
        true
    }
}
