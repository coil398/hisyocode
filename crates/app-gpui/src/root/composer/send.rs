use super::*;

pub(in crate::root) struct QueuedLocalSend {
    pub(in crate::root) text: String,
    pub(in crate::root) images: Vec<std::path::PathBuf>,
    pub(in crate::root) open_new: bool,
    pub(in crate::root) diff_prompt: Option<DiffPromptBatch>,
    pub(in crate::root) draft: Option<PromptStash>,
    pub(in crate::root) pending: Option<usize>,
    pub(in crate::root) options: TurnOptions,
    /// Handed back by a provider that was stopped before taking it in.
    pub(in crate::root) resend: bool,
}

pub(in crate::root) struct AcceptedPrompt {
    pub(in crate::root) text: String,
    pub(in crate::root) at: Instant,
}

pub(in crate::root) const DUPLICATE_QUEUE_WINDOW: Duration = Duration::from_secs(3);

pub(in crate::root) const JUST_DO_PROMPT: &str = "確認はいらない。止まったところからそのまま進めて";

pub(in crate::root) enum LocalSendTarget {
    SwitchProvider {
        anchor: ThreadKey,
        pending: Box<hisyocode_core::providers::provider_switch::PendingSwitch>,
        prepare_handoff: Box<dyn FnOnce() -> String + Send>,
        failed_anchor: Option<(PathBuf, hisyocode_core::event_replay::ThreadMeta, String)>,
        params: Box<StartParams>,
        finished: provider_switch_ui::SwitchAcknowledgements,
    },
    Active { thread: ThreadId, home: std::path::PathBuf, folders: CheckpointFolders },
    Saved {
        home: std::path::PathBuf,
        session: Box<Session>,
        permission: hisyocode_core::session::PermissionMode,
        folders: CheckpointFolders,
    },
}

impl LocalSendTarget {
    pub(in crate::root) fn send(
        self, client: &dyn AgentClient, text: &str, images: &[std::path::PathBuf], options: TurnOptions,
        idle_cutoff_ms: Option<u64>, reason: &str, scheduled: bool,
    ) -> Result<(ThreadId, Option<String>), String> {
        let (thread, home, options, folders) = match self {
            Self::SwitchProvider { anchor, pending, prepare_handoff, failed_anchor, params, finished } =>
                return provider_switch_ui::send_provider_switch(
                    client, anchor, *pending, &prepare_handoff(), failed_anchor, *params, finished, text, images, options,
                ),
            Self::Active { thread, home, folders } => (thread, home, options, folders),
            Self::Saved { home, session, permission, folders } => {
                let result = LivePanel::resume_session_in(client, &home, &session, &options, permission);
                hisyocode_core::dlog::kv("agent.resume", &[
                    ("thread", &session.id.0), ("provider", session_list::runtime_name(&session.agent)),
                    ("reason", reason), ("result", if result.is_ok() { "connected" } else { "failed" }),
                ]);
                (result?, home, TurnOptions { service_tier: options.service_tier, send_id: options.send_id, plan_mode: options.plan_mode, permission_mode: options.plan_mode.and(options.permission_mode), ..TurnOptions::default() }, folders)
            }
        };
        if scheduled {
            client.send_prompt_with_options(&thread, &LivePanel::prompt_parts(text, images), &options)?;
            return Ok((thread, None));
        }
        let compact_error = LivePanel::send_existing_input(client, &thread, text, images, &options, idle_cutoff_ms, Some((&home, &folders)))?;
        Ok((thread, compact_error))
    }
}

pub(in crate::root) enum QueueDelivery {
    Sent(Option<String>),
    Steered,
    Interrupted,
    Ready,
    Deferred,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueSendAction {
    Send,
    Wait,
    Steer,
    Interrupt,
}

impl QueueSendAction {
    pub(in crate::root) fn for_busy(supervisor: &hisyocode_core::agent::Supervisor, thread: &ThreadId) -> Result<Self, &'static str> {
        match supervisor.thread_capabilities(thread) {
            Some(caps) if caps.steer || caps.mid_turn_prompt => Ok(Self::Steer),
            Some(caps) if caps.interrupt => Ok(Self::Interrupt),
            _ => Err("このスレッドはアプリから操作できません"),
        }
    }
}

