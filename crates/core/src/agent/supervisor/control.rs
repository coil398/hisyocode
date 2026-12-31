use super::*;

impl Supervisor {
    fn control_writer_lease(
        &self, thread_id: &ThreadId,
    ) -> Result<Option<Arc<super::super::session_lease::ThreadWriterLease>>, AgentError> {
        let (home, generation, seq, native_id, provider, location, exited, active) = {
            let guard = self.lock();
            let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            (guard.history_home.clone(), session.generation, session.seq,
                session.native_session_id.clone(), session.provider.clone(), session.location.clone(),
                session.status.is_exited(), session.writer_lease.upgrade())
        };
        let Some(home) = home else { return Ok(None) };
        if let Some(active) = active {
            if exited && native_id.as_deref().is_some_and(|id| {
                super::super::session_lease::SessionLease::active_at(&home, &provider.0, &location, id)
            }) {
                return Err(AgentError::Rejected { message: crate::agent::HISTORY_IN_USE.into() });
            }
            return Ok(Some(active));
        }

        let lease = Arc::new(super::super::session_lease::ThreadWriterLease::acquire(&home, &thread_id.0)?);
        let tail = super::super::session_lease::changed_thread_tail(&home, &thread_id.0, seq, native_id.as_deref())?;
        let current_native = {
            let mut guard = self.lock();
            let session = guard.sessions.iter_mut().find(|session| &session.thread_id == thread_id)
                .filter(|session| session.generation == generation)
                .ok_or_else(|| AgentError::Rejected { message: crate::agent::HISTORY_IN_USE.into() })?;
            if let Some(tail) = tail {
                session.seq = session.seq.max(tail.seq);
                if let Some(native_id) = tail.native_session_id {
                    session.native_session_id = Some(native_id);
                }
            }
            session.native_session_id.clone()
        };
        if exited && current_native.as_deref().is_some_and(|id| {
            super::super::session_lease::SessionLease::active_at(&home, &provider.0, &location, id)
        }) {
            return Err(AgentError::Rejected { message: crate::agent::HISTORY_IN_USE.into() });
        }
        Ok(Some(lease))
    }

