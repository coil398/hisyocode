use super::*;

#[test]
fn provider_enrichment_copies_across_unrelated_lists_and_rejects_stale_results() {
    let source = crate::root::tests::session("thread", "seed", TurnStatus::Completed);
    let mut enriched = source.clone();
    enriched.title = Some("provider title".into());
    enriched.title_from_provider = true;
    enriched.model.model = Some("provider-model".into());

    let hidden = crate::root::tests::session("hidden", "hidden title", TurnStatus::Completed);
    let mut root = RootView::with_sessions(vec![source.clone(), hidden]);
    let key = ThreadKey::of(&source);
    let hidden_key = ThreadKey::of(root.list.sessions.iter().find(|session| session.id.0 == "hidden").unwrap());
    let mut unchecked = BTreeSet::from([key.clone(), hidden_key.clone()]);
    let mut pending = BTreeSet::from([key.clone()]);
    assert!(super::background::apply_provider_result(&mut root.list, &mut unchecked, &mut pending, &key, &enriched));
    let visible = root.list.index_of(&key).unwrap();
    assert_eq!(root.list.sessions[visible].title.as_deref(), Some("provider title"));
    assert_eq!(root.list.sessions[visible].model.model.as_deref(), Some("provider-model"));
    let hidden_index = root.list.index_of(&hidden_key).unwrap();
    assert_eq!(root.list.sessions[hidden_index].title.as_deref(), Some("hidden title"));
    assert!(!unchecked.contains(&key));
    assert!(!pending.contains(&key));

    let mut old_provider = source.clone();
    old_provider.title = Some("stale provider title".into());
    old_provider.title_from_provider = true;
    assert!(super::background::apply_provider_enrichment(&mut old_provider, &enriched));
    assert_eq!(old_provider.title.as_deref(), Some("provider title"));

    let mut old_claude = source.clone();
    old_claude.title = None;
    let mut repaired_claude = source.clone();
    repaired_claude.agent = AgentKind::Claude;
    repaired_claude.title = Some("first prompt title".into());
    assert!(super::background::apply_provider_enrichment(&mut old_claude, &repaired_claude));
    assert_eq!(old_claude.title.as_deref(), Some("first prompt title"));
    assert!(!old_claude.title_from_provider);

    let stale_key = ThreadKey::of(&source);
    let mut changed = source.clone();
    changed.updated_at = Some(11);
    let mut changed_list = RootView::with_sessions(vec![changed]);
    let mut unchecked = BTreeSet::from([stale_key.clone()]);
    let mut pending = BTreeSet::from([stale_key.clone()]);
    assert!(!super::background::apply_provider_result(&mut changed_list.list, &mut unchecked, &mut pending, &stale_key, &enriched));
    assert_eq!(changed_list.list.sessions[0].title.as_deref(), Some("seed"));
    assert!(!changed_list.list.sessions[0].title_from_provider);
}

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

pub(super) struct WindowedHistory {
    pub(super) key: ThreadKey,
    pub(super) stubs: BTreeMap<usize, TurnStub>,
    pub(super) shell_calls: std::sync::OnceLock<Arc<[hisyocode_core::subagents::external::Call]>>,
    pub(super) plan: session_list::TranscriptPlan,
    /// Parsed before the window is shown, so no row is drawn without its text.
    pub(super) rows: crate::transcript::cache::PreparedRows,
    pub(super) images: crate::transcript::image::ImageSizes,
    pub(super) source: Arc<Session>,
    pub(super) progress: Option<TurnProgress>,
    pub(super) find_query: String,
    pub(super) archived_hits: Arc<[hisyocode_core::search::SessionHit]>,
}

impl RootView {
    pub(in crate::root) fn recheck_owned_writer(&self, key: &ThreadKey) -> bool {
        let active_key = self.active_switch_key(key);
        let (Some(watcher), Some(index)) = (&self.refresh.owned_watcher, self.list.index_of(active_key)) else { return false };
        watcher.recheck_thread(self.list.sessions[index].id.0.clone())
    }

    pub(crate) fn initial_list_pending(&self) -> bool {
        self.refresh.revision == 0
            && (self.refresh.owned_watcher.is_some() || self.refresh.owned_start.is_some())
    }

    pub(crate) fn initial_list_loading_indicator(&self) -> bool {
        self.initial_list_pending() && self.refresh.owned_previews.is_empty()
    }