impl RootView {
    pub(crate) fn can_just_do(&self) -> bool {
        !self.new_thread.open
            && self.displayed_key().is_some()
            && !self.displaying_hermes()
            && !self.displaying_web_plugin()
            && !self.showing_external_thread()
            && !self.composer_answers_question()
            && !self.composer_secret()
    }

    pub(in crate::root) fn just_do_interrupts_for_permission(&self) -> bool {
        if self.remote_selected.is_some() || self.pending_provider_switch().is_some() {
            return false;
        }
        let Some((thread, SessionStatus::WaitingApproval)) = self.local_thread_state(self.list.selected_session()) else {
            return false;
        };
        self.thread_provider_location().is_some_and(|(provider, _)| provider.as_str() == "codex")
            && self.current_permission() == hisyocode_core::session::PermissionMode::FullAccess
            && self.composer_turn_options().plan_mode != Some(true)
            && self.conversation_supervisor().is_some_and(|supervisor| {
                let pending = supervisor.pending_requests(&thread);
                !pending.is_empty() && pending.iter().all(|approval| matches!(approval.kind,
                    ApprovalKind::Command { .. } | ApprovalKind::FileChange { .. } | ApprovalKind::Permissions { .. }
                ))
            })
    }

    pub(in crate::root) fn send_just_do(&mut self) -> Result<(), String> {
        if !self.can_just_do() {
            return Err("この会話には送信できません".into());
        }
        if self.remote_selected.is_some() {
            let (remote, thread) = self.selected_remote().ok_or("この会話には送信できません")?;
            let agent = remote.agent();
            let thread = thread.clone();
            let text = JUST_DO_PROMPT.to_owned();
            let options = self.composer_turn_options();
            let selected = self.displayed_key();
            let cutoff = self.cache_compact_cutoff(remote.session(&thread), &text);
            let pending = selected.as_ref().and_then(|key| self.show_pending_prompt(key, &text, &[], false));
            let error_key = selected.clone();
            self.enqueue_remote_thread_send(selected.clone(), move || {
                let result = LivePanel::send_existing_input(&agent, &thread, &text, &[], &options, cutoff, None);
                Ok(Box::new(move |root| {
                    match result {
                        Ok(compact_error) => {
                            if let Some(key) = &selected {
                                root.thread_errors.remove(key);
                                root.recent_sent_prompts.insert(key.clone(), AcceptedPrompt { text, at: Instant::now() });
                            }
                            if let Some(error) = compact_error.filter(|_| root.displayed_key() == selected) {
                                root.fill.note(error);
                            }
                            if root.displayed_key() == selected {
                                root.fill.announce(hisyocode_core::desktop::announce::sent());
                            }
                            Ok(())
                        }
                        Err(error) => {
                            if let Some(key) = &error_key {
                                root.remove_pending_prompt(key, pending);
                            }
                            root.thread_failed(error_key, error)
                        }
                    }
                }))
            })?;
            return Ok(());
        }

        let key = self.selected_key().ok_or("この会話には送信できません")?;
        if self.queue_send_now_item.get(&key).is_some_and(|id| {
            self.queue_items().iter().any(|item| &item.id == id && item.text == JUST_DO_PROMPT)
        }) {
            return Ok(());
        }
        if self.just_do_interrupts_for_permission() {
            let item = self.enqueue_queue_prompt(key, JUST_DO_PROMPT, Vec::new(), self.sidebar.now_ms)?;
            self.queue_selected = Some(item.id);
            return self.queue_interrupt_and_send(false);
        }
        if self.refresh.reconnecting.contains_key(&key) || self.fresh_launch_waiting(&key) || self.thread_send_pending(&key) {
            let now = self.sidebar.now_ms;
            let item = self.enqueue_queue_prompt(key, JUST_DO_PROMPT, Vec::new(), now)?;
            self.queue_selected = Some(item.id);
            self.fill.announce(hisyocode_core::desktop::announce::sent());
            return Ok(());
        }
        if self.is_selected_busy() {
            return self.steer_composer(JUST_DO_PROMPT.into(), Vec::new(), false, true);
        }
        if self.desktop_services {
            self.schedule_local_send(JUST_DO_PROMPT.into(), Vec::new(), false, None, true)
        } else {
            self.send_local_prompt(JUST_DO_PROMPT, &[], "composer_send", false, None)?;
            self.fill.announce(hisyocode_core::desktop::announce::sent());
            Ok(())
        }
    }

