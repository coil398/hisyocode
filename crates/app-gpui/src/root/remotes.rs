use super::*;

impl RootView {
    pub(super) fn link_remote(&mut self, value: &str) -> Result<(), String> {
        let (origin, code) = links::parse_link_url(value)?;
        self.pair_remote(origin.clone(), links::Route::direct(origin), code)
    }

    pub(super) fn pair_remote(&mut self, id: String, route: links::Route, code: String) -> Result<(), String> {
        self.queue_remote(move || {
            let mut existing = None;
            for candidate in links::remotes()? {
                if RemoteAgent::matches_route_identity(&route, &candidate.token)? {
                    existing = Some(candidate);
                    break;
                }
            }
            if let Some(existing) = existing {
                links::add_route(&existing.id, &existing.token, route)?;
            } else {
                let local_name: String = hisyocode_core::sys::computer_name().chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                    .take(64).collect();
                let local_name = if local_name.is_empty() { "この PC" } else { &local_name };
                let (name, token) = RemoteAgent::pair_route(&route, &code, local_name)?;
                let (origin, routes) = match route {
                    links::Route::Url { origin, .. } => (origin, Vec::new()),
                    links::Route::Ssh { .. } => (String::new(), vec![route]),
                };
                links::add_remote(Remote { id, name, origin, token, routes })?;
            }
            Ok(Box::new(|root| {
                root.set_remotes(links::remotes()?);
                Ok(())
            }))
        })
    }

    pub(super) fn unlink_remote_named(&mut self, name: &str) -> Result<(), String> {
        let query = name.trim();
        if let Some(panel) = self.remotes.iter().find(|remote| remote.remote.id == query) {
            return self.unlink_remote(panel.remote.id.clone());
        }
        let matches: Vec<_> = self.remotes.iter()
            .filter(|remote| remote.remote.name == query)
            .collect();
        match matches.as_slice() {
            [] => Err("つないだ PC が見つかりません".into()),
            [only] => self.unlink_remote(only.remote.id.clone()),
            _ => Err("同じ名前の PC が複数あります。設定の「つないだ PC」から外してください".into()),
        }
    }

    pub(crate) fn unlink_remote(&mut self, id: String) -> Result<(), String> {
        self.queue_remote(move || {
            links::remove_remote(&id)?;
            Ok(Box::new(|root| {
                root.set_remotes(links::remotes()?);
                Ok(())
            }))
        })
    }

    pub(super) fn set_remotes(&mut self, remotes: Vec<Remote>) {
        let mut previous = std::mem::take(&mut self.remotes);
        self.remotes = remotes.into_iter().map(|remote| {
            match previous.iter().position(|panel| panel.remote.id == remote.id && panel.remote.token == remote.token) {
                Some(index) => {
                    let mut panel = previous.swap_remove(index);
                    if panel.remote != remote {
                        let connected = panel.connected();
                        panel.replace_routes(remote);
                        if connected && !panel.connected() {
                            self.cancel_watches_for_remote(&panel.remote.id);
                        }
                    }
                    panel
                }
                None => RemotePanel::new(remote),
            }
        }).collect();
        for panel in previous {
            self.cancel_watches_for_remote(&panel.remote.id);
            self.remote_stop_connection_changed(&panel.remote.id);
        }
        self.clear_pending_stops_for_removed_remotes();
        if self.selected_remote().is_none() {
            self.remote_selected = None;
        }
    }

    pub(super) fn record_remote_launch_route(&mut self, key: ThreadKey, route: Option<links::Route>) {
        if let Some(route) = route {
            let previous = self.sidebar.store.threads.get(&key).cloned();
            let meta = self.sidebar.store.threads.entry(key.clone()).or_default();
            meta.launch_route = Some(route);
            meta.changed_at = self.sidebar.now_ms;
            self.sidebar.persist_undos(vec![hisyocode_core::threads::Undo { key, previous }], Vec::new());
        }
    }

    pub(super) fn remote_launch_route(&self, key: &ThreadKey) -> Option<&links::Route> {
        self.sidebar.store.threads.get(key).and_then(|meta| meta.launch_route.as_ref())
            .or_else(|| self.remote_delegations.iter().find(|link| &link.child_key == key)?.launch_route.as_ref())
            .or_else(|| self.fanout_ui.launch_route(key))
    }