    pub(in crate::root) fn trim_history_cache(&self) -> impl FnOnce() -> usize + Send + 'static {
        let histories = self.refresh.owned_watcher.as_ref().map(|watcher| watcher.histories.clone());
        move || histories.map_or(0, |histories| histories.lock().unwrap().trim(4))
    }

    pub(in crate::root) fn start_owned_list(&mut self, home: PathBuf, started: std::time::Instant) {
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

    pub(in crate::root) fn log_first_list_paint(&mut self, window: &mut Window, layout: &SidebarIndex) {
        let Some(started) = self.refresh.first_list_paint.take() else { return };
        if layout.owned_revision != (self.refresh.revision, self.list.sidebar_revision) {
            self.refresh.first_list_paint = Some(started);
            return;
        }
        let local_rows = layout.view().0.iter()
            .flat_map(|(_, _, keys)| keys)
            .filter(|key| !key.0.starts_with('@'))
            .count();
        if local_rows > 0 || self.refresh.revision > 0 {
            let rows = local_rows.to_string();
            window.on_next_frame(move |_, _| {
                hisyocode_core::dlog::kv("app.owned.first-list-paint", &[
                    ("n", &rows),
                    ("ms", &started.elapsed().as_millis().to_string()),
                ]);
            });
        } else {
            self.refresh.first_list_paint = Some(started);
        }
    }

    pub(in crate::root) fn poll_owned_list(&mut self, cx: &mut Context<Self>) {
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
        let Some(watcher) = self.refresh.owned_watcher.as_ref() else { return };
        let recent = watcher._watcher.take_recent_ids();
        let result = watcher.results.try_recv();
        // A first read already includes events reported before it starts. Only invalidate
        // a loaded or in-flight read while the list is processing other histories.
        if !recent.is_empty() && self.local_detail_session().is_some_and(|session| {
            if !recent.contains(&session.id.0) { return false; }
            let key = ThreadKey::of(session);
            (self.refresh.detail_busy || self.refresh.detail.as_ref().or(self.refresh.detail_failed.as_ref())
                .is_some_and(|(loaded, _)| loaded == &key))
                && !result.as_ref().is_ok_and(|update| update.changed.contains(&key))
        }) {
            self.refresh.detail_source_revision += 1;
        }
        match result {
            Ok(OwnedUpdate { list, changed }) => {
                watcher.results.previews.try_iter().for_each(drop);
                self.apply_owned_list(list, changed, cx);
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.refresh.owned_watcher = None;
                self.last_error = Some("一覧を読み直せません".into());
                cx.notify();
            }
            Err(mpsc::TryRecvError::Empty) if self.refresh.revision > 0 => return,
            Err(mpsc::TryRecvError::Empty) => {
                let mut preview_changed = false;
                while let Ok(session) = watcher.results.previews.try_recv() {
                    let mut session = session;
                    let key = ThreadKey::of(&session);
                    session.updated_at = self.unread.thread_observed(&key);
                    if self.list.index_of(&key).is_none() {
                        self.refresh.owned_previews.insert(key, session);
                        preview_changed = true;
                    }
                }
                if !preview_changed {
                    return;
                }
                self.list.sidebar_revision += 1;
                self.notify_sidebar(cx);
            }
        }
        // 起動時のリンクは、対象のタイトルが届いた時点で開く。次の定期更新を待たない。
        if matches!(self.pending_deep_link, Some((DeepLink::Thread(_), _))) {
            self.resolve_pending_deep_link(cx);
        }
    }

    pub(in crate::root) fn apply_owned_list(&mut self, next: SessionList, changed: BTreeSet<ThreadKey>, cx: &mut Context<Self>) {
        let selected_preview = self.selected_key().is_some_and(|key| self.refresh.owned_previews.contains_key(&key));
        self.refresh.owned_previews.clear();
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
        let old_external_writers = self.list.external_writers.clone();
        let mut old = std::mem::replace(&mut self.list, next);
        let released_external_writers = old_external_writers.difference(&self.list.external_writers).cloned().collect::<Vec<_>>();
        self.list.carry_opened_external(&mut old);
        self.refresh.revision += 1;
        for key in &changed {
            self.bump_thread_revision(key);
            self.refresh.initial_provider_pending.remove(key);
            self.refresh.initial_provider_unchecked.remove(key);
        }
        for previous in &old.sessions {
            let key = ThreadKey::of(previous);
            if changed.contains(&key) { continue; }
            if let Some(index) = self.list.index_of(&key) {
                super::background::apply_provider_enrichment(&mut self.list.sessions[index], previous);
            }
        }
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
        for released in released_external_writers {
            let anchor = self.provider_switch.store.resolve_anchor(&released);
            for key in BTreeSet::from([released, anchor]) {
                if self.queued_local_sends.contains_key(&key) {
                    self.start_next_queued_local_send(&key);
                }
                if !self.queue.list(&key).is_empty() {
                    let _ = self.try_start_queue_send(&key);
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
            self.refresh.initial_provider_unchecked = self.list.sessions.iter().map(ThreadKey::of).collect();
            self.resume_interrupted_work(cx);
            let lost: Vec<_> = self.list.sessions.iter()
                .filter(|session| acp_lost_turn(session) && !self.external_writer_active_for(&ThreadKey::of(session)))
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
                Some(PanelTab::Artifacts | PanelTab::Subagents | PanelTab::Worker | PanelTab::Swarm | PanelTab::Projects));
        // A selected history can change without changing its sidebar summary.
        if !sidebar_only || selected.as_ref().is_some_and(|key| changed.contains(key)) {
            self.refresh.detail_source_revision += 1;
        }
        self.sync_grid_tiles_for(&changed, cx);
        if sidebar_only {
            self.notify_sidebar(cx);
        } else {
            cx.notify();
        }
        if selected_preview {
            self.refresh.last_connection_selection = None;
            self.reconnect_selected_acp(cx);
        }
    }

    pub(super) fn recheck_closed_pr_actions(&mut self) {
        let deferred: Vec<_> = self.deferred_pr_actions.iter().cloned().collect();
        self.apply_closed_pr_action();
        if !deferred.is_empty() {
            self.auto_settle_threads(Some(&deferred));
        }
    }

    fn can_request_acp_reconnect(&self, key: &ThreadKey) -> bool {
        (self.list.reconnectable.contains(key) || self.ops.hibernated.contains(key))
            && !self.refresh.reconnecting(key)
            && !self.thread_send_pending(key)
            && !threads::is_deleted(self.sidebar.store.threads.get(key))
    }

    pub(in crate::root) fn can_reconnect_acp(&self, key: &ThreadKey) -> bool {
        self.can_request_acp_reconnect(key)
            && self.list.index_of(key).is_some_and(|index| {
                self.local_thread_state(self.list.sessions.get(index))
                    .is_none_or(|(_, status)| status.is_exited())
            })
    }

    pub(in crate::root) fn reconnect_selected_acp(&mut self, cx: &mut Context<Self>) {
        let key = self.selected_key().filter(|_| {
            self.remote_selected.is_none()
                && !self.displaying_hermes()
                && !self.displaying_web_plugin()
        });
        if self.refresh.last_connection_selection == key {
            return;
        }
        if key.as_ref().is_some_and(|key| self.refresh.owned_previews.contains_key(key)) {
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
        let session = &self.list.sessions[index];
        let id = ThreadId(session.id.0.clone());
        // アプリを起動し直しても、スレッドに保存した設定で再開する。
        let permission = self.session_permission(session);
        let options = self.thread_turn_options(key);
        let session = session_list::session_metadata(session);
        let job = ThreadJob::spawn_notifying("agent.acp.reconnect", self.refresh.agent_job_wakeup(), move || {
            let started = std::time::Instant::now();
            let provider = ProviderId(session_list::runtime_name(&session.agent).into());
            let result = supervisor.reconnect_owned_if_needed(&home, id.clone(), &session, permission, &options);
            let error = result.as_ref().err().map(ToString::to_string);
            hisyocode_core::dlog::kv("agent.resume", &[
                ("thread", &id.0), ("provider", &provider.0), ("reason", reason),
                ("result", if result.is_ok() { "connected" } else { "failed" }),
                ("error", error.as_deref().unwrap_or("")),
                ("elapsed_ms", &started.elapsed().as_millis().to_string()),
            ]);
            ResumeAttempt::from_result(result, session.location.as_ref())
        });
        match job {
            Ok(job) => { self.refresh.reconnecting.insert(key.clone(), job); }
            Err(error) if self.selected_key().as_ref() == Some(key) => { self.thread_errors.insert(key.clone(), error); }
            Err(_) => {}
        }
        cx.notify();
    }

    pub(in crate::root) fn history_stubs(&self) -> Option<&BTreeMap<usize, TurnStub>> {
        let history = self.refresh.history.as_ref()?;
        (self.displayed_key().as_ref() == Some(&history.key)).then_some(&history.stubs)
    }

    pub(in crate::root) fn history_hooks(&self) -> Option<&ArchivedHooks> {
        let (key, hooks) = self.refresh.hooks.as_ref()?;
        (self.displayed_key().as_ref() == Some(key)).then_some(hooks)
    }

    pub(in crate::root) fn history_hooks_loading(&self) -> bool {
        self.history_hooks().is_none()
            && self.history_stubs().is_some_and(|stubs| stubs.values().any(|stub| stub.hook_count > 0))
    }

    pub(in crate::root) fn history_shell_calls(&self, key: &ThreadKey) -> Option<impl FnOnce() -> Arc<[hisyocode_core::subagents::external::Call]> + Send + 'static> {
        let history = self.refresh.history.as_ref().filter(|history| &history.key == key)?.clone();
        Some(move || history.shell_calls.get_or_init(|| {
            History::shell_calls(&history.source, &history.stubs)
        }).clone())
    }

    pub(in crate::root) fn owned_transcript_plan(&self, session: &Session) -> Option<&session_list::TranscriptPlan> {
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

    pub(in crate::root) fn request_history_window(&mut self, window: Range<usize>, cx: &mut Context<Self>) {
        self.request_history_viewport(window, false, cx);
    }

    pub(in crate::root) fn request_tail_history_window(&mut self, window: Range<usize>, cx: &mut Context<Self>) {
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
                cache.selected_replay = None;
            }).detach();
        }
    }

    /// Prepare a complete history read for a background job.
    pub(in crate::root) fn read_owned_history(
        &self, session: &Session,
    ) -> impl FnOnce() -> Session + Send + 'static + use<> {
        let target = self.owned_history_target(session).map(|home| (home.to_owned(), self.live.supervisor_handle()));
        let session = session.clone();
        move || target.and_then(|(home, supervisor)| {
            session_list::load_thread(&home, &session.id.0, supervisor.as_ref())
        }).unwrap_or(session)
    }

    pub(in crate::root) fn owned_history_target(&self, session: &Session) -> Option<&Path> {
        let home = self.owned_history_home()?;
        // Membership is tracked in the displayed summaries, including while the watcher is busy.
        let key = ThreadKey::of(session);
        if key.0.starts_with('@') || self.provisional_owned.contains_key(&session.id.0)
            || self.fresh_launches.contains_key(&key) || self.list.index_of(&key).is_none() {
            return None;
        }
        Some(home)
    }

    pub(in crate::root) fn owned_history_home(&self) -> Option<&Path> {
        self.refresh.owned_watcher.as_ref()?;
        self.refresh.home.as_deref()
    }

    pub(crate) fn refresh_home(&self) -> PathBuf {
        self.refresh.home.clone().unwrap_or_else(hisyocode_core::sys::home_dir)
    }

    pub(in crate::root) fn phone_history(&self) -> Option<hisyocode_server::phone::phone_sidebar::ReadHistory> {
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
                hisyocode_core::event_replay::finish_live(home.as_path(), supervisor.as_ref(), id, &mut session, process_started_seq);
                (session, total)
            });
            hisyocode_core::dlog::ok_err("phone.history.page", &result);
            result.ok()
        }))
    }

    #[cfg(test)]
    pub(in crate::root) fn load_phone_test_home(&mut self, home: PathBuf) {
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

    pub(in crate::root) fn local_detail_session(&self) -> Option<&Session> {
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

    pub(in crate::root) fn refresh_detail(&mut self, cx: &mut Context<Self>) {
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
                if self.refresh.recent_message_preview.as_ref().is_some_and(|(preview_key, _)| *preview_key == key) {
                    self.refresh.recent_message_preview = None;
                }
                self.refresh.history = Some(history);
                self.show_prepared_rows(cx);
                self.refresh.window = 0..0;
                self.refresh.retain = 0..0;
                self.refresh.window_follows_tail = false;
                self.refresh.detail = None;
                self.refresh_find();
            }
        }
        if self.list.selected_detail().is_none() {
            let session = self.list.selected_session().unwrap();
            if let Some(home) = self.owned_history_target(session).map(Path::to_owned) {
                let thread = session.id.0.clone();
                self.load_recent_message_preview(home, thread, key.clone(), cx);
            }
        }
        let need_hooks = matches!(self.panel_tab(), Some(PanelTab::Hooks | PanelTab::Prompts));
        let detail_loaded = self.refresh.detail.as_ref() == Some(&(key.clone(), revision))
            && (!need_hooks || self.refresh.hooks.as_ref().is_some_and(|(loaded, _)| *loaded == key));
        let detail_failed = self.refresh.detail_failed.as_ref() == Some(&(key.clone(), revision));
        if !self.refresh.detail_busy {
            if let Some(watcher) = &self.refresh.owned_watcher {
                if (!detail_loaded || self.list.selected_detail().is_none()) && !detail_failed {
                    let histories = watcher.histories.clone();
                    let session = self.list.selected_session().unwrap();
                    let thread = session.id.0.clone();
                    let provider = session_list::runtime_name(&session.agent);
                    let is_agy = hisyocode_core::usage::usage_history::is_agy(provider);
                    self.load_owned_detail(histories, thread, key, revision, is_agy, need_hooks, cx);
                }
            } else if !detail_loaded {
                self.refresh.detail = Some((key, revision));
            }
        }
        self.refresh_detail_usage(cx);
    }

    fn load_recent_message_preview(
        &mut self, home: PathBuf, thread: String, key: ThreadKey, cx: &mut Context<Self>,
    ) {
        if self.refresh.recent_message_preview.as_ref().is_some_and(|(loaded, _)| loaded == &key) {
            return;
        }
        self.refresh.recent_message_preview = Some((key.clone(), None));
        // Start the tail read now, even if the foreground is still drawing the first frame.
        let read = cx.background_executor().spawn(async move {
            let _span = hisyocode_core::dlog::slow("events.history.preview");
            History::recent_messages(&home, &thread)
        });
        cx.spawn(async move |this, cx| {
            let messages = read.await;
            let _ = this.update(cx, |root, cx| {
                if root.refresh.recent_message_preview.as_ref().is_some_and(|(loaded, _)| loaded == &key) {
                    if root.selected_key().as_ref() == Some(&key) && root.list.selected_detail().is_none() {
                        let messages = messages.unwrap_or_else(|error| {
                            hisyocode_core::dlog::err("app.owned.recent-messages", &error);
                            Vec::new()
                        });
                        let preview = session_list::RecentMessagePreview::new(messages);
                        root.refresh.recent_message_preview = Some((key, Some(preview)));
                        root.notify_regions(root_regions::REGION_TRANSCRIPT, cx);
                    } else {
                        root.refresh.recent_message_preview = None;
                    }
                }
            });
        }).detach();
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
        let preview = self.refresh.owned_previews.contains_key(&key);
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
                        cache.selected_replay = None;
                    }
                    match cache.shared_replay(&thread) {
                        Some(replay) => replay,
                        None if preview => cache.selected_replay.get_or_insert_with(Default::default).clone(),
                        None => return None,
                    }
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
                    let prior = shown.as_ref().map(|history| history.source.as_ref());
                    let (session, stubs, process_started_seq, image_scan) = history.snapshot_desktop(prior);
                    let usage = (need_replay_usage && session.parent.is_none()).then(|| history.thread_usage());
                    Ok::<_, String>((session, stubs, process_started_seq, archived_hits, usage, hooks, image_scan, history.reconnecting()))
                }));
                if read.is_err() {
                    replay.history = None;
                }
                release_replay(&histories, &thread, replay);
                histories.lock().unwrap().trim(OWNED_HISTORY_CACHE);
                let (mut session, stubs, process_started_seq, archived_hits, usage, hooks, image_scan, reconnecting) = match read {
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
                hisyocode_core::event_replay::finish_live(home.as_path(), supervisor.as_ref(), &thread, &mut session, process_started_seq);
                let (session, _) = session_list::finish_owned_thread(&home, &thread, session);
                let progress = session.turns.last().filter(|turn| turn.status.is_active())
                    .map(|turn| TurnProgress { reconnecting, ..TurnProgress::from_turn(turn) });
                let plan = session_list::TranscriptPlan::prepare(&session, Some(&stubs));
                let rows = plan.prepare_rows(&session, shown.as_ref().map(|shown| &shown.rows));
                let images = plan.measure_images(&session, &rows, shown.as_ref().map(|shown| &shown.images));
                let session = Arc::new(session);
                let history = WindowedHistory {
                    key: background_key, stubs, plan, rows, images, source: session, progress, find_query,
                    shell_calls: std::sync::OnceLock::new(), archived_hits: archived_hits.into(),
                };
                Some((history, usage, hooks, image_scan))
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
                    if let Some((history, usage, hooks, image_scan)) = loaded {
                        root.refresh.detail = Some((key.clone(), revision));
                        root.refresh.detail_failed = None;
                        root.refresh.hooks = need_hooks.then(|| (key.clone(), hooks));
                        if let Some(usage) = usage {
                            root.refresh.replay_usage = Some((key.clone(), revision, Arc::new(usage)));
                        }
                        root.refresh.window = window_after;
                        let history = Arc::new(history);
                        let old_detail = root.list.selected_detail().cloned();
                        root.list.set_detail(history.source.clone());
                        if root.refresh.recent_message_preview.as_ref().is_some_and(|(preview_key, _)| *preview_key == key) {
                            root.refresh.recent_message_preview = None;
                        }
                        let recent = &mut root.refresh.recent_details;
                        let mut dropped_histories = Vec::new();
                        let mut i = 0;
                        while i < recent.len() {
                            if recent[i].key == history.key {
                                dropped_histories.push(recent.remove(i));
                            } else {
                                i += 1;
                            }
                        }
                        recent.insert(0, history.clone());
                        if recent.len() > 3 {
                            dropped_histories.extend(recent.drain(3..));
                        }
                        root.markdown_cache.get_mut()
                            .retain_turns(|turn| !history.stubs.contains_key(&(turn as usize)));
                        if let Some(old_history) = root.refresh.history.replace(history) {
                            dropped_histories.push(old_history);
                        }
                        if old_detail.is_some() || !dropped_histories.is_empty() {
                            cx.background_executor().spawn(async move {
                                drop((old_detail, dropped_histories));
                            }).detach();
                        }
                        root.show_prepared_rows(cx);
                        root.refresh_find();
                        if let Some(image_scan) = image_scan {
                            let key = key.clone();
                            cx.spawn(async move |this, cx| {
                                let success = cx.background_executor().spawn(async move { image_scan.run() }).await;
                                if !success { return; }
                                let _ = this.update(cx, |root, cx| {
                                    if root.selected_key().as_ref() == Some(&key) {
                                        root.refresh.detail_source_revision += 1;
                                        root.refresh.detail = None;
                                        root.refresh_detail(cx);
                                    }
                                });
                            }).detach();
                        }
                    } else {
                        root.refresh.detail = None;
                        root.refresh.detail_failed = Some((key.clone(), revision));
                    }
                    root.refresh_suggestions();
                    root.refresh_detail_usage(cx);
                } else {
                    root.refresh_detail(cx);
                }
                root.notify_detail_applied(cx);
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
        let is_agy = hisyocode_core::usage::usage_history::is_agy(&provider);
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
        let session: Arc<Session> = if detail_loaded {
            self.list.selected_detail().cloned().unwrap_or_else(|| Arc::new(session.clone()))
        } else {
            Arc::new(
                self.list.selected.and_then(|index| self.list.sessions.get(index)).unwrap_or(session).clone()
            )
        };
        let prices = self.refresh.prices.clone();
        let thresholds = self.refresh.thresholds.clone();
        self.refresh.usage_busy = true;
        cx.spawn(async move |this, cx| {
            let (usage, threshold) = cx.background_executor().spawn_labeled(*DETAIL_USAGE_TASK, async move {
                let prefs = hisyocode_core::providers::model_prefs::load_from(&home);
                if let Some((agy, location, id)) = agy_source {
                    let id = id.or_else(|| hisyocode_core::event_replay::native_session_id(&home, &session.id.0));
                    let usage = id.and_then(|id| {
                        let records = agy.lock().unwrap().read(&home, &location, &id, None);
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
                        root.notify_regions(root_regions::REGION_SHELL, cx);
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

    pub(in crate::root) fn refresh_remote_usage(&mut self, cx: &mut Context<Self>) {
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
                        .get(&session, history, hisyocode_core::providers::model_prefs::load())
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
}