    pub(in crate::root) fn send_composer(&mut self) -> Result<(), String> {
        self.send_composer_prompt(false)
    }

    pub(in crate::root) fn send_composer_prompt(&mut self, independent: bool) -> Result<(), String> {
        if self.composer_secret() && self.composer_has_prompt() {
            return self.answer_user_input();
        }
        if self.queue_editing.is_some() {
            return self.queue_apply_edit();
        }
        if let Some(result) = self.try_app_slash() {
            return result;
        }
        // 空の入力欄では送るものがないので、エラーも出さずに何もしない。
        if !self.composer_has_prompt() {
            return Ok(());
        }
        if self.empty_composer() {
            self.composer.message()?;
            self.open_new_thread()?;
        }
        if self.new_thread.open {
            return self.send_fresh_thread(false);
        }
        if self.displaying_web_plugin() {
            return Err("プラグイン画面では送信できません".into());
        }
        if self.displaying_hermes() {
            if matches!(self.hermes.approval().map(|request| &request.kind), Some(ApprovalKind::UserInput { .. })) {
                return self.answer_user_input();
            }
            return self.send_hermes(None);
        }
        // 質問カードが出ている間は、入力欄の文をその質問の答えにする。
        if self.composer_answers_question() {
            return self.submit_input_answer(None);
        }
        if let Some(result) = self.try_mention_delegation(false) {
            return result;
        }
        if self.remote_selected.is_some() {
            return self.send_remote_prompt(false, independent, None);
        }
        self.send_composer_inner(false)
    }

    pub(in crate::root) fn send_and_new(&mut self) -> Result<(), String> {
        if self.composer_secret() && self.composer_has_prompt() {
            return self.answer_user_input();
        }
        if self.queue_editing.is_some() {
            return self.queue_apply_edit();
        }
        if let Some(result) = self.try_app_slash() {
            return result;
        }
        // 空の入力欄では送るものがないので、エラーも出さずに何もしない。
        if !self.composer_has_prompt() {
            return Ok(());
        }
        if self.empty_composer() {
            self.composer.message()?;
            self.open_new_thread()?;
        }
        if self.new_thread.open {
            return self.send_fresh_thread(true);
        }
        if self.displaying_web_plugin() {
            return Err("プラグイン画面では送信できません".into());
        }
        if self.displaying_hermes() || self.composer_answers_question() { return self.send_composer(); }
        if let Some(result) = self.try_mention_delegation(true) {
            return result;
        }
        if self.remote_selected.is_some() {
            return self.send_remote(true);
        }
        self.send_composer_inner(true)
    }

    pub(in crate::root) fn send_composer_inner(&mut self, open_new: bool) -> Result<(), String> {
        let key = self.selected_key();
        self.submit_local_composer(open_new)?;
        if let Some(key) = key {
            self.unarchive_for_desktop_send(&key);
        }
        Ok(())
    }

