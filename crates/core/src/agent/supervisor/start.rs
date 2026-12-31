use super::*;

impl Supervisor {
    pub fn start(&self, provider: &ProviderId, params: StartParams) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::Start { provider: provider.clone(), params });
        self.start_on(provider, params, HostOs::current())
    }

    /// Assign a thread ID before the provider is ready to start.
    pub fn reserve_thread_id(&self) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ReserveThreadId);
        Ok(next_thread_id(&mut self.lock()))
    }

    pub fn start_reserved(
        &self, provider: &ProviderId, params: StartParams, thread: ThreadId,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::StartReserved { provider: provider.clone(), params, thread });
        self.start_inner(provider, params, HostOs::current(), LaunchId::Reserved(thread), None, None, false)
    }

    pub fn resume_saved(
        &self,
        base: &std::path::Path,
        thread: ThreadId,
        session: &crate::session::Session,
        permission: PermissionMode,
        options: &super::super::TurnOptions,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ResumeSaved { base: base.into(), thread, session: resume_session(session), permission, options: options.clone() });
        self.resume_saved_thread(base, thread, session, permission, options, None)
    }

    pub fn resume_saved_child(
        &self,
        base: &std::path::Path,
        session: &crate::session::Session,
        parent: ThreadId,
        permission: PermissionMode,
        options: &super::super::TurnOptions,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ResumeSavedChild { base: base.into(), session: resume_session(session), parent, permission, options: options.clone() });
        let thread = ThreadId(session.id.0.clone());
        self.resume_saved_thread(base, thread, session, permission, options, Some(parent))
    }

    fn resume_saved_thread(
        &self,
        base: &std::path::Path,
        thread: ThreadId,
        session: &crate::session::Session,
        permission: PermissionMode,
        options: &super::super::TurnOptions,
        parent: Option<ThreadId>,
    ) -> Result<ThreadId, AgentError> {
        let (params, seq) = crate::event_replay::owned_start_params(
            base, &thread, session, permission, options, true,
        ).map_err(|message| AgentError::Io { message })?;
        let provider = ProviderId(session.agent.runtime_name().into());
        self.start_inner(&provider, params, HostOs::current(), LaunchId::Restored(thread, seq), parent, None, false)
    }

    pub fn resume_owned(
        &self,
        provider: &ProviderId,
        mut params: StartParams,
        thread: ThreadId,
        seq: u64,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ResumeOwned { provider: provider.clone(), params, thread, seq });
        params.initial_prompt = None;
        self.start_inner(provider, params, HostOs::current(), LaunchId::Restored(thread, seq), None, None, false)
    }

    pub fn resume_delegated(
        &self, thread: &ThreadId, options: &super::super::TurnOptions,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::ResumeDelegated { thread: thread.clone(), options: options.clone() });
        let (provider, mut params, seq) = {
            let guard = self.lock();
            let session = find(&guard.sessions, thread).filter(|session| session.delegated)
                .ok_or_else(|| AgentError::NotFound { what: thread.0.clone() })?;
            let native = session.native_session_id.clone()
                .ok_or_else(|| AgentError::Rejected { message: "会話 ID がありません".into() })?;
            let mut params = session.params.clone();
            params.resume_native_id = Some(native);
            (session.provider.clone(), params, session.seq)
        };
        params.model = options.model.clone().or(params.model);
        params.effort = options.effort.clone().or(params.effort);
        params.service_tier = options.service_tier.or(params.service_tier);
        params.permission_mode = options.permission_mode.clone().unwrap_or(params.permission_mode);
        self.resume_owned(&provider, params, thread.clone(), seq).map(drop)
    }

    pub fn reconnect_owned_if_needed(
        &self, base: &Path, thread: ThreadId, session: &Session, permission: PermissionMode,
        options: &super::super::TurnOptions,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ReconnectOwnedIfNeeded { base: base.into(), thread, session: resume_session(session), permission, options: options.clone() });
        let previous = {
            let guard = self.lock();
            let record = find(&guard.sessions, &thread);
            if record.is_some_and(|record| !record.status.is_exited()) {
                return Ok(thread);
            }
            record.map(|record| record.params.additional_folders.clone())
        };
        let provider = ProviderId(session.agent.runtime_name().into());
        let (mut params, seq) = event_replay::owned_start_params(base, &thread, session, permission, options, true).map_err(|message| AgentError::Io { message })?;
        if let Some(folders) = previous {
            params.additional_folders = folders;
        }
        self.resume_owned(&provider, params, thread, seq)
    }

    pub fn restart_session(
        &self, base: &Path, thread: ThreadId, session: &Session, permission: PermissionMode,
    ) -> Result<(), AgentError> {
        resident_call!(self, SupervisorCall::RestartSession { base: base.into(), thread, session: resume_session(session), permission });
        if self.start_meta(&thread).is_some() {
            return self.clear(&thread);
        }
        if event_replay::thread_id_for(base, &thread.0).is_none() {
            return Err(AgentError::Rejected { message: "このスレッドはアプリから操作できません".into() });
        }
        let provider = ProviderId(session.agent.runtime_name().into());
        let (params, seq, previous) = event_replay::owned_restart_params(base, &thread, session, permission).map_err(|message| AgentError::Io { message })?;
        self.restart_owned(&provider, params, thread, seq, previous.as_deref())
            .map(drop)
    }

    pub fn import_terminal_history(
        &self, base: &Path, item: &crate::terminal_history::TerminalConversation,
    ) -> Result<String, String> {
        resident_call!(self, SupervisorCall::ImportTerminalHistory { base: base.into(), item: item.clone() }, string);
        crate::terminal_history::import_conversation(base, item)
    }

    /// A restart opens a fresh provider conversation after stopping the previous one.
    pub fn restart_owned(
        &self, provider: &ProviderId, params: StartParams, thread: ThreadId, seq: u64, previous: Option<&str>,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::RestartOwned { provider: provider.clone(), params, thread, seq, previous: previous.map(str::to_owned) });
        let home = self.lock().history_home.clone();
        let mut previous = previous.map(str::to_owned);
        if let Some(home) = home.as_deref() {
            if let Some(tail) = super::super::session_lease::changed_thread_tail(home, &thread.0, seq, previous.as_deref().or(params.resume_native_id.as_deref()))? {
                if let Some(native_id) = tail.native_session_id {
                    previous = Some(native_id);
                }
            }
        }
        let previous_lease = previous.as_deref().map(|id| super::super::session_lease::SessionLease::acquire_previous(
            home.as_deref(), &provider.0, &params.location, id,
        )).transpose()?;
        let _previous = previous_lease;
        self.resume_owned(provider, params, thread, seq)
    }

    /// `host` はテストが Unix と Windows の両方を渡す。本番の `start` は `HostOs::current`。
    pub(super) fn start_on(&self, provider: &ProviderId, params: StartParams, host: HostOs) -> Result<ThreadId, AgentError> {
        self.start_inner(provider, params, host, LaunchId::New, None, None, false)
    }

    pub(in crate::agent) fn start_delegated_reserved(
        &self, provider: &ProviderId, params: StartParams, parent: ThreadId, thread: ThreadId,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::StartDelegated { provider: provider.clone(), params, parent, thread });
        self.start_inner(provider, params, HostOs::current(), LaunchId::Reserved(thread), Some(parent), None, false)
    }

    #[cfg(test)]
    pub(in crate::agent) fn start_delegated(
        &self, provider: &ProviderId, params: StartParams, parent: ThreadId,
    ) -> Result<ThreadId, AgentError> {
        self.start_inner(provider, params, HostOs::current(), LaunchId::New, Some(parent), None, false)
    }

    /// The parent lives on another PC, so there is no local parent thread ID.
    pub fn start_remote_child(
        &self, provider: &ProviderId, params: StartParams,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::StartRemoteChild { provider: provider.clone(), params });
        self.start_inner(provider, params, HostOs::current(), LaunchId::New, None, None, true)
    }

    pub fn fork_owned(
        &self,
        base: &Path,
        provider: &ProviderId,
        params: StartParams,
        parent: ThreadId,
        title: String,
        native_history: Option<&Session>,
    ) -> Result<ThreadId, AgentError> {
        resident_call!(self, SupervisorCall::ForkOwned { base: base.into(), provider: provider.clone(), params, parent, title, native_history: native_history.cloned() });
        let history = event_replay::fork_history(base, &parent, native_history)
            .map_err(|message| AgentError::Io { message })?;
        self.start_inner(provider, params, HostOs::current(), LaunchId::New, Some(parent), Some((title, history)), false)
    }

    pub fn set_mcp_endpoint(&self, endpoint: Option<crate::mcp_selection::Endpoint>) -> Result<(), AgentError> {
        crate::mcp_selection::set_hisyocode_endpoint(endpoint.clone());
        resident_call!(self, SupervisorCall::SetMcpEndpoint { endpoint });
        Ok(())
    }

    pub fn persist_failed_fresh_switch_anchor(
        &self, base: &Path, meta: &ThreadMeta, error: String,
    ) -> Result<(), String> {
        resident_call!(self, SupervisorCall::PersistFailedFreshSwitchAnchor { base: base.into(), meta: meta.clone(), error }, string);
        let log = events::log_path(base, &meta.thread_id)?;
        if log.try_exists().map_err(|error| error.to_string())? {
            return Ok(());
        }
        event_replay::save_meta(base, meta)?;
        events::append(base, &ThreadEvent {
            thread_id: ThreadId(meta.thread_id.clone()),
            seq: 1,
            at_ms: now_ms(),
            event: AgentEvent::Error { message: error, fatal: true },
        }).map_err(str::to_owned)
    }

    pub fn prune_events(&self, base: &Path, now: Timestamp, retention: Retention) -> Result<u32, String> {
        resident_call!(self, SupervisorCall::PruneEvents { base: base.into(), now, retention }, string);
        events::prune(base, now, retention).map_err(str::to_owned)
    }

    pub(super) fn check_permission_provider(provider: &ProviderId, mode: &PermissionMode) -> Result<(), AgentError> {
        if *mode == PermissionMode::AutoReview && provider.as_str() != "codex" {
            return Err(AgentError::Rejected { message: "Auto Review は Codex 専用です".into() });
        }
        Ok(())
    }

    fn start_inner(
        &self,
        provider: &ProviderId,
        mut params: StartParams,
        host: HostOs,
        mut launch_id: LaunchId,
        mut parent: Option<ThreadId>,
        fork: Option<(String, Vec<ThreadEvent>)>,
        remote_child: bool,
    ) -> Result<ThreadId, AgentError> {
        Self::check_permission_provider(provider, &params.permission_mode)?;
        let reg = self.local().registered.iter().find(|reg| &reg.id == provider).ok_or_else(|| {
            AgentError::NotFound { what: provider.0.clone() }.for_launch(provider, &params)
        })?;
        if params.resume_native_id.is_some() && !reg.caps.resume {
            return Err(AgentError::Unsupported {
                op: "resume".to_string(),
            });
        }
        if params.fork_from_native_id.is_some() && !reg.caps.fork {
            return Err(AgentError::Unsupported {
                op: "fork".to_string(),
            });
        }
        let _starting = {
            let mut guard = self.lock();
            if guard.closed {
                return Err(AgentError::Rejected {
                    message: "shutdown".to_string(),
                });
            }
            guard.starting += 1;
            Starting(self)
        };
        location::validate_location(&params.location, host).map_err(|err| AgentError::Rejected {
            message: err.to_string(),
        }.for_launch(provider, &params))?;
        let home = self.lock().history_home.clone();
        if home.is_some() && matches!(launch_id, LaunchId::New) {
            let id = next_thread_id(&mut self.lock());
            launch_id = LaunchId::Reserved(id);
        }
        let mut delegated = remote_child || (parent.is_some() && fork.is_none());
        if let LaunchId::Restored(thread, seq) = &mut launch_id {
            if let Some(home) = &home {
                if crate::events::log_path(home, &thread.0)
                    .is_ok_and(|path| path.with_extension("delegated").is_file())
                {
                    delegated = true;
                    if let Some(saved_parent) = crate::event_replay::load_meta(home, &thread.0)
                        .and_then(|meta| meta.parent)
                    {
                        parent = Some(ThreadId(saved_parent));
                    }
                }
            }
            // Keep the exited session available while the adapter starts.
            let pump = {
                let mut guard = self.lock();
                if let Some(retired) = guard.sessions.iter_mut().find(|session| &session.thread_id == thread) {
                    if !retired.status.is_exited() {
                        return Err(AgentError::Rejected { message: "すでに起動しています".into() });
                    }
                    *seq = (*seq).max(retired.seq);
                    parent = retired.parent.clone().or(parent);
                    delegated |= retired.delegated;
                    retired.pump.take()
                } else {
                    None
                }
            };
            if let Some(pump) = pump {
                let _ = pump.join();
            }
        }
        let writer_lease = if let (Some(home), LaunchId::Reserved(id) | LaunchId::Restored(id, _)) = (home.as_deref(), &launch_id) {
            Some(Arc::new(super::super::session_lease::ThreadWriterLease::acquire(home, &id.0)?))
        } else {
            None
        };
        if let (Some(home), LaunchId::Restored(id, seq)) = (home.as_deref(), &mut launch_id) {
            if let Some(tail) = super::super::session_lease::changed_thread_tail(home, &id.0, *seq, params.resume_native_id.as_deref())? {
                *seq = tail.seq;
                if params.resume_native_id.is_some() {
                    if let Some(native_id) = tail.native_session_id {
                        params.resume_native_id = Some(native_id);
                    }
                }
            }
        }
        if let (Some(home), LaunchId::Restored(..), Some(native_id)) = (home.as_deref(), &launch_id, params.resume_native_id.as_deref()) {
            if super::super::session_lease::SessionLease::active_at(home, provider.as_str(), &params.location, native_id) {
                return Err(AgentError::Rejected { message: crate::agent::HISTORY_IN_USE.into() });
            }
        }
        let prompt_title = fork.as_ref().map(|(title, _)| title.clone())
            .or_else(|| params.initial_prompt.as_deref().and_then(crate::session::titles::from_prompt));
        let restored = matches!(launch_id, LaunchId::Restored(..));
        let fresh = params.resume_native_id.is_none() && params.fork_from_native_id.is_none();
        if let Some(project) = &mut params.project {
            project.instructions = None;
            project.coordinator &= fresh && !delegated && parent.is_none() && !restored;
        }
        let project = home.as_deref().filter(|_| !params.side_session).and_then(|home| {
            let (mut member, inherited) = project_result("agent_projects.start", start_member(
                self, home, provider, &launch_id, parent.as_ref(), &params, fork.is_some(),
            ))?;
            let delivered = prepare_project(
                home, &mut params, &member, reg.adapter.native_instructions(), fresh,
            );
            let delivery_changed = fresh && delivered != member.delivered;
            if fresh {
                member.delivered = delivered;
            }
            Some((member, delivery_changed, inherited))
        });
        let launch = crate::remote::transfer::WorktreeLaunch::begin(&params);
        let location = params.location.clone();
        let stored = params.clone();
        let (tx, rx) = mpsc::channel();
        let mcp_caller = uuid::Uuid::new_v4().simple().to_string();
        let start = || crate::mcp_selection::with_mcp_caller(&mcp_caller, || match &fork {
            Some((title, _)) if provider.0 == "claude" && stored.fork_from_native_id.is_some() => {
                super::super::claude::start_claude(params, tx, Some(title), None)
            }
            _ => reg.adapter.start(params, tx),
        });
        let started = if restored && home.is_some() {
            super::super::session_lease::with_owned_resume(start)
        } else {
            start()
        };
        let live: Arc<dyn Live> = Arc::from(started.map_err(|error| error.for_launch(&reg.id, &stored))?);
        let native_session_id = stored.resume_native_id.clone();
        if let (Some(home), LaunchId::Restored(id, seq)) = (home.as_deref(), &mut launch_id) {
            match super::super::session_lease::changed_thread_tail(home, &id.0, *seq, stored.resume_native_id.as_deref()) {
                Ok(Some(tail)) => {
                    if stored.resume_native_id.is_some()
                        && tail.native_session_id.is_some_and(|native| Some(native) != stored.resume_native_id)
                    {
                        let _ = live.stop();
                        return Err(AgentError::Rejected { message: "会話の状態が変わりました。もう一度開いてください".into() });
                    }
                    *seq = tail.seq;
                }
                Ok(None) => {},
                Err(error) => {
                    let _ = live.stop();
                    return Err(error);
                }
            }
        }
        let (id, retired) = {
            let mut guard = self.lock();
            let (id, seq, resumed_after) = match launch_id {
                LaunchId::New => (next_thread_id(&mut guard), 0, None),
                LaunchId::Reserved(id) => (id, 0, None),
                LaunchId::Restored(id, seq) => (id, seq, Some(seq)),
            };
            let rejection = if guard.closed {
                Some("shutdown")
            } else if find(&guard.sessions, &id)
                .is_some_and(|session| resumed_after.is_none() || !session.status.is_exited())
            {
                Some("すでに起動しています")
            } else {
                None
            };
            if let Some(message) = rejection {
                drop(guard);
                let _ = live.stop();
                return Err(AgentError::Rejected {
                    message: message.into(),
                });
            }
            let retired = guard.sessions.iter().position(|session| session.thread_id == id)
                .map(|index| guard.sessions.remove(index));
            let generation = guard.next_generation;
            guard.next_generation += 1;
            guard.sessions.push(SessionRec {
                thread_id: id.clone(),
                generation,
                mcp_caller,
                provider: provider.clone(),
                parent,
                delegated,
                live,
                params: stored,
                native_session_id,
                status: SessionStatus::Idle,
                last_outcome: None,
                pending: BTreeMap::new(),
                prompt_title,
                local_title: None,
                sending_images: Vec::new(),
                available_commands: None,
                started_at_ms: now_ms(),
                resumed_after,
                location,
                seq,
                cleared_after: 0,
                ring: std::collections::VecDeque::new(),
                pump: None,
                writer_lease: writer_lease.as_ref().map(Arc::downgrade).unwrap_or_default(),
            });
            (id, retired)
        };
        drop(retired);
        launch.commit();
        if let Some((home, (member, delivery_changed, inherited))) = home.as_deref().zip(project) {
            let key = ThreadKey::for_runtime(provider.as_str(), &id.0);
            if (!restored || inherited) && member != Member::default() {
                let coordinator = member.project.clone().filter(|_| member.coordinator);
                let saved = agent_projects::update_member(home, &key, |saved| *saved = member);
                if project_result("agent_projects.start", saved).is_some() {
                    if let Some(project) = coordinator {
                        project_result("agent_projects.coordinator", agent_projects::tasks::set_coordinator(home, &project, key));
                    }
                }
            } else if restored && delivery_changed {
                save_delivery(home, &key, member.delivered);
            }
        }
        if let Some(home) = home.filter(|_| delegated) {
            let saved = crate::events::log_path(&home, &id.0).and_then(|path| {
                let dir = path.parent().ok_or("event directory missing")?;
                crate::events::ensure_dir(dir)?;
                crate::events::save_atomic(dir, &path.with_extension("delegated"), b"")
            });
            if let Err(error) = saved {
                crate::dlog::err("events.delegated", &format!("thread={} {error}", id.0));
            }
        }
        let replayed = fork.is_some();
        if let Some((title, history)) = fork {
            for record in history {
                // The inherited Started records delimit processes during replay. The
                // provider's new Started record follows the snapshot.
                if crate::usage::usage_history::inherited_by_fork(&record.event) {
                    deliver_at(&self.local().inner, &id, provider, record.event, record.at_ms);
                }
            }
            deliver(&self.local().inner, &id, provider, AgentEvent::Title { title });
        }
        if replayed {
            let mut guard = self.lock();
            if let Some(session) = guard.sessions.iter_mut().find(|session| session.thread_id == id) {
                session.status = SessionStatus::Idle;
                session.pending.clear();
            }
        }
        // Publish the adapter's queued start events before callers can send the first turn.
        for event in rx.try_iter().take(EVENT_RING) {
            let exited = matches!(event, AgentEvent::Exited { .. });
            deliver(&self.local().inner, &id, provider, event);
            if exited {
                return Ok(id);
            }
        }
        let mut guard = self.lock();
        if let Some(session) = guard.sessions.iter_mut().find(|session| session.thread_id == id) {
            let inner = Arc::clone(&self.local().inner);
            let pump_id = id.clone();
            let provider = provider.clone();
            session.pump = Some(std::thread::spawn(move || pump(inner, pump_id, provider, rx, writer_lease)));
        }
        Ok(id)
    }
}