    pub(super) fn select_remote(&mut self, remote_id: String, thread: ThreadId) {
        let key = ThreadKey(format!("@{remote_id}:{}", thread.0));
        self.close_transfer_on_selection(&key);
        self.close_delegate_on_selection(&key);
        self.close_rollback_dialog();
        self.fork_dialog = None;
        self.fork_dialog_thread = None;
        if self.focus == Focus::ForkBranch { self.focus = Focus::List; }
        self.claim_thread_draft();
        self.reopen_unread_item();
        if self.remote_selected.as_ref().is_none_or(|(id, selected)| *id != remote_id || *selected != thread) {
            self.reset_child_controls_input();
            self.close_diff_discard();
            self.selection_revision += 1;
            self.close_conversation_preview();
            self.refresh.live_select = None;
            self.dismiss_selection_notices();
        }
        self.cancel_queue_edit();
        self.leave_hermes();
        self.leave_plugin();
        if self.new_thread.open {
            self.close_new_thread();
        }
        self.reveal_sidebar_selection.set(true);
        self.remote_selected = Some((remote_id, thread));
        if let Some((remote, thread)) = self.selected_remote() {
            self.reveal_thread_in_sidebar(&remote.key(thread), false);
        }
        self.list.selected = None;
        self.live.selected_thread = None;
        self.marked.clear();
        self.find.close();
        self.reset_tool_expansion_for_thread();
        self.sync_thread_draft();
    }

    pub(crate) fn selected_remote(&self) -> Option<(&RemotePanel, &ThreadId)> {
        let (remote_id, thread) = self.remote_selected.as_ref()?;
        let remote = self.remotes.iter().find(|remote| remote.remote.id == *remote_id)?;
        Some((remote, thread))
    }

    pub(crate) fn displayed_turn(&self) -> Option<(&str, RowStatus)> {
        if self.new_thread.open || self.displaying_web_plugin() {
            return None;
        }
        if let Some(id) = self.hermes.selected.as_deref() {
            return self.hermes.turn_status(id).map(|status| (self.hermes.title(id), status));
        }
        if let Some((remote, id)) = self.selected_remote() {
            let title = remote.session(id).map(|session| self.presented_title(session))
                .or_else(|| remote.panel.thread_info(&id.0).and_then(|info| info.prompt_title.as_deref()))
                .unwrap_or(&id.0);
            return Some((title, remote.thread_status(id)));
        }
        self.list.selected_session().map(|session| (self.presented_title(session), self.local_row_status(session)))
    }

    pub(super) fn send_remote(&mut self, open_new: bool) -> Result<(), String> {
        self.send_remote_prompt(open_new, false, None)
    }