    fn submit_local_composer(&mut self, open_new: bool) -> Result<(), String> {
        if self.showing_external_thread() {
            return Err("この会話には送信できません".into());
        }
        if let Some(key) = self.selected_key().filter(|key| self.fresh_launch_failed(key) && self.pending_provider_switch().is_none()) {
            return self.retry_local_fresh(key, open_new);
        }
        self.composer.message()?;
        let images = self.composer_images()?;
        let draft = self.composer.draft.clone();
        let switching = self.pending_provider_switch().is_some() && parse_slash(&draft).is_none();
        if let Some(action) = GoalAction::from_slash(&draft).filter(|_| self.goal_thread().is_some()) {
            return self.send_goal_action(action, open_new, None);
        }
        let is_slash = parse_slash(&draft).is_some();
        let text = if is_slash { draft } else { self.composer.prompt_text() };
        // 開始・再接続中・送信中に送った文はキューで預かる。
        let waiting = self.selected_key().is_some_and(|key| {
            if self.refresh.reconnecting.contains_key(&key) || self.fresh_launch_waiting(&key) {
                return true;
            }
            if !self.thread_send_pending(&key) {
                return false;
            }
            // Antigravity は圧縮のターンにも追送できる。
            let can_steer_compaction = !switching && !is_slash && self.composer.send_mode == "now"
                && self.transcript_session().is_some_and(|session| {
                    session.compacting_since.is_some() && session_list::runtime_name(&session.agent) == "agy"
                });
            if can_steer_compaction {
                hisyocode_core::dlog::kv("composer.send", &[("thread", &key.0), ("route", "steer_during_compaction")]);
            }
            !can_steer_compaction
        });
        let busy = self.is_selected_busy();
        if waiting || ((switching || self.composer.send_mode == "queue") && busy) {
            // 「すぐ送る」の文は、前の送信が届いたら作業中でもすぐ送る。
            let front = waiting && !switching && !is_slash && self.composer.send_mode != "queue"
                && self.selected_owned_thread().zip(self.live.supervisor_handle())
                    .and_then(|(thread, supervisor)| supervisor.thread_capabilities(&thread))
                    .is_some_and(|caps| caps.steer || caps.mid_turn_prompt);
            if !self.enqueue_draft_at(&text, images, front)? {
                return Ok(());
            }
        } else if switching {
            return self.schedule_local_send(text, images, false, None, false);
        } else if busy && self.composer.send_mode != "queue" {
            if is_slash {
                if !self.enqueue_draft(&text, images)? { return Ok(()); }
            } else if let (Some(thread), Some(supervisor)) = (self.selected_owned_thread(), self.live.supervisor_handle()) {
                let Some(caps) = supervisor.thread_capabilities(&thread) else {
                    return self.enqueue_draft(&text, images).map(|_| ());
                };
                if caps.steer {
                    return self.steer_composer(text, images, open_new, false);
                } else if caps.mid_turn_prompt {
                    if self.desktop_services {
                        return self.schedule_local_send(text, images, open_new, None, false);
                    }
                    self.send_local_prompt(&text, &images, "composer_send", false, None)?;
                    self.composer.take_sent()?;
                } else {
                    if !self.enqueue_draft(&text, images)? { return Ok(()); }
                }
            } else if !self.enqueue_draft(&text, images)? {
                return Ok(());
            }
        } else if self.desktop_services {
            return self.schedule_local_send(text, images, open_new, None, false);
        } else {
            self.send_local_prompt(&text, &images, "composer_send", false, None)?;
            self.composer.take_sent()?;
        }
        if open_new {
            self.open_new_thread()?;
        }
        Ok(())
    }

    pub(in crate::root) fn composer_interrupt_and_send(&mut self) -> Result<(), String> {
        if self.composer_secret() && self.composer_has_prompt() {
            return self.answer_user_input();
        }
        if self.queue_editing.is_some() {
            return self.queue_apply_edit();
        }
        if let Some(result) = self.try_app_slash() {
            return result;
        }
        if !self.composer_has_prompt() {
            return Ok(());
        }
        if self.empty_composer() || self.new_thread.open || self.composer_answers_question() {
            return self.send_composer();
        }
        if self.displaying_web_plugin() || self.displaying_hermes() || self.remote_selected.is_some() {
            return Err("このスレッドでは中断して送れません".into());
        }
        if self.showing_external_thread() {
            return Err("この会話には送信できません".into());
        }

        let draft = self.composer.draft.clone();
        if let Some(action) = GoalAction::from_slash(&draft).filter(|_| self.goal_thread().is_some()) {
            return self.send_goal_action(action, false, None);
        }
        let waiting = self.selected_key().is_some_and(|key| {
            self.refresh.reconnecting.contains_key(&key)
                || self.fresh_launch_waiting(&key)
                || self.thread_send_pending(&key)
        });
        let busy = self.is_selected_busy();
        if !busy && !waiting {
            return self.send_composer_inner(false);
        }
        let switching = self.pending_provider_switch().is_some() && parse_slash(&draft).is_none();
        let images = self.composer_images()?;
        let is_slash = parse_slash(&draft).is_some();
        let text = if is_slash { draft } else { self.composer.prompt_text() };
        if waiting || switching || is_slash {
            self.enqueue_draft(&text, images)?;
            return Ok(());
        }

        let thread = self.selected_owned_thread().ok_or("このスレッドはアプリから操作できません")?;
        let supervisor = self.live.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
        if !supervisor.thread_capabilities(&thread).is_some_and(|caps| caps.interrupt) {
            return Err("このスレッドは中断できません".into());
        }
        let key = self.queue_key().ok_or("未選択")?;
        let now = self.sidebar.now_ms;
        let item = self.enqueue_queue_prompt(key, &text, images, now)?;
        self.composer.take_sent()?;
        self.queue_selected = Some(item.id);
        self.queue_interrupt_and_send(true)
    }