fn resume_session(session: &Session) -> Session {
    Session { turns: Vec::new(), ..session.clone() }
}

fn next_thread_id(inner: &mut Inner) -> ThreadId {
    inner.next_thread = inner.next_thread.wrapping_add(1);
    ThreadId(format!("h-{:08x}{:08x}", now_ms() as u32, inner.next_thread as u32))
}

fn start_member(
    supervisor: &Supervisor,
    home: &std::path::Path,
    provider: &ProviderId,
    launch: &LaunchId,
    parent: Option<&ThreadId>,
    params: &StartParams,
    fork: bool,
) -> Result<(Member, bool), String> {
    if let LaunchId::Restored(thread, _) = launch {
        let key = ThreadKey::for_runtime(provider.as_str(), &thread.0);
        let mut members = agent_projects::members(home)?;
        if let Some(member) = members.remove(&key) {
            return Ok((member, false));
        }
        let inherited = params.resume_native_id.as_deref().and_then(|native| {
            members.remove(&ThreadKey::for_runtime(provider.as_str(), native))
        });
        return Ok((inherited.unwrap_or_default(), true));
    }
    if !fork {
        if let Some(project) = &params.project {
            return Ok((Member {
                project: Some(UuidString::try_from(project.id.clone()).map_err(|error| error.to_string())?),
                delivered: None,
                coordinator: project.coordinator,
            }, false));
        }
    }
    let Some(key) = parent.and_then(|parent| {
        if fork {
            return Some(ThreadKey::for_runtime(provider.as_str(), &parent.0));
        }
        let guard = supervisor.lock();
        let session = find(&guard.sessions, parent)?;
        Some(ThreadKey::for_runtime(session.provider.as_str(), &parent.0))
    }) else {
        return Ok((Member::default(), false));
    };
    let mut member = agent_projects::members(home)?.remove(&key).unwrap_or_default();
    if !fork || member.coordinator {
        member.delivered = None;
    }
    member.coordinator = false;
    Ok((member, false))
}