    pub(super) fn send_remote_prompt(&mut self, open_new: bool, independent: bool, voice: Option<u64>) -> Result<(), String> {
        if let Some(action) = GoalAction::from_slash(&self.composer.draft).filter(|_| self.goal_thread().is_some()) {
            return self.send_goal_action(action, open_new, voice);
        }
        let (remote, thread) = self.selected_remote().ok_or("未選択")?;
        let agent = remote.agent();
        let thread = thread.clone();
        let source = remote.thread_source(&thread);
        let draft = self.composer.draft.clone();
        let images = self.composer_images()?;
        let text = self.composer.prompt_text();
        self.composer.message()?;
        let slash = parse_slash(&draft);
        let key = remote.key(&thread);
        let busy = remote.panel.threads.iter().any(|info| info.thread_id == thread && queue_thread_busy(info.status))
            || self.remote_sending.contains(&key)
            || self.remote_send_queues.contains_key(&key);
        if voice.is_none() && !independent && self.composer.send_mode == "queue" && busy {
            let input = if slash.is_some() { &draft } else { &text };
            self.enqueue_draft(input, images)?;
            return Ok(());
        }
        let legacy_host = remote.app_version.as_ref()
            .is_some_and(|(version, _)| hisyocode_core::update::release_update::is_older(version, "0.11.19"));
        let compact = matches!(&slash, Some(SlashOp::Compact));
        let mut options = self.composer_turn_options();
        let input = if slash.is_some() { &draft } else { &text };
        let selected = self.displayed_key();
        let cutoff = self.cache_compact_cutoff(remote.session(&thread), input);
        let pending = selected.as_ref().filter(|_| slash.is_none())
            .and_then(|key| self.show_pending_prompt(key, &text, &images, false));
        if !legacy_host {
            options.send_id = selected.as_ref().and_then(|key| self.track_pending_send(key, pending));
        }
        let waits_for_history = pending.is_some();

        self.queue_remote_composer(selected.clone(), independent, voice, pending, move || {
            let input = if slash.is_some() { &draft } else { &text };
            let compact_error = LivePanel::send_existing_input(&agent, &thread, input, &images, &options, cutoff, None)?;
            let finish: RemoteCompletion = Box::new(move |root| {
                if let Some(remote) = root.remotes.iter_mut().find(|remote| remote.owns(&source)) {
                    remote.wait_for_child_queue_poll(source.thread);
                }
                if let Some(key) = &selected {
                    root.thread_errors.remove(key);
                }
                let still_selected = root.displayed_key() == selected;
                if open_new && still_selected && !root.composer_has_prompt() {
                    root.open_new_thread()?;
                }
                if still_selected {
                    if compact { root.last_compact = Some("圧縮しました".into()); }
                    if let Some(error) = compact_error {
                        root.fill.note(error);
                    }
                    if !waits_for_history {
                        root.fill.announce(hisyocode_core::desktop::announce::sent());
                    }
                }
                Ok(())
            });
            Ok(finish)
        })
    }

    pub(super) fn queue_remote_composer(
        &mut self, key: Option<ThreadKey>, independent: bool, voice: Option<u64>, pending: Option<usize>,
        job: impl FnOnce() -> Result<RemoteCompletion, String> + Send + 'static,
    ) -> Result<(), String> {
        let consumed = PromptStash {
            draft: self.composer.draft.clone(),
            attachments: self.composer.attachments.clone(),
        };
        let reply = self.composer.reply.clone();
        self.composer.take_sent()?;
        if voice.is_none() {
            self.reset_composer_input();
        }
        let queue_key = key.clone();
        let send = move || {
            let result = job();
            let completion: RemoteCompletion = Box::new(move |root: &mut Self| {
                if let Some(id) = voice {
                    root.finish_voice_delivery(id, result.as_ref().map(|_| ()).map_err(Clone::clone));
                }
                match result {
                    Ok(finish) => finish(root).or_else(|error| root.thread_failed(key, error)),
                    Err(error) => {
                        if let Some(key) = key.as_ref() {
                            root.remove_pending_prompt(key, pending);
                        }
                        if voice.is_none() {
                            if let Some(key) = key.as_ref() {
                                root.restore_remote_conversation_draft(key, consumed, reply);
                            }
                        }
                        root.thread_failed(key, error)
                    }
                }
            });
            Ok(completion)
        };
        if independent {
            self.local_jobs.push(("conversation.remote.send", Box::new(send)));
            self.wake_send_jobs(Self::drive_local_jobs);
        } else {
            self.enqueue_remote_thread_send(queue_key, send)?;
        }
        Ok(())
    }

    pub(super) fn finish_remote_composer(
        &mut self, selected: Option<ThreadKey>, draft: &str, attachments: &[Attachment], open_new: bool,
    ) -> Result<(), String> {
        if self.displayed_key() != selected {
            if let Some(key) = selected { self.clear_conversation_draft(&key, draft, Some(attachments)); }
        } else {
            if self.composer.draft == draft && self.composer.attachments == attachments {
                self.composer.take_sent()?;
            }
            if open_new && self.composer.draft.is_empty() && self.composer.attachments.is_empty() {
                self.open_new_thread()?;
            }
        }
        Ok(())
    }

    pub(super) fn drive_selected_reconnect(&mut self, cx: &mut Context<Self>) {
        if !self.reconnect_switched_selection() {
            self.reconnect_selected_acp(cx);
        }
    }

    pub(super) fn queue_remote(&mut self, job: impl FnOnce() -> Result<RemoteCompletion, String> + Send + 'static) -> Result<(), String> {
        self.remote_jobs.push_back(Box::new(job));
        Ok(())
    }