    pub(crate) fn can_interrupt_and_send_composer(&self) -> bool {
        if self.new_thread.open || self.remote_selected.is_some() || self.displaying_hermes()
            || self.displaying_web_plugin() || !self.is_selected_busy()
        {
            return false;
        }
        self.selected_owned_thread().and_then(|thread| self.live.supervisor_handle()
            .and_then(|supervisor| supervisor.thread_capabilities(&thread)))
            .is_some_and(|caps| caps.interrupt)
    }

    fn steer_composer(&mut self, text: String, images: Vec<std::path::PathBuf>, open_new: bool, preserve_composer: bool) -> Result<(), String> {
        let key = self.queue_key().ok_or("未選択")?;
        let thread = self.selected_owned_thread().ok_or("このスレッドはアプリから操作できません")?;
        let supervisor = self.live.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
        let parts = LivePanel::prompt_parts(&text, &images);
        let draft = (!preserve_composer).then(|| PromptStash {
            draft: self.composer.draft.clone(), attachments: self.composer.attachments.clone(),
        });
        if !preserve_composer { self.composer.take_sent()?; }
        let pending = self.show_pending_prompt(&key, &text, &images, false);
        let error_key = key.clone();
        let complete = move |root: &mut Self, result: Result<bool, String>| -> Result<(), String> {
            let selected = root.displayed_key().as_ref() == Some(&key);
            match result {
                Ok(true) => {
                    root.thread_errors.remove(&key);
                    root.recent_sent_prompts.insert(key, AcceptedPrompt { text, at: Instant::now() });
                }
                Ok(false) => {
                    root.remove_pending_prompt(&key, pending);
                    let queue_key = key.clone();
                    let now = root.sidebar.now_ms;
                    let item = match root.enqueue_queue_prompt(queue_key, &text, images, now) {
                        Ok(item) => item,
                        Err(error) => {
                            match draft {
                                Some(draft) => root.recover_failed_send(key, draft, error.into()),
                                None => { root.thread_failed(Some(key), error.into())?; }
                            }
                            return Err(error.into());
                        }
                    };
                    if selected { root.queue_selected = Some(item.id.clone()); }
                }
                Err(error) => {
                    root.remove_pending_prompt(&key, pending);
                    match draft {
                        Some(draft) => root.recover_failed_send(key, draft, error.clone()),
                        None => { root.thread_failed(Some(key), error.clone())?; }
                    }
                    return Err(error);
                }
            }
            if selected && open_new && root.composer.draft.is_empty() && root.composer.attachments.is_empty() {
                root.open_new_thread()?;
            }
            if selected && preserve_composer {
                root.fill.announce(hisyocode_core::desktop::announce::sent());
            }
            Ok(())
        };
        if self.desktop_services {
            self.local_jobs.push(("composer.steer", Box::new(move || {
                let result = match supervisor.steer_prompt(&thread, &parts) {
                    Ok(()) => Ok(true),
                    Err(hisyocode_core::agent::AgentError::Unsupported { op }) if op == "steer" => Ok(false),
                    Err(error) => Err(error.to_string()),
                };
                Ok(Box::new(move |root| {
                    complete(root, result).or_else(|error| root.thread_failed(Some(error_key), error))
                }))
            })));
            self.wake_send_jobs(Self::drive_local_jobs);
            Ok(())
        } else {
            let result = match supervisor.steer_prompt(&thread, &parts) {
                Ok(()) => Ok(true),
                Err(hisyocode_core::agent::AgentError::Unsupported { op }) if op == "steer" => Ok(false),
                Err(error) => Err(error.to_string()),
            };
            complete(self, result)
        }
    }