pub(super) fn prepare_project(
    home: &std::path::Path,
    params: &mut StartParams,
    member: &Member,
    native: bool,
    fresh: bool,
) -> Option<Delivered> {
    params.project = member.project.as_ref().map(|id| super::super::ProjectLaunch {
        id: id.to_string(),
        coordinator: member.coordinator,
        instructions: None,
    });
    let project = project_result("agent_projects.load", agent_projects::load(home, member.project.as_ref()?))??;
    let initial_prompt = if !native && fresh {
        Some(params.initial_prompt.as_mut().filter(|prompt| !prompt.starts_with('/'))?)
    } else {
        None
    };
    let memory = project_result("agent_projects.memory", memory::load(home, &project.id))?;
    let instructions = agent_projects::instructions_for(&project, &memory, member.coordinator);
    if native {
        params.project = Some(super::super::ProjectLaunch {
            id: project.id.to_string(),
            coordinator: member.coordinator,
            instructions: Some(instructions),
        });
    } else if let Some(prompt) = initial_prompt {
        *prompt = agent_projects::wrap_prompt(&instructions, prompt);
    }
    fresh.then_some(Delivered::current(&project, &memory, member.coordinator))
}

pub(super) fn prepare_replacement_project<'a>(
    home: &'a std::path::Path,
    params: &mut StartParams,
    provider: &ProviderId,
    thread: &ThreadId,
    native: bool,
) -> Option<(&'a std::path::Path, ThreadKey, Option<Delivered>)> {
    if params.side_session {
        return None;
    }
    let key = ThreadKey::for_runtime(provider.as_str(), &thread.0);
    let member = project_result("agent_projects.restart", agent_projects::members(home))?.remove(&key)?;
    let delivered = prepare_project(home, params, &member, native, true);
    (delivered != member.delivered).then_some((home, key, delivered))
}
