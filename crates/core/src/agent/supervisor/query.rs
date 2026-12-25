use super::*;

impl Supervisor {
    pub fn providers(&self) -> Vec<ProviderInfo> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.providers.clone();
        }
        self.local().registered
            .iter()
            .map(|reg| ProviderInfo {
                id: reg.id.clone(),
                capabilities: reg.caps,
                availability: reg.adapter.probe(),
            })
            .collect()
    }

    pub fn agent_processes(&self) -> Vec<crate::desktop::resources::AgentProcess> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.agent_processes.clone();
        }
        self.lock().sessions.iter().filter_map(SessionRec::process).collect()
    }

    pub fn list_current(&self) -> Result<Vec<ThreadInfo>, AgentError> {
        resident_call!(self, SupervisorCall::List);
        Ok(self.list())
    }

    pub fn list(&self) -> Vec<ThreadInfo> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.threads.iter().map(|entry| entry.info.clone()).collect();
        }
        self.lock().sessions.iter().map(SessionRec::info).collect()
    }

    pub(super) fn snapshot(&self, probe_providers: bool) -> rpc::Snapshot {
        let providers = if probe_providers { self.providers() } else { Vec::new() };
        let limit_probe_providers = self.limit_probe_providers();
        let guard = self.lock();
        rpc::Snapshot {
            threads: guard.sessions.iter().map(|session| rpc::DisplayThread {
                info: session.info(),
                params: session.params.clone(),
                generation: session.generation,
                mcp_caller: session.mcp_caller.clone(),
                pending_requests: session.pending_requests(),
                latest_limit: session.latest_limit(),
            }).collect(),
            providers,
            usage: guard.usage.clone(),
            agent_processes: guard.sessions.iter().filter_map(SessionRec::process).collect(),
            limit_probe_providers,
        }
    }

    /// Keep the event tail from the start of a desktop server generation.
    pub fn enable_subscription_journal(&self) {
        if let Backend::Local(_) = self.backend.as_ref() {
            self.lock().event_journal.get_or_insert_with(rpc::EventJournal::new);
        }
    }

    pub(super) fn subscription_events(&self, after: Option<rpc::EventCursor>) -> rpc::SubscriptionWindow {
        self.lock().event_journal.get_or_insert_with(rpc::EventJournal::new).window(after)
    }

    pub fn has_active_work(&self) -> bool {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.call(SupervisorCall::HasActiveWork).unwrap_or(true);
        }
        let guard = self.lock();
        guard.starting != 0 || guard.sessions.iter().any(|session| {
            !session.status.is_exited() && (session.status != SessionStatus::Idle
                || !session.pending.is_empty() || session.live.has_active_work())
        })
    }

    pub fn pending_ids(&self, thread_id: &ThreadId) -> Result<Option<BTreeSet<String>>, AgentError> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return Ok(resident.state().snapshot.thread(thread_id).filter(|entry| !entry.info.status.is_exited()).map(|entry| entry.pending_requests.iter().map(|request| request.id.clone()).collect()));
        }
        self.pending_ids_current(thread_id)
    }

    pub fn pending_ids_current(&self, thread: &ThreadId) -> Result<Option<BTreeSet<String>>, AgentError> {
        self.history_state(thread).map(|state| state.map(|(pending, _)| pending))
    }

    pub fn status_current(&self, thread: &ThreadId) -> Result<Option<SessionStatus>, AgentError> {
        resident_call!(self, SupervisorCall::Status { thread: thread.clone() });
        Ok(self.status(thread))
    }

    pub fn start_meta_current(&self, thread: &ThreadId) -> Result<Option<(ProviderId, StartParams, Option<String>)>, AgentError> {
        resident_call!(self, SupervisorCall::StartMeta { thread: thread.clone() });
        Ok(self.start_meta(thread))
    }

    pub(crate) fn history_state(&self, thread_id: &ThreadId) -> Result<Option<(BTreeSet<String>, Option<u64>)>, AgentError> {
        resident_call!(self, SupervisorCall::HistoryState { thread: thread_id.clone() });
        let guard = self.lock();
        Ok(find(&guard.sessions, thread_id).filter(|session| !session.status.is_exited())
            .map(|session| (session.pending.keys().cloned().collect(), session.resumed_after)))
    }

    pub fn pending_requests(&self, thread_id: &ThreadId) -> Vec<super::super::ApprovalRequest> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(thread_id).map_or_else(Vec::new, |entry| entry.pending_requests.clone());
        }
        let guard = self.lock();
        find(&guard.sessions, thread_id).map_or_else(Vec::new, SessionRec::pending_requests)
    }

    pub fn status(&self, thread_id: &ThreadId) -> Option<SessionStatus> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(thread_id).map(|entry| entry.info.status);
        }
        find(&self.lock().sessions, thread_id).map(|session| session.status)
    }

    // Execution cursors are queried from the owner, even when a display snapshot is available.
    pub fn last_event_seq(&self, thread_id: &ThreadId) -> Result<Option<u64>, AgentError> {
        resident_call!(self, SupervisorCall::LastEventSeq { thread: thread_id.clone() });
        Ok(find(&self.lock().sessions, thread_id).map(|session| session.seq))
    }

    pub fn session_generation_current(&self, thread: &ThreadId) -> Result<Option<u64>, AgentError> {
        resident_call!(self, SupervisorCall::SessionGeneration { thread: thread.clone() });
        Ok(self.session_generation(thread))
    }

    pub fn session_generation(&self, thread_id: &ThreadId) -> Option<u64> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(thread_id).map(|entry| entry.generation);
        }
        find(&self.lock().sessions, thread_id).map(|session| session.generation)
    }

    pub(crate) fn subscribe_to_history(&self, base: std::path::PathBuf) {
        self.lock().history_home = Some(base.clone());
        let inner = Arc::downgrade(&self.local().inner);
        self.subscribe(Arc::new(move |event| {
            let id = &event.thread_id;
            let (hint, hide_empty, launch_permission) = inner.upgrade().and_then(|inner| {
                let guard = lock_of(&inner);
                let session = find(&guard.sessions, id)?;
                let hide_empty = session.params.resume_native_id.is_none()
                    && session.params.fork_from_native_id.is_none()
                    && session.resumed_after.is_none();
                let launch_permission = match (session.provider.as_str(), &session.params.permission_mode) {
                    ("claude", mode @ PermissionMode::Auto) | ("codex", mode @ PermissionMode::AutoReview) => {
                        Some((session.provider.clone(), mode.clone()))
                    }
                    ("codex", PermissionMode::FullAccess) if hide_empty => {
                        Some((session.provider.clone(), PermissionMode::FullAccess))
                    }
                    _ => None,
                };
                Some((crate::event_replay::MetaHint {
                    side_session: session.params.side_session,
                    account_profile: session.params.account_profile.clone(),
                    agent: session.provider.0.clone(),
                    cwd: Some(session.params.cwd.to_string_lossy().into_owned()),
                    model: session.params.model.clone(),
                    native_session_id: session.native_session_id.clone(),
                    location: Some(session.params.location.clone()),
                    parent: session.parent.as_ref().map(|parent| parent.0.clone()),
                    title: session.prompt_title.clone(),
                }, hide_empty, launch_permission))
            }).map(|(hint, hide_empty, mode)| (Some(hint), hide_empty, mode)).unwrap_or((None, false, None));
            if let Some((provider, mode)) = launch_permission.filter(|_| matches!(event.event, AgentEvent::Started { .. })) {
                if let Err(error) = crate::threads::remember_launch_permission(&base, id, provider.as_str(), mode, event.at_ms) {
                    crate::dlog::err("thread.permission", &format!("thread={} {error}", id.0));
                }
            }
            if let Err(error) = crate::event_replay::persist(&base, event, hint.as_ref()) {
                crate::dlog::err("events.persist", &format!("thread={} {error}", id.0));
            }
            if hide_empty && matches!(event.event, AgentEvent::Exited { .. }) {
                crate::event_replay::hide_if_no_prompt(&base, &id.0);
            }
        }));
    }

    pub fn events_since(&self, thread_id: &ThreadId, seq: u64) -> Result<EventWindow, AgentError> {
        resident_call!(self, SupervisorCall::EventsSince { thread: thread_id.clone(), seq });
        self.event_window(thread_id, seq, false)
    }

    /// A display replay needs the current window when its cursor belongs to a replaced history.
    pub fn events_for_replay(&self, thread_id: &ThreadId, seq: u64) -> Result<EventWindow, AgentError> {
        resident_call!(self, SupervisorCall::EventsForReplay { thread: thread_id.clone(), seq });
        self.event_window(thread_id, seq, true)
    }

    fn event_window(
        &self, thread_id: &ThreadId, seq: u64, reset_stale_cursor: bool,
    ) -> Result<EventWindow, AgentError> {
        let guard = self.lock();
        let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
            what: thread_id.0.clone(),
        })?;
        let reset = reset_stale_cursor && (seq > session.seq || (seq != 0 && seq <= session.cleared_after));
        let start = if reset {
            session.cleared_after
        } else {
            seq.max(session.cleared_after)
        };
        let oldest = session.ring.front().map(|event| event.seq);
        let truncated = reset || oldest.is_some_and(|seq| seq > start.saturating_add(1));
        let skip = oldest.map_or(0, |first| {
            start.saturating_add(1).saturating_sub(first).min(session.ring.len() as u64) as usize
        });
        let events = session.ring.range(skip..).cloned().collect();
        Ok(EventWindow { events, truncated })
    }

    pub fn subscribe(&self, callback: Arc<dyn Fn(&ThreadEvent) + Send + Sync>) -> SubscriptionId {
        self.subscribe_with_gap(callback, Arc::new(|_| {}))
    }

    pub fn subscribe_with_gap(
        &self, callback: EventSubscriber, on_gap: Arc<dyn Fn(SubscriptionGap) + Send + Sync>,
    ) -> SubscriptionId {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.subscribe(Arc::new(move |notice| match notice {
                resident::Notice::Event(record) => callback(&record.event),
                resident::Notice::Gap(gap) => on_gap(*gap),
                resident::Notice::History(_) => {}
            }));
        }
        let mut guard = self.lock();
        guard.next_sub = guard.next_sub.wrapping_add(1);
        let id = SubscriptionId(guard.next_sub);
        guard.subscribers.push((id, callback));
        id
    }

    pub fn subscribe_history_changes(
        &self, callback: impl Fn(crate::watch::OwnedChanges) + Send + Sync + 'static,
    ) -> Option<SubscriptionId> {
        let Backend::Resident(resident) = self.backend.as_ref() else { return None };
        Some(resident.subscribe(Arc::new(move |notice| {
            if let resident::Notice::History(changes) = notice {
                callback(changes.clone());
            }
        })))
    }

    pub fn unsubscribe(&self, id: SubscriptionId) {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.unsubscribe(id);
        }
        self.lock().subscribers.retain(|(existing, _)| *existing != id);
    }

    pub fn latest_thread_limit(&self, id: &ThreadId) -> Option<UsageState> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.thread(id).and_then(|entry| entry.latest_limit.clone());
        }
        let guard = self.lock();
        find(&guard.sessions, id).and_then(SessionRec::latest_limit)
    }

    pub fn usage(&self) -> Vec<(ProviderId, Option<String>, UsageState)> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.usage.clone();
        }
        self.lock().usage.clone()
    }

    /// Session-only limits arrive via RateLimits events.
    pub fn limit_events(&self) -> LimitEvents {
        let (tx, rx) = mpsc::channel();
        if let Backend::Resident(resident) = self.backend.as_ref() {
            let subscription = resident.subscribe(Arc::new(move |notice| {
                if let resident::Notice::Event(record) = notice {
                    if let Some(limit) = &record.limit {
                        let _ = tx.send(limit.clone());
                    }
                }
            }));
            return LimitEvents { receiver: rx, subscription, supervisor: self.downgrade() };
        }
        let events = Arc::downgrade(&self.local().inner);
        let subscription = self.subscribe(Arc::new(move |event| {
            if !matches!(event.event, AgentEvent::TurnCompleted { .. } | AgentEvent::RateLimits { .. }) {
                return;
            }
            let Some(inner) = events.upgrade() else { return };
            let update = find(&lock_of(&inner).sessions, &event.thread_id)
                .and_then(|session| session.limit_event(event));
            if let Some(update) = update {
                let _ = tx.send(update);
            }
        }));
        LimitEvents { receiver: rx, subscription, supervisor: self.downgrade() }
    }

    pub fn limit_probe_providers(&self) -> Vec<ProviderId> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.limit_probe_providers.clone();
        }
        self.local().registered.iter().filter(|reg| {
            matches!(
                provider_login::from_name(reg.id.as_str()),
                Some(ProviderLogin::Claude | ProviderLogin::Codex | ProviderLogin::Agy | ProviderLogin::OpenCode | ProviderLogin::Cursor | ProviderLogin::Grok)
            )
        }).map(|reg| reg.id.clone()).collect()
    }

    pub(crate) fn is_closed(&self) -> bool {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().closed;
        }
        self.lock().closed
    }

    pub fn shutdown(&self) {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.shutdown();
        }
        let (lives, handles) = {
            let mut guard = self.lock();
            guard.closed = true;
            let lives: Vec<_> = guard
                .sessions
                .iter()
                .map(|session| Arc::clone(&session.live))
                .collect();
            let handles: Vec<_> = guard.sessions.iter_mut().filter_map(|session| session.pump.take()).collect();
            (lives, handles)
        };
        for live in &lives {
            let _ = live.stop();
        }
        for handle in handles {
            let _ = handle.join();
        }
    }

    pub(super) fn running(&self, thread_id: &ThreadId) -> Result<Arc<dyn Live>, AgentError> {
        Ok(self.running_with_provider(thread_id)?.1)
    }

    pub(super) fn running_with_provider(
        &self,
        thread_id: &ThreadId,
    ) -> Result<(ProviderId, Arc<dyn Live>), AgentError> {
        let guard = self.lock();
        let session = find(&guard.sessions, thread_id).ok_or_else(|| AgentError::NotFound {
            what: thread_id.0.clone(),
        })?;
        if session.status.is_exited() {
            return Err(AgentError::NotRunning);
        }
        Ok((session.provider.clone(), Arc::clone(&session.live)))
    }

    pub fn provider_capabilities(&self, provider: &ProviderId) -> Option<Capabilities> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return resident.state().snapshot.providers.iter().find(|info| &info.id == provider).map(|info| info.capabilities);
        }
        self.caps(provider).ok()
    }

    pub fn thread_capabilities(&self, thread_id: &ThreadId) -> Option<Capabilities> {
        if let Backend::Resident(resident) = self.backend.as_ref() {
            return { let state = resident.state(); let entry = state.snapshot.thread(thread_id)?; state.snapshot.providers.iter().find(|info| info.id == entry.info.provider).map(|info| info.capabilities) };
        }
        let guard = self.lock();
        let session = find(&guard.sessions, thread_id)?;
        self.provider_capabilities(&session.provider)
    }

    pub(super) fn caps(&self, provider: &ProviderId) -> Result<Capabilities, AgentError> {
        self.local().registered
            .iter()
            .find(|reg| &reg.id == provider)
            .map(|reg| reg.caps)
            .ok_or_else(|| AgentError::NotFound {
                what: provider.0.clone(),
            })
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Inner> {
        self.local().inner.lock().unwrap_or_else(|err| err.into_inner())
    }
}