    fn spawn_composer_send(
        &self,
        key: &ThreadKey,
        target: LocalSendTarget,
        text: String,
        images: Vec<std::path::PathBuf>,
        mut options: TurnOptions,
        cutoff: Option<u64>,
        send_id: Option<String>,
    ) -> Result<refresh::ThreadJob<(AcceptedPrompt, Option<String>)>, String> {
        let client = self.live.client();
        options.send_id = send_id;
        let send_key = key.clone();
        refresh::ThreadJob::spawn_notifying("supervisor.send", self.refresh.agent_job_wakeup(), move || {
            let started = Instant::now();
            let result = target.send(client.as_ref(), &text, &images, options, cutoff, "composer_send", false);
            let accepted_at = Instant::now();
            hisyocode_core::dlog::kv("operation.done", &[
                ("span", "supervisor.send"), ("ms", &(accepted_at - started).as_millis().to_string()),
                ("thread", &send_key.0), ("result", if result.is_ok() { "sent" } else { "failed" }),
            ]);
            result.map(|(_, compact_error)| (AcceptedPrompt { text, at: accepted_at }, compact_error))
        })
    }

    pub(in crate::root) fn schedule_local_send(
        &mut self, text: String, images: Vec<std::path::PathBuf>, open_new: bool,
        diff_prompt: Option<DiffPromptBatch>, preserve_composer: bool,
    ) -> Result<(), String> {
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        let key = self.selected_key().ok_or("未選択")?;
        let target = self.local_send_target(&text, false)?;
        let mut options = self.composer_turn_options();
        let draft = if diff_prompt.is_none() && !preserve_composer {
            let draft = PromptStash {
                draft: self.composer.draft.clone(),
                attachments: self.composer.attachments.clone(),
            };
            self.composer.take_sent()?;
            Some(draft)
        } else {
            None
        };
        let pending = self.show_pending_prompt(&key, &text, &images, false);
        if self.thread_send_pending(&key) {
            self.queued_local_sends.entry(key).or_default().push_back(QueuedLocalSend {
                text, images, open_new, diff_prompt, draft, pending, options, resend: false,
            });
            return Ok(());
        }
        let session = self.list.selected_session().map(|session| self.active_switch_session(session));
        let mut cutoff = self.cache_compact_cutoff(session, &text);
        if cutoff.is_some() && draft.is_some() && self.composer.send_mode == "now"
            && session.is_some_and(|session| session_list::runtime_name(&session.agent) == "agy")
        {
            hisyocode_core::dlog::kv("agent.cache_compact.skip", &[
                ("thread", &key.0), ("reason", "send_now"),
            ]);
            cutoff = None;
        }
        let send_id = self.track_pending_send(&key, pending);
        options.send_id = send_id.clone();
        let job = match self.spawn_composer_send(&key, target, text, images, options, cutoff, send_id) {
            Ok(job) => job,
            Err(error) => {
                self.remove_pending_prompt(&key, pending);
                if let Some(draft) = draft { self.restore_sent_draft(draft); }
                return Err(error);
            }
        };
        self.sending_threads.insert(key, ComposerSend { job, draft, pending, open_new, diff_prompt });
        Ok(())
    }

