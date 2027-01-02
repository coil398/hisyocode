use super::*;

impl RootView {
    pub(super) fn send_fresh_prompt(&mut self, open_new: bool, batch: Option<(DiffPromptBatch, String)>) -> Result<(), String> {
        if batch.is_none() {
            self.composer.message()?;
        }
        if batch.is_none() && self.fresh_reservations.contains_key(&self.selection_revision) {
            let images = self.composer_images()?;
            let draft = PromptStash { draft: self.composer.draft.clone(), attachments: self.composer.attachments.clone() };
            let text = if parse_slash(&draft.draft).is_some() { draft.draft.clone() } else { self.composer.prompt_text() };
            let send_now = self.composer.send_mode == "now" && parse_slash(&draft.draft).is_none();
            self.composer.take_sent()?;
            self.fresh_reservations.get_mut(&self.selection_revision).unwrap()
                .push(FreshFollowup { draft, text, images, at_ms: self.sidebar.now_ms, send_now });
            return Ok(());
        }
        // 前の送信でスレッドを開始している途中。下書きは残し、エラーにはしない。
        if self.fresh_starting {
            return if batch.is_some() { Err("スレッドの開始中は送信できません".into()) } else { Ok(()) };
        }
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        let (provider, mut params) = self.fresh_start_params()?;
        self.remember_fresh_choice();
        let workspace = self.new_thread.workspace;
        let (batch, text, images) = if let Some((batch, text)) = batch {
            if self.new_thread.remote.is_some() || self.new_thread.cwd.trim().is_empty() {
                return Err("この PC の作業フォルダを選んでください".into());
            }
            (Some(batch), text, Vec::new())
        } else {
            if parse_slash(&self.composer.draft).is_some() {
                return Err("起動中のスレッドで使えます".into());
            }
            (None, self.composer.prompt_text(), self.composer_images()?)
        };
        let ultracode = self.fresh_ultracode();
        let planning = self.new_thread.plan_mode;
        if let Some(remote) = self.fresh_remote() {
            let draft = self.composer.draft.clone();
            let attachments = self.composer.attachments.clone();
            let remote_id = remote.remote.id.clone();
            let agent = remote.agent();
            let launch_route = remote.launch_route().cloned();
            self.queue_remote(move || {
                let started = (|| -> Result<_, String> {
                    let thread = agent.start(&provider, params.clone())?;
                    let options = TurnOptions { ultracode, service_tier: params.service_tier,
                        plan_mode: planning.then_some(true), ..TurnOptions::default() };
                    let sent = LivePanel::send_input_with_options(&agent, &thread, &text, &images, &options);
                    Ok((remote_id, launch_route, thread, sent))
                })();
                Ok(Box::new(move |root| {
                    root.fresh_starting = false;
                    let (remote_id, launch_route, thread, sent) = started?;
                    let key = ThreadKey(format!("@{remote_id}:{}", thread.0));
                    let plan_result = if planning { root.inherit_fresh_plan_mode(&key) } else { Ok(()) };
                    root.record_remote_launch_route(key.clone(), launch_route);
                    root.save_thread_permission(key.clone(), params.permission_mode);
                    if let Some(effort) = params.effort.as_ref() {
                        root.save_thread_model_effort(key.clone(), None, Some(effort.clone()));
                    }
                    if let Some(speed) = params.service_tier { root.save_thread_speed(key.clone(), speed); }
                    if let Some(on) = ultracode {
                        root.save_thread_ultracode(key.clone(), on);
                    }
                    let workspace_result = root.record_workspace(workspace, key.clone());
                    if let Some(effort) = params.effort {
                        root.launched_efforts.insert(thread.0.clone(), effort);
                    }
                    if root.new_thread.open {
                        let same_draft = root.composer.draft == draft
                            && root.composer.attachments == attachments;
                        root.finish_fresh_thread();
                        root.adopt_thread_draft(key);
                        root.select_remote(remote_id, thread);
                        if sent.is_ok() && same_draft {
                            root.composer.take_sent()?;
                            if open_new {
                                root.open_new_thread()?;
                            }
                        }
                    } else if sent.is_ok() {
                        root.discard_sent_fresh_draft(&PromptStash { draft, attachments });
                    }
                    let result = sent.and(workspace_result).and(plan_result);
                    if let Some(mut batch) = batch {
                        if result.is_ok() {
                            if let DiffPromptBatch::Review(review) = &mut batch {
                                root.carry_diff_review_to_started_thread(review);
                            }
                            return root.complete_diff_prompt_send(batch);
                        }
                        batch.log_result("failed");
                    }
                    result
                }))
            })?;
            self.fresh_starting = true;
            self.remember_fresh_folder();
            self.wake_send_jobs(Self::drive_remote_job);
            return Ok(());
        }
        let worktree = if self.fresh_worktree() {
            let project = self.primary_project()?;
            let branch = self.new_thread.worktree_branch.clone();
            let base = self.new_thread.worktree_base.clone();
            Some(FreshWorktree::Create { project, branch, base })
        } else {
            None
        };
        let supervisor = self.live.supervisor_handle().ok_or("スレッドを開始できません")?;
        let home = self.refresh_home();
        let project = self.new_thread.project.clone();
        let coordinator = params.project.as_ref().is_some_and(|project| project.coordinator);
        let checkpoint_cwd = match &worktree {
            Some(FreshWorktree::Create { project, .. }) => &project.cwd,
            _ => &params.cwd,
        };
        let checkpoint_folders = self.checkpoint_folders(None, checkpoint_cwd);
        let selection = self.selection_revision;
        let draft = batch.is_none().then(|| PromptStash {
            draft: self.composer.draft.clone(),
            attachments: self.composer.attachments.clone(),
        });
        let ordinary = batch.is_none();
        if ordinary {
            self.composer.take_sent()?;
        }
        let job = move || -> Result<RemoteCompletion, String> {
            let reserved = (|| -> Result<ThreadId, String> {
                let id = supervisor.reserve_thread_id().map_err(|error| error.to_string())?;
                if params.cwd.as_os_str().is_empty() {
                    params.cwd = hisyocode_core::git::worktrees::create_scratch(&home.join(".hisyocode"), &id.0)
                        .map_err(|error| {
                            hisyocode_core::dlog::err("worktrees.scratch", &error.to_string());
                            "作業場所を作れませんでした"
                        })?;
                }
                Ok(id)
            })();
            Ok(Box::new(move |root| {
                let followups = if ordinary {
                    root.fresh_reservations.remove(&selection).unwrap_or_default()
                } else {
                    Vec::new()
                };
                let select = root.selection_revision == selection;
                let prepared = reserved.and_then(|id| {
                    let meta = Self::fresh_thread_meta(&id, &provider, &params);
                    let mut preview = hisyocode_core::event_replay::session_from_events(&id.0, Some(&meta), &[]);
                    preview.started_at = Some(root.sidebar.now_ms);
                    let key = ThreadKey::of(&preview);
                    if planning { root.inherit_fresh_plan_mode(&key)?; }
                    Ok((key, preview))
                });
                let (key, preview) = match prepared {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        let recovered = draft.into_iter().chain(followups.into_iter().map(|followup| followup.draft))
                            .reduce(super::super::pending_prompt::merge_recovered_draft);
                        if let Some(recovered) = recovered {
                            root.recover_fresh_draft(recovered);
                        }
                        return Err(error);
                    }
                };
                root.save_thread_permission(key.clone(), params.permission_mode.clone());
                if let Some(speed) = params.service_tier { root.save_thread_speed(key.clone(), speed); }
                if let Some(on) = ultracode {
                    root.save_thread_ultracode(key.clone(), on);
                }
                root.fresh_launches.insert(key.clone(), FreshLaunch { preview, workspace, project, coordinator, state: FreshLaunchState::Starting });
                if select {
                    root.remember_fresh_folder();
                    if ordinary {
                        root.adopt_thread_draft(key.clone());
                    } else {
                        root.claim_thread_draft();
                    }
                    root.finish_fresh_thread();
                }
                let codex = provider.0 == "codex";
                let request = FreshLaunchRequest { provider, params, worktree, checkpoint_folders, started: false };
                root.submit_local_fresh(key.clone(), supervisor, request, text, images, open_new, batch, draft, select)?;
                let mut queue_error = None;
                for followup in followups {
                    let queued = root.enqueue_queue_prompt_with_front(
                        key.clone(), &followup.text, followup.images, followup.at_ms, codex && followup.send_now,
                    );
                    if let Err(error) = queued {
                        let current = root.conversation_draft(&key);
                        root.save_conversation_draft(&key, super::super::pending_prompt::merge_recovered_draft(followup.draft, current));
                        queue_error = Some(error);
                    }
                }
                queue_error.map_or(Ok(()), |error| Err(error.into()))
            }))
        };
        if self.desktop_services {
            if ordinary {
                self.fresh_reservations.entry(selection).or_default();
            }
            self.local_jobs.push(("supervisor.reserve", Box::new(job)));
            self.wake_send_jobs(Self::drive_local_jobs);
            Ok(())
        } else {
            job()?(self)
        }
    }

    pub(in crate::root) fn retry_local_fresh(&mut self, key: ThreadKey, open_new: bool) -> Result<(), String> {
        self.composer.message()?;
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        if parse_slash(&self.composer.draft).is_some() {
            return Err("起動中のスレッドで使えます".into());
        }
        let FreshLaunchState::Failed { request, .. } = &self.fresh_launches[&key].state else { return Ok(()) };
        let mut request = *request.clone();
        if !request.started {
            if let Some(mode) = self.saved_thread_permission(&key) {
                request.params.permission_mode = mode;
            }
        }
        let supervisor = self.live.supervisor_handle().ok_or("スレッドを開始できません")?;
        let text = self.composer.prompt_text();
        let images = self.composer_images()?;
        let draft = PromptStash { draft: self.composer.draft.clone(), attachments: self.composer.attachments.clone() };
        self.composer.take_sent()?;
        self.submit_local_fresh(key, supervisor, request, text, images, open_new, None, Some(draft), true)
    }

    fn submit_local_fresh(
        &mut self, key: ThreadKey, supervisor: hisyocode_core::agent::Supervisor,
        mut request: FreshLaunchRequest, text: String, images: Vec<PathBuf>, open_new: bool,
        mut batch: Option<DiffPromptBatch>, draft: Option<PromptStash>, select: bool,
    ) -> Result<(), String> {
        let launch = self.fresh_launches.get_mut(&key).unwrap();
        let id = ThreadId(launch.preview.id.0.clone());
        launch.preview.title = hisyocode_core::session::titles::from_prompt(&text);
        launch.state = FreshLaunchState::Starting;
        self.list.upsert_provisional(&key, launch.preview.clone());
        self.track_codex_turn(&key, &text);
        if select { self.select_key(&key); }
        if let Some(DiffPromptBatch::Review(batch)) = &mut batch {
            self.carry_diff_review_to_started_thread(batch);
        }
        let pending = self.show_pending_prompt(&key, &text, &images, false);
        let options = TurnOptions {
            send_id: self.track_pending_send(&key, pending),
            service_tier: request.params.service_tier,
            ultracode: self.thread_turn_options(&key).ultracode,
            plan_mode: self.plan_mode_for_thread(&key),
            ..TurnOptions::default()
        };
        let client = self.live.client();
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let account_home = self.refresh_home();
        let remember_native_launch = self.desktop_services;
        let job = move || -> Result<RemoteCompletion, String> {
            let result = (|| {
                if let Some(worktree) = request.worktree.clone() {
                    match worktree {
                        FreshWorktree::Create { project, branch, base } => match hisyocode_core::agent::delegate::prepare_worktree_with_setup_in(&home, &project.location, &project.cwd, draft.as_ref().map_or(text.as_str(), |draft| &draft.draft), branch, base.as_deref()) {
                            Ok((dir, _, _, _)) => { request.params.cwd = dir; request.worktree = None; }
                            Err(hisyocode_core::agent::delegate::WorktreePrepareError::Setup(failure)) => {
                                request.params.cwd = failure.worktree_path.clone();
                                let source = hisyocode_core::terminal::ProjectDirectory::new(&failure.source_cwd, project.location.clone()).ok();
                                request.worktree = hisyocode_core::terminal::ProjectDirectory::new(&failure.worktree_path, project.location.clone()).ok().and_then(|worktree_root| source.and_then(|source| hisyocode_core::terminal::ProjectDirectory::new(&failure.action_cwd, project.location.clone()).ok().and_then(|action_target| hisyocode_core::terminal::ProjectDirectory::new(&failure.main_repo_cwd, project.location.clone()).ok().map(|main_repo| FreshWorktree::RetrySetup { source, main_repo, worktree_root, action_target }))));
                                let error = failure.summary.clone(); return Err((error, Some(failure)));
                            }
                            Err(hisyocode_core::agent::delegate::WorktreePrepareError::Create(error)) => return Err((error, None)),
                        },
                        FreshWorktree::RetrySetup { source, main_repo, worktree_root, action_target } => match hisyocode_core::git::worktrees::run_worktree_setup_with_roots(&home, &source, &main_repo, &worktree_root, &action_target) {
                            Ok(_) => { request.params.cwd = worktree_root.cwd.clone(); request.worktree = None; }
                            Err(failure) => { let error = failure.summary.clone(); request.worktree = Some(FreshWorktree::RetrySetup { source, main_repo, worktree_root, action_target }); return Err((error, Some(failure))); }
                        },
                    }
                }
                if !request.started {
                    supervisor.start_reserved(&request.provider, request.params.clone(), id.clone())
                        .map_err(|error| (error.to_string(), None))?;
                    request.started = true;
                }
                let repos = request.checkpoint_folders.load(&request.params.cwd, &request.params.location);
                hisyocode_core::git::checkpoint::save_for_turn_repos_background_in(
                    &home, &repos, &request.params.location, &hisyocode_core::session::SessionId(id.0.clone()), || Ok(0),
                );
                LivePanel::send_input_with_options(client.as_ref(), &id, &text, &images, &options).map_err(|error| (error, None))
            })();
            if result.is_ok() && remember_native_launch && request.params.location == Location::Native {
                hisyocode_core::providers::account_profiles::remember_launch(
                    &account_home,
                    &request.provider.0,
                    &request.params.location,
                    request.params.account_profile.as_deref(),
                );
            }
            hisyocode_core::dlog::kv("agent.fresh.launch", &[
                ("thread", &id.0), ("provider", &request.provider.0),
                ("result", if result.is_ok() { "sent" } else { "failed" }),
            ]);
            Ok(Box::new(move |root| {
                if request.started && request.params.project.as_ref().is_some_and(|project| project.coordinator) {
                    root.reload_agent_projects();
                }
                let selected = root.displayed_key().as_ref() == Some(&key);
                let launch = root.fresh_launches.get_mut(&key).unwrap();
                if let Err((error, setup_failure)) = result {
                    hisyocode_core::dlog::err("agent.fresh.launch", &format!("thread={} {error}", id.0));
                    root.fill.announce_error(&error);
                    if let Some(failure) = &setup_failure { root.last_worktree_setup_failure = Some(failure.clone()); }
                    root.refresh.awaiting_codex_turns.remove(&key);
                    launch.state = FreshLaunchState::Failed { error: error.clone(), setup_failure, draft, request: Box::new(request) };
                    root.remove_pending_prompt(&key, pending);
                    if let Some(batch) = batch {
                        batch.log_result("failed");
                        return if root.desktop_services { Ok(()) } else { Err(error) };
                    }
                    if selected {
                        root.restore_failed_fresh_draft(&key);
                    }
                    return Ok(());
                }
                launch.state = FreshLaunchState::Sent;
                let workspace = launch.workspace;
                let codex = request.provider.0 == "codex";
                let workspace_result = root.record_local_fresh_launch(&id, key.clone(), request.provider, request.params, workspace);
                if !root.desktop_services {
                    root.live.refresh();
                }
                root.refresh_provisional_owned();
                if codex {
                    root.send_codex_followup(&key, &id);
                }
                if let Some(batch) = batch {
                    root.complete_diff_prompt_send(batch)?;
                    return workspace_result;
                }
                root.fill.announce(hisyocode_core::desktop::announce::sent());
                if selected && open_new && root.composer.draft.is_empty() && root.composer.attachments.is_empty() {
                    root.open_new_thread()?;
                }
                workspace_result
            }))
        };
        if self.desktop_services {
            self.local_jobs.push(("supervisor.start", Box::new(job)));
            self.wake_send_jobs(Self::drive_local_jobs);
            Ok(())
        } else {
            job()?(self)
        }
    }

    pub(in crate::root) fn observe_codex_turn(&mut self, event: Option<(ThreadId, bool)>) -> bool {
        let Some((id, completed)) = event else {
            // The old notification cannot arrive after a supervisor restart or a journal gap.
            for key in std::mem::take(&mut self.refresh.awaiting_codex_turns) {
                self.start_next_queued_local_send(&key);
            }
            return true;
        };
        if self.refresh.awaiting_codex_turns.is_empty() && self.queue.threads.is_empty() { return false; }
        let key = ThreadKey::for_runtime("codex", id.as_str());
        if completed {
            // An Idle snapshot may already have started the next queued turn.
            // A late completion must not release that turn's start marker.
            return self.queue.threads.contains_key(&key) && !matches!(self.try_start_queue_send(&key), Ok(false));
        }
        let opened = self.refresh.awaiting_codex_turns.remove(&key);
        if opened {
            self.start_next_queued_local_send(&key);
        }
        self.send_codex_followup(&key, &id) || opened
    }

    fn send_codex_followup(&mut self, key: &ThreadKey, id: &ThreadId) -> bool {
        if self.queue_explicit_front.is_empty() { return false; }
        if !self.next_queued_prompt(key, ThreadState::Busy).is_some_and(|item| {
            item.scheduled.is_none() && self.queue_explicit_front.contains(&(key.clone(), item.id))
        }) || !self.live.supervisor_handle().and_then(|supervisor| supervisor.status(id)).is_some_and(queue_thread_busy) {
            return false;
        }
        match self.try_start_queue_send(key) {
            Ok(started) => started,
            Err(error) => {
                hisyocode_core::dlog::kv("queue.flush", &[
                    ("thread", &key.0), ("reason", "codex_send_now"), ("result", "failed"),
                ]);
                hisyocode_core::dlog::err("queue.flush", &error);
                true
            }
        }
    }

    pub(in crate::root) fn fresh_launch_waiting(&self, key: &ThreadKey) -> bool {
        self.fresh_launches.get(key).is_some_and(|launch| match launch.state {
            FreshLaunchState::Starting => true,
            FreshLaunchState::Failed { .. } => {
                self.active_switch_key(key) == key && self.pending_provider_switch_for(key).is_none()
            }
            FreshLaunchState::Sent => false,
        })
    }

    pub(in crate::root) fn codex_turn_starting(&self, key: &ThreadKey) -> bool {
        self.refresh.awaiting_codex_turns.contains(key) || self.fresh_launches.get(key).is_some_and(|launch| {
            matches!(launch.state, FreshLaunchState::Starting)
                && session_list::runtime_name(&launch.preview.agent) == "codex"
        })
    }

    pub(in crate::root) fn local_reconnecting(&self, key: &ThreadKey) -> bool {
        self.desktop_services && self.refresh.reconnecting(key) && self.list.index_of(key).is_some()
    }

    pub(in crate::root) fn fresh_launch_failed(&self, key: &ThreadKey) -> bool {
        self.active_switch_key(key) == key
            && self.fresh_launches.get(key).is_some_and(|launch| matches!(launch.state, FreshLaunchState::Failed { .. }))
    }

    pub(in crate::root) fn failed_fresh_switch_anchor(
        &self, key: &ThreadKey,
    ) -> Option<(hisyocode_core::event_replay::ThreadMeta, String)> {
        let FreshLaunch { preview, state: FreshLaunchState::Failed { error, request, .. }, .. } =
            self.fresh_launches.get(key)? else { return None };
        let id = ThreadId(preview.id.0.clone());
        let mut meta = Self::fresh_thread_meta(&id, &request.provider, &request.params);
        meta.title = preview.title.clone();
        Some((meta, error.clone()))
    }

    pub(in crate::root) fn restore_failed_fresh_draft(&mut self, key: &ThreadKey) {
        if self.queue_editing.is_some() {
            return;
        }
        let Some(FreshLaunch { state: FreshLaunchState::Failed { draft, .. }, .. }) =
            self.fresh_launches.get_mut(key) else { return };
        if let Some(draft) = draft.take() {
            self.restore_sent_draft(draft);
        }
    }

    pub(in crate::root) fn render_archived_worktree_banner(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let record = self.archived_worktree_for_key(&self.displayed_key()?)?;
        let theme = Theme::current();
        let label = if record.had_changes {
            format!("保管した worktree（変更 {} 件）", record.changed_files.len())
        } else {
            "保管した worktree".into()
        };
        let mut banner = crate::ui::popover_surface(theme).id("archived-worktree")
            .flex().flex_wrap().items_center().gap_2().px_2().py_1().text_size(crate::theme::TEXT_SM)
            .child(label);
        for (id, label, command) in [
            ("archived-worktree-diff", "変更を見る", "worktree.showArchivedDiff"),
            ("archived-worktree-restore", "worktree を復元", "worktree.restore"),
        ] {
            banner = banner.child(crate::ui::compact_button(id, label, crate::ui::ButtonVariant::Secondary, false, true, theme)
                .debug_selector(move || id.into())
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                    root.activate_from_button(command, window, cx);
                })));
        }
        Some(banner)
    }

    pub(in crate::root) fn render_fresh_launch_status(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let key = self.displayed_key()?;
        if self.active_switch_key(&key) != &key {
            return None;
        }
        let launch = self.fresh_launches.get(&key)?;
        let theme = Theme::current();
        match &launch.state {
            FreshLaunchState::Sent if !self.refresh.awaiting_codex_turns.contains(&key) => None,
            FreshLaunchState::Starting | FreshLaunchState::Sent => Some(div().id("fresh-starting")
                .debug_selector(|| "fresh-starting".into()).py_1()
                .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1])).child("開始中…")),
            FreshLaunchState::Failed { error, setup_failure: Some(failure), .. } => {
                let failure = std::sync::Arc::new(failure.clone());
                Some(crate::ui::error_banner_shell(theme)
                    .id("fresh-start-error").debug_selector(|| "fresh-start-error".into())
                    .text_color(rgb(theme.danger)).child(hisyocode_core::i18n::format_error(self.fill.prefs.language, error)).child(crate::ui::compact_button("fresh-start-open-error", hisyocode_core::i18n::ui_label(self.fill.prefs.language, "原因を開く"), crate::ui::ButtonVariant::Ghost, false, true, theme).debug_selector(|| "fresh-start-open-error".into()).on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| { root.last_error = root.open_worktree_setup_failure(&failure).err(); cx.notify(); }))))
            },
            FreshLaunchState::Failed { error, setup_failure: None, .. } => Some(crate::ui::error_banner_shell(theme)
                .id("fresh-start-error").debug_selector(|| "fresh-start-error".into()).text_color(rgb(theme.danger)).child(hisyocode_core::i18n::format_error(self.fill.prefs.language, error))),
        }
    }

    pub(in crate::root) fn fresh_thread_meta(
        id: &ThreadId, provider: &ProviderId, params: &StartParams,
    ) -> hisyocode_core::event_replay::ThreadMeta {
        hisyocode_core::event_replay::ThreadMeta {
            side_session: params.side_session,
            account_profile: params.account_profile.clone(),
            thread_id: id.0.clone(),
            agent: provider.0.clone(),
            cwd: Some(params.cwd.display().to_string()),
            location: Some(params.location.clone()),
            title: None,
            native_session_id: None,
            model: params.model.clone(),
            parent: None,
        }
    }

    fn record_local_fresh_launch(
        &mut self, id: &ThreadId, key: ThreadKey, provider: ProviderId, params: StartParams,
        workspace: Option<u64>,
    ) -> Result<(), String> {
        self.live.cwd = params.cwd.display().to_string();
        self.live.model = params.model.clone().unwrap_or_default();
        let saved = self.saved_thread_permission(&key);
        let effective = saved.clone().unwrap_or_else(|| params.permission_mode.clone());
        self.live.permission = effective.clone();
        self.live.selected_location = self.live.locations.iter().position(|place| *place == params.location).unwrap_or(0);
        if let Some(index) = self
            .live
            .providers
            .iter()
            .position(|row| row.id == provider)
        {
            self.live.select_provider(index);
        }
        if self.selected_key().as_ref() == Some(&key) {
            self.live.selected_thread = self.live.threads.iter().position(|thread| &thread.thread_id == id);
        }
        let meta = Self::fresh_thread_meta(id, &provider, &params);
        if saved.is_none() {
            self.save_thread_permission(key.clone(), params.permission_mode.clone());
        }
        if let Some(changed) = saved.filter(|mode| *mode != params.permission_mode) {
            let agent = self.live.client();
            let thread = id.clone();
            let owner = Some(key.clone());
            if let Err(error) = self.queue_thread_remote(owner.clone(), move || {
                agent.set_permission_mode(&thread, &changed)?;
                Ok(Box::new(|_| Ok(())))
            }) {
                let _ = self.thread_failed(owner, error);
            }
        }
        if let Some(effort) = params.effort {
            self.save_thread_model_effort(key.clone(), None, Some(effort));
        }
        self.provisional_owned.insert(id.0.clone(), meta);
        self.record_workspace(workspace, key)
    }

    fn finish_fresh_thread(&mut self) {
        self.new_thread = FreshThread::default();
        self.composer.set_model(None);
        self.composer.effort = None;
        self.focus_composer();
    }
}