    /// スレッドへの操作を他の PC に頼む。失敗はそのスレッドだけに出す。
    pub(super) fn queue_thread_remote(
        &mut self, key: Option<ThreadKey>,
        job: impl FnOnce() -> Result<RemoteCompletion, String> + Send + 'static,
    ) -> Result<(), String> {
        self.queue_remote(move || Ok(match job() {
            Ok(finish) => Box::new(move |root: &mut Self| finish(root).or_else(|error| root.thread_failed(key, error))),
            Err(error) => Box::new(move |root: &mut Self| root.thread_failed(key, error)),
        }))
    }

    pub(super) fn enqueue_remote_thread_send(
        &mut self,
        key: Option<ThreadKey>,
        job: impl FnOnce() -> Result<RemoteCompletion, String> + Send + 'static,
    ) -> Result<(), String> {
        if let Some(key) = key {
            self.remote_send_queues.entry(key).or_default().push_back(Box::new(job));
            self.wake_send_jobs(Self::drive_remote_sends);
            Ok(())
        } else {
            self.queue_remote(job)?;
            self.wake_send_jobs(Self::drive_remote_job);
            Ok(())
        }
    }

    pub(super) fn drive_remote_job(&mut self, cx: &mut Context<Self>) {
        if self.remote_busy {
            return;
        }
        let Some(job) = self.remote_jobs.pop_front() else {
            return;
        };
        self.remote_busy = true;
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { job() }).await;
            let _ = this.update(cx, |root, cx| {
                root.remote_busy = false;
                root.last_error = result.and_then(|finish| finish(root)).err();
                if let Some(error) = root.last_error.as_ref() {
                    root.fill.announce_error(error);
                }
                cx.notify();
                root.drive_remote_job(cx);
            });
        }).detach();
    }

    fn drive_remote_sends(&mut self, cx: &mut Context<Self>) {
        let ready: Vec<(ThreadKey, RemoteJob)> = self.remote_send_queues.iter_mut()
            .filter(|(key, queue)| !queue.is_empty() && !self.remote_sending.contains(*key))
            .filter_map(|(key, queue)| queue.pop_front().map(|job| (key.clone(), job)))
            .collect();
        self.remote_send_queues.retain(|_, queue| !queue.is_empty());
        for (key, job) in ready {
            self.remote_sending.insert(key.clone());
            let wakeup = Arc::new(terminal_worker::Wakeup::default());
            let (tx, rx) = mpsc::channel();
            let thread_wakeup = Arc::clone(&wakeup);
            let spawned = std::thread::Builder::new().name("remote.send".into()).spawn(move || {
                struct WakeOnDrop(Arc<terminal_worker::Wakeup>);
                impl Drop for WakeOnDrop {
                    fn drop(&mut self) {
                        self.0.signal(false);
                    }
                }
                let _wake = WakeOnDrop(thread_wakeup);
                {
                    let tx = tx;
                    let outcome = job();
                    let _ = tx.send(outcome);
                }
            });
            cx.spawn(async move |this, cx| {
                let result = match spawned {
                    Err(error) => Err(format!("送信スレッドを起動できませんでした: {error}")),
                    Ok(_) => loop {
                        match rx.try_recv() {
                            Ok(result) => break result,
                            Err(mpsc::TryRecvError::Empty) => {
                                let _ = wakeup.wait().await;
                            }
                            Err(mpsc::TryRecvError::Disconnected) => {
                                break Err("送信スレッドが途中で終了しました".into());
                            }
                        }
                    },
                };
                let _ = this.update(cx, |root, cx| {
                    root.remote_sending.remove(&key);
                    if let Err(error) = result.and_then(|finish| finish(root)) {
                        root.fill.announce_error(&error);
                        root.last_error = Some(error);
                    }
                    cx.notify();
                    root.drive_remote_sends(cx);
                });
            }).detach();
        }
    }

    #[cfg(test)]
    pub(crate) fn take_remote_job(&mut self) -> Option<RemoteJob> {
        if let Some(job) = self.remote_jobs.pop_front() {
            return Some(job);
        }
        let key = self.remote_send_queues.keys().next()?.clone();
        let job = self.remote_send_queues.get_mut(&key)?.pop_front();
        if self.remote_send_queues.get(&key).is_some_and(VecDeque::is_empty) {
            self.remote_send_queues.remove(&key);
        }
        job
    }

    #[cfg(test)]
    pub(crate) fn has_pending_remote_job(&self) -> bool {
        !self.remote_jobs.is_empty() || !self.remote_send_queues.is_empty()
    }

    pub(super) fn drive_remotes(&mut self, started: std::time::Instant, cx: &mut Context<Self>) {
        self.drive_remote_job(cx);
        self.drive_remote_sends(cx);
        let now = cx.background_executor().now().duration_since(started).as_millis() as u64;
        let model_remote = self.composer_model_remote_id()
            .or_else(|| self.fanout_model_remote_id()).map(str::to_string);
        let delegate_models: Vec<_> = self.remotes.iter().map(|panel| self.delegate_models_needed(&panel.remote.id)).collect();
        for (panel, delegate_models) in self.remotes.iter_mut().zip(delegate_models) {
            let models_needed = delegate_models || model_remote.as_deref() == Some(panel.remote.id.as_str());
            if let Some(poll) = panel.begin_poll(now, models_needed) {
                let id = poll.remote_id.clone();
                let generation = poll.generation;
                cx.spawn(async move |this, cx| {
                    let mut result = cx.background_executor().spawn(async move { poll.fetch() }).await;
                    let now = cx.background_executor().now().duration_since(started).as_millis() as u64;
                    let _ = this.update(cx, |root, cx| {
                        let notify = root.refresh.frame.features.notify;
                        if let Some(panel) = root.remotes.iter_mut().find(|panel| panel.remote.id == id && panel.generation == generation) {
                            let sidebar_error = panel.restore_sidebar_changes(&mut result);
                            let mut snapshot = result.snapshot;
                            let sidebar_fetched = snapshot.is_ok();
                            let initial = !panel.has_history;
                            let connected = panel.connected_route().cloned();
                            let shown = (panel.sidebar_revision, root.unread.revision);
                            let activity = snapshot.as_ref().map(|snapshot| panel.unread_activity(snapshot)).unwrap_or_default();
                            let notices = snapshot.as_mut().map(RemotePanel::take_turn_notices).unwrap_or_default();
                            let finished = panel.finish_poll(generation, snapshot, now, notify);
                            let update_error = sidebar_error.or_else(|| panel.update_error.take());
                            let mut changed = update_error.is_some() || !notices.is_empty() || panel.sidebar_revision != shown.0;
                            if update_error.is_some() {
                                root.last_error = update_error;
                            }
                            if finished {
                                let disconnected = connected.is_some() && panel.connected_route() != connected.as_ref()
                                    && panel.remote.routes().iter().any(|route| Some(route) != connected.as_ref()
                                        || matches!(route, links::Route::Ssh { .. }));
                                if disconnected {
                                    root.cancel_watches_for_remote(&id);
                                }
                                changed |= root.apply_resolved_exit_plans();
                                root.observe_thread_activity(activity, initial, cx);
                                if sidebar_fetched {
                                    root.sync_remote_sidebar_reads(&id);
                                }
                                if sidebar_fetched || !root.deferred_pr_actions.is_empty() {
                                    root.apply_closed_pr_action();
                                    root.auto_settle_threads(None);
                                }
                                root.sync_turn_announcements(notices);
                                root.reconcile_background_prompts();
                                root.resolve_pending_deep_link(cx);
                                if changed || root.unread.revision != shown.1 {
                                    let remote_keys: BTreeSet<ThreadKey> = root
                                        .session_grid
                                        .threads
                                        .iter()
                                        .filter(|key| {
                                            key.0
                                                .strip_prefix('@')
                                                .and_then(|rest| rest.strip_prefix(&id))
                                                .is_some_and(|rest| rest.starts_with(':'))
                                        })
                                        .cloned()
                                        .collect();
                                    for key in &remote_keys {
                                        root.bump_thread_revision(key);
                                    }
                                    root.sync_grid_tiles_for(&remote_keys, cx);
                                    cx.notify();
                                }
                            }
                        }
                    });
                }).detach();
            }
        }
    }
}