    /// Send again the prompts a provider had not taken in before it was stopped. Each keeps its bubble.
    pub(in crate::root) fn resend_undelivered(&mut self, key: &ThreadKey, prompts: Vec<hisyocode_core::agent::SentPrompt>) {
        if prompts.is_empty() {
            return;
        }
        // A limit fallback names the running segment. Bubbles and drafts belong to the shown thread.
        let key = &self.provider_switch.store.resolve_anchor(key);
        hisyocode_core::dlog::kv("composer.resend", &[("thread", &key.0), ("count", &prompts.len().to_string())]);
        let mut resends = VecDeque::new();
        for prompt in prompts {
            let pending = self.bubble_for_resend(key, &prompt);
            // A command such as "/compact" came from a menu. It is not a draft to give back.
            let draft = parse_slash(&prompt.text).is_none().then(|| PromptStash {
                draft: prompt.shown_text(),
                attachments: prompt.images.iter().filter_map(|path| crate::composer::Attachment::read(path, true).ok()).collect(),
            });
            resends.push_back(QueuedLocalSend {
                text: prompt.text, images: prompt.images, open_new: false, diff_prompt: None,
                draft, pending, options: self.thread_turn_options(key), resend: true,
            });
        }
        // They were sent before anything that is still waiting here.
        let waiting = self.queued_local_sends.entry(key.clone()).or_default();
        resends.append(waiting);
        *waiting = resends;
        self.start_next_queued_local_send(key);
    }

    pub(crate) fn start_next_queued_local_send(&mut self, key: &ThreadKey) {
        while !self.sending_threads.contains_key(key) && !self.refresh.queue_sending.contains_key(key) {
            let Some(mut queued) = self.queued_local_sends.get_mut(key).and_then(VecDeque::pop_front) else {
                self.queued_local_sends.remove(key);
                return;
            };
            if self.queued_local_sends.get(key).is_some_and(VecDeque::is_empty) {
                self.queued_local_sends.remove(key);
            }
            let target = if self.project_git.switching {
                Err("ブランチを切り替え中".into())
            } else {
                // A command handed back also resumes the thread that the switch stopped.
                self.local_send_target_for(key, &queued.text, queued.resend)
            };
            let session = self.list.index_of(key)
                .map(|index| self.active_switch_session(&self.list.sessions[index]));
            let cutoff = self.cache_compact_cutoff(session, &queued.text);
            let send_id = self.track_pending_send(key, queued.pending);
            queued.options.send_id = send_id.clone();
            let job = target.and_then(|target| {
                self.spawn_composer_send(
                    key, target, queued.text, queued.images, queued.options, cutoff, send_id,
                )
            });
            match job {
                Ok(job) => {
                    self.sending_threads.insert(key.clone(), ComposerSend {
                        job, draft: queued.draft, pending: queued.pending,
                        open_new: queued.open_new, diff_prompt: queued.diff_prompt,
                    });
                    return;
                }
                Err(error) => {
                    self.remove_pending_prompt(key, queued.pending);
                    if let Some(draft) = queued.draft {
                        self.recover_failed_send(key.clone(), draft, error);
                    } else if let Some(batch) = queued.diff_prompt {
                        batch.log_result("failed");
                        if let Err(error) = self.thread_failed(Some(key.clone()), error) {
                            self.last_error = Some(error);
                        }
                    } else if let Err(error) = self.thread_failed(Some(key.clone()), error) {
                        self.last_error = Some(error);
                    }
                }
            }
        }
    }

    pub(in crate::root) fn finish_composer_send(
        &mut self, key: ThreadKey, send: ComposerSend, result: Result<(AcceptedPrompt, Option<String>), String>,
    ) {
        let selected = self.displayed_key().as_ref() == Some(&key);
        let (accepted, compact_error) = match result {
            Ok(accepted) => accepted,
            Err(error) => {
                self.remove_pending_prompt(&key, send.pending);
                if let Some(draft) = send.draft {
                    self.recover_failed_send(key, draft, error);
                } else if let Some(batch) = send.diff_prompt {
                    batch.log_result("failed");
                    if let Err(error) = self.thread_failed(Some(key), error) {
                        self.last_error = Some(error);
                    }
                } else if let Err(error) = self.thread_failed(Some(key), error) {
                    self.last_error = Some(error);
                }
                return;
            }
        };
        let switched = self.finish_provider_switch(&key);
        // 送れたので、このスレッドの前の失敗は消す。
        self.thread_errors.remove(&key);
        self.recent_sent_prompts.insert(key, accepted);
        if let Some(batch) = send.diff_prompt {
            if let Err(error) = self.complete_diff_prompt_send(batch) {
                self.last_error = Some(error);
            }
            return;
        }
        if let Some(error) = compact_error.filter(|_| selected) {
            self.fill.note(error);
        }
        if selected && send.open_new && !switched && self.composer.draft.is_empty() && self.composer.attachments.is_empty() {
            if let Err(error) = self.open_new_thread() {
                self.fill.announce_error(&error);
                self.last_error = Some(error);
                return;
            }
        }
        if selected {
            self.fill.announce(hisyocode_core::desktop::announce::sent());
        }
    }