    pub fn send(&self, thread_id: &ThreadId, text: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Send { thread: thread_id.clone(), text: text.into() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        let delivery = self.project_delivery(thread_id, &provider, text);
        live.send(delivery.as_ref().and_then(|delivery| delivery.prompt.as_deref()).unwrap_or(text))?;
        if let Some(delivery) = delivery {
            delivery.commit();
        }
        self.record_prompt_title(thread_id, text);
        Ok(())
    }

    pub fn send_prompt(
        &self,
        thread_id: &ThreadId,
        parts: &[crate::agent::prompt::PromptPart],
    ) -> Result<(), AgentError> {
        self.send_prompt_with_options(thread_id, parts, &super::super::TurnOptions::default())
    }

    pub fn send_prompt_with_options(
        &self,
        thread_id: &ThreadId,
        parts: &[super::super::PromptPart],
        options: &super::super::TurnOptions,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SendPrompt { thread: thread_id.clone(), parts: parts.to_vec(), options: options.clone() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        if let Some(mode) = &options.permission_mode {
            Self::check_permission_provider(&provider, mode)?;
        }
        let delivery = parts.iter().enumerate().find_map(|(index, part)| match part {
            super::super::PromptPart::Text(text) => Some((index, text)),
            _ => None,
        }).and_then(|(index, text)| self.project_delivery(thread_id, &provider, text).map(|delivery| (index, delivery)));
        let send = || {
            if let Some((index, Some(prompt))) = delivery.as_ref().map(|(index, delivery)| (*index, delivery.prompt.as_ref())) {
                let mut wrapped = parts.to_vec();
                wrapped[index] = super::super::PromptPart::Text(prompt.clone());
                live.send_prompt_with_options(&wrapped, options)
            } else {
                live.send_prompt_with_options(parts, options)
            }
        };
        if live.publishes_prompt_attachments() {
            send()?;
        } else {
            self.send_recording_images(thread_id, &provider, parts, send)?;
        }
        if let Some((_, delivery)) = delivery {
            delivery.commit();
        }
        if let Some(text) = parts.iter().find_map(|part| match part {
            super::super::prompt::PromptPart::Text(text) if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        }) {
            self.record_prompt_title(thread_id, text);
        }
        Ok(())
    }

    /// Record the images next to the message. When the provider reports the message before the send
    /// returns, the pump records them, so the end of the turn cannot come between the two.
    fn send_recording_images(&self, thread_id: &ThreadId, provider: &ProviderId, parts: &[super::super::PromptPart],
        send: impl FnOnce() -> Result<(), AgentError>,
    ) -> Result<(), AgentError> {
        let images: Vec<_> = parts.iter().filter_map(|part| match part {
            super::super::PromptPart::LocalImage { path } => Some(path.clone()),
            _ => None,
        }).collect();
        if images.is_empty() {
            return send();
        }
        let text = parts.iter().find_map(|part| match part {
            super::super::PromptPart::Text(text) => Some(text.as_str()),
            _ => None,
        }).unwrap_or_default();
        let inner = &self.local().inner;
        if let Some(session) = lock_of(inner).sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
            session.sending_images.push((sending_key(text), images));
        }
        let result = send();
        let left = take_sending_images(inner, thread_id, text);
        result?;
        for path in left {
            deliver(inner, thread_id, provider, AgentEvent::Attachment { path });
        }
        Ok(())
    }

    fn project_delivery(&self, thread: &ThreadId, provider: &ProviderId, text: &str) -> Option<ProjectDelivery> {
        if text.starts_with('/') {
            return None;
        }
        let home = {
            let guard = self.lock();
            if find(&guard.sessions, thread)?.params.side_session {
                return None;
            }
            guard.history_home.clone()?
        };
        let key = ThreadKey::for_runtime(provider.as_str(), &thread.0);
        let member = project_result("agent_projects.send", agent_projects::members(&home))?.remove(&key)?;
        let project = match member.project {
            Some(id) => project_result("agent_projects.send", agent_projects::load(&home, &id))?,
            None => None,
        };
        let (body, delivered) = match project {
            Some(project) => {
                let memory = project_result("agent_projects.memory", memory::load(&home, &project.id))?;
                let delivered = Delivered::current(&project, &memory, member.coordinator);
                let body = match member.delivered {
                    Some(previous) if previous == delivered => return None,
                    Some(previous) if (&previous.project, previous.revision, previous.guide)
                        == (&delivered.project, delivered.revision, delivered.guide) => {
                        memory::updates(&memory, previous.memory, &key)
                    }
                    _ => Some(format!(
                        "プロジェクトの指示が変わりました。以下が最新です。\n\n{}",
                        agent_projects::instructions_for(&project, &memory, member.coordinator),
                    )),
                };
                (body, Some(delivered))
            }
            None if member.delivered.is_none() => return None,
            None => (Some("このプロジェクトから外れました。以前のプロジェクトの指示には従わなくてかまいません。".into()), None),
        };
        let prompt = body.map(|body| agent_projects::wrap_prompt(&body, text));
        Some(ProjectDelivery { home, key, prompt, delivered })
    }

    pub fn send_prompt_resuming_delegated(
        &self,
        thread: &ThreadId,
        parts: &[super::super::PromptPart],
        options: &super::super::TurnOptions,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SendPromptResumingDelegated { thread: thread.clone(), parts: parts.to_vec(), options: options.clone() });
        match self.send_prompt_with_options(thread, parts, options) {
            Err(AgentError::NotRunning) => {}
            result => return result,
        }
        if !find(&self.lock().sessions, thread).is_some_and(|session| session.delegated) {
            return Err(AgentError::NotRunning);
        }

        // The adapter can stop accepting prompts before the pump applies Exited.
        let (send, receive) = mpsc::channel();
        let watched = thread.clone();
        let subscription = self.subscribe(Arc::new(move |event| {
            if event.thread_id == watched && matches!(event.event, AgentEvent::Exited { .. }) {
                let _ = send.send(());
            }
        }));
        let exited = self.status(thread).is_some_and(SessionStatus::is_exited)
            || receive.recv_timeout(Duration::from_secs(5)).is_ok();
        self.unsubscribe(subscription);
        if !exited {
            return Err(AgentError::NotRunning);
        }
        self.resume_delegated(thread, options)?;
        self.send_prompt_with_options(thread, parts, options)
    }

