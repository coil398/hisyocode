use super::*;

pub(super) type PrDelivery = (hisyocode_core::automation::Event, hisyocode_core::automation::PrDelivery);

pub(in crate::root) struct WatchedPull {
    pub(super) generation: u64,
    pub(super) next_tick: u64,
    pub(super) polling: bool,
    pub(super) watch: hisyocode_core::git::pr_watch::PrWatch,
    pub(super) undelivered: Vec<PrDelivery>,
}

impl WatchedPull {
    pub(in crate::root) fn new(cwd: PathBuf, number: u64, generation: u64) -> Self {
        Self {
            generation,
            next_tick: 0,
            polling: false,
            watch: hisyocode_core::git::pr_watch::PrWatch::new(cwd, number),
            undelivered: Vec::new(),
        }
    }
}

pub(super) fn deliver_pr_events(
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

pub(super) struct ScheduleJob {
    pub(super) project: ProjectDirectory,
    pub(super) manual: bool,
    pub(super) job: ThreadJob<schedule_ui::ScheduleResult>,
}

pub(super) struct TitleJob {
    pub(super) key: ThreadKey,
    pub(super) explicit: bool,
    pub(super) provider_location: (String, Option<String>),
    pub(super) job: ThreadJob<String>,
}

fn title_provider_location(session: &Session) -> (String, Option<String>) {
    let distro = match session.location.as_ref() {
        Some(Location::Wsl { distro }) => Some(distro.to_ascii_lowercase()),
        _ => None,
    };
    (session_list::runtime_name(&session.agent).to_owned(), distro)
}

impl RootView {
    pub(super) fn start_initial_provider_job(&mut self) {
        if self.refresh.initial_provider_job.is_some() { return; }
        let batch = self.refresh.initial_provider_pending.iter().filter(|key| self.refresh.initial_provider_unchecked.contains(*key))
            .filter_map(|key| self.list.index_of(&key).and_then(|index| self.list.sessions.get(index))
                .map(|session| (key.clone(), session.clone())))
            .collect::<Vec<_>>();
        if batch.is_empty() { return; }
        let Some(home) = self.term_base.clone() else { return };
        match ThreadJob::spawn("owned.provider-meta", move || {
            let started = std::time::Instant::now();
            let count = batch.len();
            let results = batch.into_iter().map(|(key, mut session)| {
                let id = session.id.0.clone();
                hisyocode_core::event_replay::finish_provider_summary(&home, &id, &mut session);
                (key, session)
            }).collect();
            hisyocode_core::dlog::kv("owned.provider-meta", &[
                ("n", &count.to_string()),
                ("ms", &started.elapsed().as_millis().to_string()),
            ]);
            Ok(results)
        }) {
            Ok(job) => self.refresh.initial_provider_job = Some(job),
            Err(error) => {
                hisyocode_core::dlog::err("owned.provider-meta.spawn", &error);
            }
        }
    }

    fn poll_initial_provider_job(&mut self, cx: &mut Context<Self>) {
        let Some(result) = self.refresh.initial_provider_job.as_ref().and_then(ThreadJob::poll) else { return };
        self.refresh.initial_provider_job = None;
        match result {
            Ok(results) => {
                let mut changed = false;
                for (key, enriched) in results {
                    changed |= apply_provider_result(
                        &mut self.list, &mut self.refresh.initial_provider_unchecked,
                        &mut self.refresh.initial_provider_pending, &key, &enriched,
                    );
                }
                if changed {
                    self.list.sidebar_revision += 1;
                    self.palette.invalidate_search();
                    self.notify_sidebar(cx);
                }
            }
            Err(error) => {
                hisyocode_core::dlog::err("owned.provider-meta", &error);
            }
        }
    }

    pub(in crate::root) fn refresh_live(&mut self, cx: &mut Context<Self>) {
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
                    root.sync_grid_tiles(cx);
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

    pub(in crate::root) fn refresh_schedule_background(&mut self, cx: &mut Context<Self>) {
        if self.refresh.schedule_loading || self.initial_list_pending() {
            return;
        }
        self.refresh.schedule_loading = true;
        let selected = self.action_project().ok();
        let home = self.schedule_home();
        cx.spawn(async move |this, cx| {
            let selected_project = selected.clone();
            let loaded = cx.background_executor().spawn(async move {
                let paths = hisyocode_core::automation::schedule::registered_projects(&home);
                let projects = paths.as_ref().into_iter().flatten()
                    .filter_map(|entry| ProjectDirectory::new(&entry.cwd, entry.location.clone()).ok())
                    .filter(|project| project_actions::config_root(project).is_ok_and(|path| path.is_dir()))
                    .fold(selected_project.into_iter().collect::<Vec<_>>(), |mut projects, project| {
                        if !projects.contains(&project) { projects.push(project); }
                        projects
                    });
                (paths.err(), projects.into_iter().map(|project| {
                    let result = schedule_ui::ScheduleProject::load_automatic(project.clone(), &home, hisyocode_core::sys::now_ms());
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
                    let now = hisyocode_core::sys::now_ms();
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

    pub(in crate::root) fn launch_schedule_job(
        &mut self, project: ProjectDirectory, batch: schedule_ui::ScheduleAttempt, manual: bool,
    ) -> Result<(), String> {
        let job = ThreadJob::spawn("schedule.run", move || batch.run())?;
        self.refresh.schedule_running.push(ScheduleJob { project, manual, job });
        Ok(())
    }

    pub(in crate::root) fn poll_schedule_jobs(&mut self, cx: &mut Context<Self>) {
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

    pub(in crate::root) fn refresh_pr_watches(&mut self, ticks: u64, cx: &mut Context<Self>) {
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
                    use hisyocode_core::desktop::notify::Kind;
                    use hisyocode_core::git::pr_watch::WatchEvent;
                    let _span = hisyocode_core::dlog::slow("gh.pr.watch.poll");
                    let number = watch.number;
                    let status = hisyocode_core::git::pr_open::status(&watch.cwd, Some(number));
                    let closed = status.as_ref().ok().and_then(|status| {
                        use hisyocode_core::git::prlink::PrState;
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
                        hisyocode_core::automation::pr_events(status, change, hisyocode_core::sys::now_ms())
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
                    let os_enabled = notice.is_some() && notify && hisyocode_core::desktop::notify::os_enabled();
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
                            use hisyocode_core::desktop::notify::{self, OsSink};
                            notify::post(true, &mut OsSink, kind, &text);
                        })
                        .detach();
                }
            })
            .detach();
        }
    }

    pub(super) fn finish_pr_watch(
        &mut self,
        key: &(PathBuf, u64),
        generation: u64,
        watch: hisyocode_core::git::pr_watch::PrWatch,
        closed: Option<(String, hisyocode_core::git::prlink::PrState)>,
    ) -> bool {
        let Some(current) = self.pr_watches.get_mut(key).filter(|current| current.generation == generation) else {
            return false;
        };
        if let Some((url, state)) = closed {
            self.pr_watches.remove(key);
            use hisyocode_core::git::prlink::LinkKind;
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

    pub(in crate::root) fn refresh_git_background(&mut self, cx: &mut Context<Self>) {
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
    pub(in crate::root) fn accept_git_status(&mut self, cwd: PathBuf, status: GitStatusView) -> bool {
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

pub(super) fn apply_provider_result(
    list: &mut SessionList,
    unchecked: &mut BTreeSet<ThreadKey>,
    pending: &mut BTreeSet<ThreadKey>,
    key: &ThreadKey,
    enriched: &Session,
) -> bool {
    if !unchecked.remove(key) { return false; }
    pending.remove(key);
    let Some(index) = list.index_of(key) else { return false };
    apply_provider_enrichment(&mut list.sessions[index], enriched)
}

pub(super) fn apply_provider_enrichment(current: &mut Session, enriched: &Session) -> bool {
    if current.updated_at != enriched.updated_at { return false; }
    let mut changed = false;
    if enriched.title_from_provider && (!current.title_from_provider || current.title != enriched.title) {
        current.title = enriched.title.clone();
        current.title_from_provider = true;
        changed = true;
    } else if current.title.is_none() && enriched.title.is_some() {
        current.title = enriched.title.clone();
        current.title_from_provider = enriched.title_from_provider;
        changed = true;
    }
    if enriched.model.model.is_some() && current.model.model != enriched.model.model {
        current.model.model = enriched.model.model.clone();
        changed = true;
    }
    changed
}

pub(in crate::root) fn git_status(cwd: &Path) -> GitStatusView {
    let ctx = hisyocode_core::git::checkpoint::git_context(cwd);
    GitStatusView {
        branch: ctx.as_ref().and_then(|ctx| ctx.branch.clone()),
        worktree: ctx.and_then(|ctx| ctx.worktree),
        changes: hisyocode_core::git::checkpoint::working_changes(cwd),
        ahead_behind: hisyocode_core::git::checkpoint::ahead_behind(cwd),
    }
}

impl RootView {
    pub(in crate::root) fn start_desktop_services(&mut self, live: LivePanel, cx: &mut Context<Self>) {
        self.live = live;
        self.start_limit_refresh();
        self.start_storage_maintenance(cx);
        let client = self.live.client();
        let supervisor = client.supervisor_handle();
        cx.spawn(async move |this, cx| {
            let locations = cx
                .background_executor()
                .spawn(async move {
                    if let Err(error) = hisyocode_core::secretary::pi::seed() {
                        hisyocode_core::dlog::err("secretary.seed", &error);
                    }
                    if let Some(supervisor) = supervisor {
                        if let Err(error) = hisyocode_core::secretary::worker::start_secretary_queue(supervisor) {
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
            let now = hisyocode_core::sys::now_ms();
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

    pub(in crate::root) fn request_thread_title(&mut self, key: &ThreadKey) -> Result<(), String> {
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
                if hisyocode_core::git::project_git::is_published(&project, &branch)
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
                hisyocode_core::git::project_git::rename_branch(&project, &branch, &name).map(Some)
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

    pub(super) fn title_candidates(&self) -> impl Iterator<Item = (&Session, ThreadKey)> {
        self.list.sessions.iter().filter(|session| !session.title_from_provider).filter_map(|session| {
            let key = ThreadKey::of(session);
            if self.refresh.initial_provider_unchecked.contains(&key) { return None; }
            let input = self.list.title_inputs.get(&key)?;
            titles::next_stage(session, input, self.sidebar.store.threads.get(&key))?;
            Some((session, key))
        })
    }

    pub(in crate::root) fn drive_thread_titles(&mut self, cx: &mut Context<Self>) {
        self.poll_initial_provider_job(cx);
        for key in self.selected_key().into_iter().chain(self.refresh.title_requests.iter().cloned()) {
            if self.refresh.initial_provider_unchecked.contains(&key) {
                self.refresh.initial_provider_pending.insert(key);
            }
        }
        self.start_initial_provider_job();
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
        if let Some(key) = explicit_key.as_ref().filter(|key| self.refresh.initial_provider_unchecked.contains(*key)) {
            self.refresh.title_requests.insert(key.clone());
            return;
        }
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

    pub(super) fn start_meta_hooks(&mut self, cx: &mut Context<Self>) {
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
                    hisyocode_core::git::prlink::refresh(
                        sessions.iter().map(|(key, session)| (key.clone(), session)),
                        &mut after,
                        features.auto_pr_link.value,
                        now,
                        &hisyocode_core::git::prlink::SystemGh,
                    );
                    if let Some(supervisor) = &supervisor {
                        if let Err(error) = supervisor.prune_events(&home, now, hisyocode_core::events::Retention::default()) {
                            hisyocode_core::dlog::err("events.prune", &error);
                        }
                    }
                    let mut resolved = hisyocode_core::secretary::extra::get_in(&home);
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

    pub(in crate::root) fn schedule_switched_pr_refresh(&mut self, anchor: &ThreadKey, active: &ThreadKey) {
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
            hisyocode_core::git::prlink::refresh(
                [(anchor.clone(), &session)], &mut after, features.auto_pr_link.value,
                now, &hisyocode_core::git::prlink::SystemGh,
            );
            Ok(Box::new(move |root| {
                root.apply_pr_link_refresh(&before, after);
                root.apply_closed_pr_action();
                root.auto_settle_threads(Some(&[anchor]));
                Ok(())
            }))
        })));
    }

    pub(in crate::root) fn auto_settle_threads(&mut self, only: Option<&[ThreadKey]>) {
        let due = self.sidebar.due_for_settle(&self.list.sessions, |session| {
            let key = ThreadKey::of(session);
            only.is_some_and(|keys| !keys.contains(&key))
                || self.auto_placement_blocked(session)
                || (self.fill.prefs.closed_pr_action == hisyocode_core::ui_prefs::ClosedPrAction::Archive
                    && self.sidebar.store.threads.get(&key).is_some_and(|meta| threads::closed_pr_pending_after(meta, session.updated_at)))
        });
        self.apply_auto_placement(&due, false, false, false);
    }

    pub(super) fn apply_pr_link_refresh(&mut self, before: &threads::MetaStore, after: threads::MetaStore) {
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

    pub(in crate::root) fn open_pending_folder(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn auto_compact_background(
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
}