    pub(in crate::root) fn send_local_prompt(
        &mut self, text: &str, images: &[std::path::PathBuf], reason: &str, reveal: bool,
        scheduled: Option<&hisyocode_core::queue::ScheduledPrompt>,
    ) -> Result<(), String> {
        let _span = ui_diagnostics::span("supervisor.send");
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        let mut options = self.composer_turn_options();
        let mut target = self.local_send_target(text, scheduled.is_some())?;
        if let Some(scheduled) = scheduled {
            options = TurnOptions::default();
            let provider = match &target {
                LocalSendTarget::SwitchProvider { pending, .. } => ProviderId(pending.provider.clone()),
                LocalSendTarget::Active { thread, .. } => self.live.supervisor_handle().ok_or("送り先の会話を開けませんでした")?
                    .start_meta(thread).map(|(provider, _, _)| provider).ok_or("送り先の会話を開けませんでした")?,
                LocalSendTarget::Saved { session, .. } => ProviderId(session_list::runtime_name(&session.agent).to_owned()),
            };
            let (model, permission) = schedule_ui::schedule_options(scheduled.provider.as_ref(), &provider, scheduled.model.clone(), scheduled.permission.clone());
            options.model = model;
            if let LocalSendTarget::SwitchProvider { params, .. } = &mut target {
                params.model = options.model.clone().or_else(|| params.model.clone());
                params.permission_mode = permission;
            } else if let LocalSendTarget::Saved { permission: saved, .. } = &mut target {
                *saved = permission;
            } else if let LocalSendTarget::Active { thread, .. } = &target {
                let (_, params, _) = self.live.supervisor_handle().ok_or("送り先の会話を開けませんでした")?
                    .start_meta(thread).ok_or("送り先の会話を開けませんでした")?;
                if params.permission_mode != permission || hisyocode_core::providers::mode_filter::declared_for(provider.as_str()).is_some() {
                    options.permission_mode = Some(permission);
                }
            }
        }
        let session = self.list.selected_session().map(|session| self.active_switch_session(session));
        let cutoff = if self.is_selected_busy() { None } else { self.cache_compact_cutoff(session, text) };
        let key = self.selected_key();
        let pending = key.as_ref().and_then(|key| self.show_pending_prompt(key, text, images, reveal));
        options.send_id = key.as_ref().and_then(|key| self.track_pending_send(key, pending));
        let (thread, compact_error) = target.send(self.live.client().as_ref(), text, images, options, cutoff, reason, scheduled.is_some())
            .inspect_err(|_| {
                if let Some(key) = key.as_ref() {
                    self.remove_pending_prompt(key, pending);
                }
            })?;
        if let Some(error) = compact_error {
            self.fill.note(error);
        }
        if let Some(key) = key {
            self.finish_provider_switch(&key);
            self.thread_errors.remove(&key);
            self.recent_sent_prompts.insert(key, AcceptedPrompt { text: text.into(), at: Instant::now() });
        }
        self.live.refresh();
        self.live.selected_thread = self.live.threads.iter().position(|info| info.thread_id == thread);
        Ok(())
    }
}

impl RootView {
    pub(crate) fn restore_composer_stash(&mut self, index: usize) -> Result<(), String> {
        if self.composer_secret() {
            self.composer_menu = None;
            return Err("秘密の入力中は退避を使えません".into());
        }
        self.composer.restore_stash_at(index)?;
        self.reset_composer_input();
        self.persist_thread_drafts();
        self.focus_composer();
        Ok(())
    }

    pub(crate) fn remove_composer_stash(&mut self, index: usize) {
        if self.composer_secret() {
            self.composer_menu = None;
            return;
        }
        if self.composer.remove_stash_at(index) {
            self.persist_thread_drafts();
            if self.composer.prompt_stashes().is_empty() {
                self.focus_composer();
            }
        }
    }
}