    fn record_prompt_title(&self, thread_id: &ThreadId, text: &str) {
        let Some(title) = crate::session::titles::from_prompt(text) else { return };
        let mut guard = self.lock();
        if let Some(session) = guard.sessions.iter_mut().find(|session| {
            &session.thread_id == thread_id
                && session.prompt_title.is_none()
                && session.params.resume_native_id.is_none()
                && session.params.fork_from_native_id.is_none()
        }) {
            session.prompt_title = Some(title);
        }
    }

    pub fn retry_approval_review(
        &self, thread_id: &ThreadId, review: &crate::session::ApprovalReview,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::RetryApprovalReview { thread: thread_id.clone(), review: review.clone() });
        self.running(thread_id)?.retry_approval_review(review)
    }

    pub fn set_goal(&self, thread_id: &ThreadId, objective: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SetGoal { thread: thread_id.clone(), objective: objective.into() });
        self.running(thread_id)?.set_goal(objective)
    }

    pub fn pause_goal(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::PauseGoal { thread: thread_id.clone() });
        self.running(thread_id)?.pause_goal()
    }

    pub fn resume_goal(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::ResumeGoal { thread: thread_id.clone() });
        self.running(thread_id)?.resume_goal()
    }

    pub fn clear_goal(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::ClearGoal { thread: thread_id.clone() });
        self.running(thread_id)?.clear_goal()
    }

    pub fn mcp_status(&self, thread: &ThreadId) -> Result<Vec<super::super::McpServerStatus>, AgentError> {
        resident_call!(self, SupervisorCall::McpStatus { thread: thread.clone() });
        self.running(thread)?.mcp_status()
    }

    pub fn reconnect_mcp(&self, thread: &ThreadId, name: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::ReconnectMcp { thread: thread.clone(), name: name.into() });
        self.running(thread)?.reconnect_mcp(name)
    }

    pub fn authenticate_mcp(&self, thread: &ThreadId, name: &str) -> Result<Option<String>, AgentError> {
        resident_call!(self, SupervisorCall::AuthenticateMcp { thread: thread.clone(), name: name.into() });
        self.running(thread)?.authenticate_mcp(name)
    }

    pub fn compact(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Compact { thread: thread_id.clone() });
        self.running(thread_id)?.compact()
    }

    pub fn compact_automatically(
        &self, thread_id: &ThreadId, used_percent: f64, threshold_percent: u8,
    ) -> Result<bool, AgentError> {
        resident_call!(self, SupervisorCall::CompactAutomatically { thread: thread_id.clone(), used_percent, threshold_percent });
        let (provider, live) = {
            let guard = self.lock();
            let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            if session.status != SessionStatus::Idle {
                return Ok(false);
            }
            (session.provider.clone(), Arc::clone(&session.live))
        };
        live.compact()?;
        deliver(&self.local().inner, thread_id, &provider, AgentEvent::AutoCompactionStarted {
            used_percent, threshold_percent,
        });
        Ok(true)
    }

    /// Returns the event cursor when compaction started. Start errors appear in the transcript.
    pub fn compact_after_cache_expiry(
        &self, thread_id: &ThreadId, idle_cutoff_ms: u64,
    ) -> Result<Option<u64>, AgentError> {
        resident_call!(self, SupervisorCall::CompactAfterCacheExpiry { thread: thread_id.clone(), idle_cutoff_ms });
        let (live, provider, seq) = {
            let mut guard = self.lock();
            let session = guard.sessions.iter_mut().find(|session| &session.thread_id == thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            // The UI can still be showing the old turn when the queue releases the next prompt.
            if session.status != SessionStatus::Idle || session.ring.iter().rev()
                .take_while(|event| event.at_ms >= idle_cutoff_ms)
                .any(|event| matches!(event.event, AgentEvent::TurnCompleted { .. }))
            {
                return Ok(None);
            }
            session.status = SessionStatus::Running;
            (Arc::clone(&session.live), session.provider.clone(), session.seq)
        };
        deliver(&self.local().inner, thread_id, &provider, AgentEvent::CacheCompactionStarted);
        if let Err(error) = live.compact() {
            deliver(&self.local().inner, thread_id, &provider, AgentEvent::Error {
                message: format!("圧縮できませんでした（{error}）"),
                fatal: false,
            });
            deliver(&self.local().inner, thread_id, &provider, AgentEvent::Status {
                status: super::super::RunStatus::Idle,
            });
            return Ok(None);
        }
        Ok(Some(seq))
    }

    pub fn revert(&self, thread_id: &ThreadId, before_turn_id: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Revert { thread: thread_id.clone(), before_turn_id: before_turn_id.into() });
        let (provider, mut params, title, old_live, mcp_caller, home) = {
            let guard = self.lock();
            if guard.closed {
                return Err(AgentError::NotRunning);
            }
            let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            if !matches!(session.status, SessionStatus::Idle | SessionStatus::Exited { .. }) {
                return Err(AgentError::Rejected { message: "応答が終わってから巻き戻してください".into() });
            }
            (session.provider.clone(), session.params.clone(), session.prompt_title.clone(),
                Arc::clone(&session.live), session.mcp_caller.clone(), guard.history_home.clone())
        };
        let writer_lease = self.control_writer_lease(thread_id)?;
        let native_id = self.lock().sessions.iter().find(|session| &session.thread_id == thread_id)
            .and_then(|session| session.native_session_id.clone());
        if native_id.is_some() { params.resume_native_id = native_id.clone(); }
        let started = std::time::Instant::now();
        if provider.0 == "claude" {
            let native_id = native_id.ok_or_else(|| AgentError::Rejected { message: "会話 ID がありません".into() })?;
            let (tx, rx) = mpsc::channel();
            let title = title.or_else(|| crate::event_replay::replay(&crate::sys::home_dir(), &thread_id.0).ok()?.title);
            params.project = None;
            let project = home.as_deref().and_then(|home| {
                prepare_replacement_project(home, &mut params, &provider, thread_id, true)
            });
            let (live, fresh) = crate::mcp_selection::with_mcp_caller(&mcp_caller, ||
                super::super::claude::rewind_claude(params, &native_id, title.as_deref().unwrap_or("無題"), tx)
            )?;
            let native_session_id = live.native_session_id();
            old_live.stop()?;
            let old_pump = self.lock().sessions.iter_mut()
                .find(|session| &session.thread_id == thread_id).and_then(|session| session.pump.take());
            if let Some(pump) = old_pump {
                let _ = pump.join();
            }
            {
                let mut guard = self.lock();
                if guard.closed {
                    drop(guard);
                    let _ = live.stop();
                    return Err(AgentError::NotRunning);
                }
                let session = guard.sessions.iter_mut().find(|session| &session.thread_id == thread_id)
                    .ok_or_else(|| AgentError::NotFound { what: thread_id.0.clone() })?;
                session.live = Arc::from(live);
                session.writer_lease = writer_lease.as_ref().map(Arc::downgrade).unwrap_or_default();
                session.available_commands = None;
                session.status = SessionStatus::Idle;
                session.pending.clear();
            }
            if let Some((home, key, delivered)) = project.filter(|_| fresh) {
                save_delivery(home, &key, delivered);
            }
            if let Some(title) = title {
                deliver(&self.local().inner, thread_id, &provider, AgentEvent::Title { title });
            }
            deliver(&self.local().inner, thread_id, &provider, AgentEvent::TurnReverted {
                before_turn_id: before_turn_id.into(), native_session_id,
            });
            let mut guard = self.lock();
            if let Some(session) = guard.sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
                let inner = Arc::clone(&self.local().inner);
                let id = thread_id.clone();
                let provider = provider.clone();
                session.pump = Some(std::thread::spawn(move || pump(inner, id, provider, rx, writer_lease)));
            }
        } else {
            old_live.revert(before_turn_id)?;
            deliver(&self.local().inner, thread_id, &provider, AgentEvent::TurnReverted {
                before_turn_id: before_turn_id.into(), native_session_id: None,
            });
        }
        crate::dlog::kv("agent.revert", &[
            ("thread", &thread_id.0), ("provider", &provider.0),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        Ok(())
    }

    pub fn set_name(&self, thread_id: &ThreadId, name: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SetName { thread: thread_id.clone(), name: name.into() });
        if name.trim().is_empty() {
            return Err(AgentError::Rejected { message: "タイトルを入力してください".into() });
        }
        let (provider, live, exited_pump) = {
            let mut guard = self.lock();
            let index = guard.sessions.iter().position(|session| &session.thread_id == thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            let session = &guard.sessions[index];
            let provider = session.provider.clone();
            let exited = session.status.is_exited();
            let live = (!exited).then(|| Arc::clone(&session.live));
            let exited_pump = if exited { guard.sessions[index].pump.take() } else { None };
            (provider, live, exited_pump)
        };
        if let Some(pump) = exited_pump { let _ = pump.join(); }
        let _writer_lease = self.control_writer_lease(thread_id)?;
        let local = match live.map(|live| live.set_name(name)) {
            Some(Ok(())) => None,
            None | Some(Err(AgentError::Unsupported { .. } | AgentError::NotRunning)) => Some(name.to_owned()),
            Some(Err(error)) => return Err(error),
        };
        if let Some(session) = self.lock().sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
            session.local_title = local;
        }
        // Publish through the history subscriber so both replay and remote clients see the title.
        deliver(&self.local().inner, thread_id, &provider, AgentEvent::Title { title: name.to_owned() });
        Ok(())
    }

    pub fn set_permission_mode(&self, thread_id: &ThreadId, mode: &PermissionMode) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SetPermissionMode { thread: thread_id.clone(), mode: mode.clone() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        Self::check_permission_provider(&provider, mode)?;
        live.set_permission_mode(mode)?;
        if let Some(session) = self.lock().sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
            session.params.permission_mode = mode.clone();
        }
        Ok(())
    }

    /// Stop the idle process, then copy the conversation. The CLI has finished writing its record
    /// once it exits, so a slow history save does not hold up the switch: the next start joins it.
    /// With `resend`, returns the prompts the provider had not taken in, for the caller to send again.
    pub fn switch_account(
        &self, base: &Path, thread_id: &ThreadId, conversation: Conversation<'_>,
        current: Option<&str>, profile: Option<String>, resend: bool,
    ) -> Result<Option<Vec<SentPrompt>>, AgentError> {
        resident_call!(self, SupervisorCall::SwitchAccount { resend, base: base.into(), thread: thread_id.clone(), provider: conversation.provider.into(), location: conversation.location.clone(), cwd: conversation.cwd.into(), native_id: conversation.native_id.into(), current: current.map(str::to_owned), profile });
        let live = {
            let guard = self.lock();
            find(&guard.sessions, thread_id).map(|session| (session.provider.clone(), Arc::clone(&session.live)))
        };
        if let Some((_, live)) = &live {
            let stop = crate::dlog::slow("account.switch.stop");
            if resend { live.stop_keeping_undelivered()?; } else { live.stop()?; }
            drop(stop);
            let pump = self.lock().sessions.iter_mut()
                .find(|session| &session.thread_id == thread_id).and_then(|session| session.pump.take());
            if let Some(pump) = pump {
                let _drain = crate::dlog::slow("account.switch.drain");
                let deadline = Instant::now() + Duration::from_secs(1);
                while !pump.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if pump.is_finished() {
                    let _ = pump.join();
                } else if let Some(session) = self.lock().sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
                    session.pump = Some(pump);
                }
            }
        }
        let undelivered = live.as_ref().filter(|_| resend).map(|(_, live)| live.take_undelivered()).unwrap_or_default();
        if let Err(error) = self.move_account(base, thread_id, &conversation, current, profile) {
            if let Some((provider, _)) = &live {
                for (index, prompt) in undelivered.iter().enumerate() {
                    let turn = format!("undelivered-{}-{index}", now_ms());
                    for event in prompt.failed_turn(&turn, "アカウントを切り替えられず、このメッセージは届いていません。もう一度送ってください。") {
                        deliver(&self.local().inner, thread_id, provider, event);
                    }
                }
            }
            return Err(error);
        }
        // An app from before `resend` reads a plain success.
        Ok((!undelivered.is_empty()).then_some(undelivered))
    }

    fn move_account(
        &self, base: &Path, thread_id: &ThreadId, conversation: &Conversation<'_>,
        current: Option<&str>, profile: Option<String>,
    ) -> Result<(), AgentError> {
        account_transfer::copy_conversation(
            &crate::sys::home_dir(), conversation, current, profile.as_deref(),
        ).map_err(|message| AgentError::Io { message })?;
        let mut meta = event_replay::load_meta(base, &thread_id.0)
            .ok_or_else(|| AgentError::Io { message: "会話の履歴を読めません".into() })?;
        let previous = std::mem::replace(&mut meta.account_profile, profile.clone());
        let remember = |profile: &Option<String>| {
            if let Some(session) = self.lock().sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
                session.params.account_profile.clone_from(profile);
            }
        };
        // Events still being saved copy the account from the session, so change it before the record.
        remember(&profile);
        event_replay::save_meta(base, &meta).map_err(|message| {
            remember(&previous);
            AgentError::Io { message }
        })?;
        Ok(())
    }

    /// Read the current caller binding and permission together from the execution owner.
    pub fn thread_for_mcp_caller(&self, key: &str) -> Result<Option<(ThreadId, PermissionMode)>, AgentError> {
        resident_call!(self, SupervisorCall::ThreadForMcpCaller { key: key.into() });
        Ok(self.lock().sessions.iter().find(|session| session.mcp_caller == key)
            .map(|session| (session.thread_id.clone(), session.params.permission_mode.clone())))
    }

    pub fn mcp_caller(&self, thread: &ThreadId) -> Option<String> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(thread).map(|entry| entry.mcp_caller.clone());
        }
        self.lock().sessions.iter().find(|session| &session.thread_id == thread)
            .map(|session| session.mcp_caller.clone())
    }

    pub fn start_meta(&self, thread_id: &ThreadId) -> Option<(ProviderId, StartParams, Option<String>)> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(thread_id).map(rpc::DisplayThread::start_meta);
        }
        let guard = self.lock();
        guard.sessions.iter().find(|session| &session.thread_id == thread_id).map(|session| {
            (
                session.provider.clone(),
                session.params.clone(),
                session.native_session_id.clone(),
            )
        })
    }

    pub fn answer_input(
        &self,
        thread_id: &ThreadId,
        approval_id: &str,
        answers: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::AnswerInput { thread: thread_id.clone(), approval_id: approval_id.into(), answers: answers.clone() });
        self.running(thread_id)?.answer_input(approval_id, answers)
    }

    /// 同じスレッドで新しいプロバイダセッションを始める。ログファイルは消さない。
    pub fn clear(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Clear { thread: thread_id.clone() });
        let (provider, mut params, old_live, mcp_caller, home) = {
            let guard = self.lock();
            if guard.closed {
                return Err(AgentError::Rejected {
                    message: "shutdown".to_string(),
                });
            }
            let session = guard
                .sessions
                .iter()
                .find(|session| &session.thread_id == thread_id)
                .ok_or_else(|| AgentError::NotFound {
                    what: thread_id.0.clone(),
                })?;
            let provider = session.provider.clone();
            let mut params = session.params.clone();
            params.project = None;
            params.initial_prompt = None;
            params.resume_native_id = None;
            params.fork_from_native_id = None;
            let old_live = Arc::clone(&session.live);
            (provider, params, old_live, session.mcp_caller.clone(), guard.history_home.clone())
        };
        let writer_lease = self.control_writer_lease(thread_id)?;
        old_live.stop()?;
        let old_pump = self.lock().sessions.iter_mut()
            .find(|session| &session.thread_id == thread_id).and_then(|session| session.pump.take());
        if let Some(handle) = old_pump {
            let _ = handle.join();
        }
        let previous = self.lock().sessions.iter().find(|session| &session.thread_id == thread_id)
            .and_then(|session| session.native_session_id.clone());
        let previous_lease = previous.as_deref().map(|id| super::super::session_lease::SessionLease::acquire_previous(
            home.as_deref(), &provider.0, &params.location, id,
        )).transpose()?;
        let _previous = previous_lease;
        let reg = self.local()
            .registered
            .iter()
            .find(|reg| reg.id == provider)
            .ok_or_else(|| AgentError::NotFound {
                what: provider.0.clone(),
            })?;
        let project = home.as_deref().and_then(|home| {
            prepare_replacement_project(home, &mut params, &provider, thread_id, reg.adapter.native_instructions())
        });
        let (tx, rx) = mpsc::channel();
        let location = params.location.clone();
        let stored = params.clone();
        let started = crate::mcp_selection::with_mcp_caller(&mcp_caller, || reg.adapter.start(params, tx));
        let live: Arc<dyn Live> = Arc::from(started.map_err(|error| error.for_launch(&reg.id, &stored))?);
        {
            let mut guard = self.lock();
            if guard.closed {
                drop(guard);
                let _ = live.stop();
                return Err(AgentError::Rejected {
                    message: "shutdown".to_string(),
                });
            }
            let Some(session) = guard
                .sessions
                .iter_mut()
                .find(|session| &session.thread_id == thread_id)
            else {
                drop(guard);
                let _ = live.stop();
                return Err(AgentError::NotFound {
                    what: thread_id.0.clone(),
                });
            };
            session.live = live;
            session.writer_lease = writer_lease.as_ref().map(Arc::downgrade).unwrap_or_default();
            session.available_commands = None;
            session.params = stored;
            session.native_session_id = None;
            session.status = SessionStatus::Idle;
            session.pending.clear();
            session.started_at_ms = now_ms();
            session.location = location;
            session.cleared_after = session.seq;
            session.ring.clear();
        }
        if let Some((home, key, delivered)) = project {
            save_delivery(home, &key, delivered);
        }
        let mut guard = self.lock();
        if let Some(session) = guard.sessions.iter_mut().find(|session| &session.thread_id == thread_id) {
            let inner = Arc::clone(&self.local().inner);
            let pump_id = thread_id.clone();
            session.pump = Some(std::thread::spawn(move || pump(inner, pump_id, provider, rx, writer_lease)));
        }
        Ok(())
    }

    /// Decide how a queued prompt may advance using the current execution state.
    pub fn act_on_queued_turn(
        &self, thread: &ThreadId, action: QueuedTurnAction, parts: &[super::super::PromptPart],
    ) -> Result<QueuedTurnOutcome, AgentError> {
        resident_call!(self, SupervisorCall::ActOnQueuedTurn { thread: thread.clone(), action, parts: parts.to_vec() });
        use QueuedTurnOutcome as Outcome;

        let is_busy = |status| matches!(status, SessionStatus::Running | SessionStatus::WaitingApproval);
        let caps = {
            let guard = self.lock();
            let Some(session) = find(&guard.sessions, thread).filter(|session| !session.status.is_exited()) else {
                return Ok(Outcome::Inactive);
            };
            if !is_busy(session.status) {
                return Ok(Outcome::Idle);
            }
            self.caps(&session.provider)?
        };
        let result = match action {
            QueuedTurnAction::Wait => return Ok(Outcome::Deferred),
            QueuedTurnAction::SendWhileBusy if caps.steer => {
                self.steer_prompt(thread, parts).map(|()| Outcome::Steered)
            }
            QueuedTurnAction::SendWhileBusy if caps.mid_turn_prompt => return Ok(Outcome::SendWhileBusy),
            QueuedTurnAction::SendWhileBusy => return Ok(Outcome::Deferred),
            QueuedTurnAction::Interrupt => self.interrupt(thread).map(|()| Outcome::Interrupted),
        };
        match result {
            Err(AgentError::NotRunning) => match self.status(thread) {
                Some(SessionStatus::Idle) => Ok(Outcome::Idle),
                Some(SessionStatus::Exited { .. }) | None => Ok(Outcome::Inactive),
                _ => result,
            },
            result => result,
        }
    }

    pub fn steer(&self, thread_id: &ThreadId, text: &str) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Steer { thread: thread_id.clone(), text: text.into() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        if !self.caps(&provider)?.steer {
            return Err(AgentError::Unsupported {
                op: "steer".to_string(),
            });
        }
        live.steer(text)
    }

    pub fn steer_prompt(&self, thread_id: &ThreadId, parts: &[super::super::PromptPart]) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::SteerPrompt { thread: thread_id.clone(), parts: parts.to_vec() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        if !self.caps(&provider)?.steer {
            return Err(AgentError::Unsupported { op: "steer".into() });
        }
        self.send_recording_images(thread_id, &provider, parts, || live.steer_prompt(parts))
    }

    pub fn interrupt(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Interrupt { thread: thread_id.clone() });
        let (provider, live) = self.running_with_provider(thread_id)?;
        if !self.caps(&provider)?.interrupt {
            return Err(AgentError::Unsupported {
                op: "interrupt".to_string(),
            });
        }
        live.interrupt_thread(thread_id)
    }

    pub fn approve(
        &self,
        thread_id: &ThreadId,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Approve { thread: thread_id.clone(), approval_id: approval_id.into(), decision });
        let (provider, live) = {
            let guard = self.lock();
            let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            if session.status.is_exited() {
                return Err(AgentError::NotRunning);
            }
            if !session.pending.contains_key(approval_id) {
                return Err(AgentError::NotFound {
                    what: approval_id.to_string(),
                });
            }
            (session.provider.clone(), Arc::clone(&session.live))
        };
        if !self.caps(&provider)?.approvals {
            return Err(AgentError::Unsupported {
                op: "approve".to_string(),
            });
        }
        live.respond(approval_id, decision)
    }

    pub fn stop(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Stop { thread: thread_id.clone() });
        let live = {
            let guard = self.lock();
            let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
                what: thread_id.0.clone(),
            })?;
            Arc::clone(&session.live)
        };
        live.stop()
    }

    /// 待機のまま `idle_ms` 以上動きのないスレッドのプロセスを止め、止めたスレッドを返す。
    /// `keep` のスレッド、承認待ちのあるスレッド、動いている子を持つスレッドは止めない。
    pub fn hibernate_idle(&self, now_ms: Timestamp, idle_ms: u64, keep: &[ThreadId]) -> Result<Vec<ThreadId>, AgentError> {
        resident_call!(self, SupervisorCall::HibernateIdle { now_ms, idle_ms, keep: keep.to_vec() });
        let targets: Vec<(ThreadId, Arc<dyn Live>)> = {
            let guard = self.lock();
            guard.sessions.iter()
                .filter(|session| {
                    let last = session.ring.back().map_or(0, |event| event.at_ms).max(session.started_at_ms);
                    session.status == SessionStatus::Idle
                        && session.pending.is_empty()
                        && session.parent.is_none()
                        && now_ms.saturating_sub(last) >= idle_ms
                        && !keep.contains(&session.thread_id)
                        && !guard.sessions.iter().any(|child| {
                            child.parent.as_ref() == Some(&session.thread_id) && !child.status.is_exited()
                        })
                })
                .map(|session| (session.thread_id.clone(), Arc::clone(&session.live)))
                .collect()
        };
        Ok(targets.into_iter()
            .filter(|(_, live)| live.stop().is_ok())
            .map(|(thread, _)| thread)
            .collect())
    }

    pub fn forget(&self, thread_id: &ThreadId) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::Forget { thread: thread_id.clone() });
        let (live, handle) = {
            let mut guard = self.lock();
            let idx = guard
                .sessions
                .iter()
                .position(|session| &session.thread_id == thread_id)
                .ok_or_else(|| AgentError::NotFound {
                    what: thread_id.0.clone(),
                })?;
            let session = guard.sessions.remove(idx);
            (session.live, session.pump)
        };
        let _ = live.stop();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        Ok(())
    }
}

pub(super) struct ProjectDelivery {
    pub(super) home: std::path::PathBuf,
    pub(super) key: ThreadKey,
    pub(super) prompt: Option<String>,
    pub(super) delivered: Option<Delivered>,
}

pub(super) fn save_delivery(home: &std::path::Path, key: &ThreadKey, delivered: Option<Delivered>) {
    project_result("agent_projects.delivered", agent_projects::update_member(home, key, |member| {
        member.delivered = delivered;
    }));
}

pub(super) fn project_result<T>(operation: &str, result: Result<T, String>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            crate::dlog::err(operation, &error);
            None
        }
    }
}
