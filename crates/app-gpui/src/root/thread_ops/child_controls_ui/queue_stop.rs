use super::*;

impl RootView {
    pub(super) fn send_child_followup(&mut self) -> Result<(), String> {
        let target = self
            .child_controls
            .followup_target
            .clone()
            .filter(|target| self.child_parent_key().as_ref() == Some(&target.parent))
            .ok_or("追記する子スレッドが見つかりません")?;
        let text = self.child_controls.followup_draft.trim().to_owned();
        if text.is_empty() {
            return Err("追記する内容がありません".into());
        }
        let children = self.children();
        let child = children
            .iter()
            .find(|child| child.target.key == target.child.key)
            .ok_or("追記する子スレッドが見つかりません")?;
        let supervisor = self.live.supervisor_handle().filter(|_| child.target.remote_id.is_none());
        let thread = &child.target.thread;
        let caps = if let Some(supervisor) = &supervisor {
            supervisor.thread_capabilities(thread)
        } else {
            child.target.remote_id.as_ref().and_then(|id| self.remotes.iter().find(|panel| &panel.remote.id == id)).and_then(|remote| {
                remote
                    .panel
                    .providers
                    .iter()
                    .find(|provider| provider.id.0 == child.provider)
                    .map(|provider| provider.capabilities)
            })
        };
        let busy = supervisor
            .as_ref()
            .and_then(|supervisor| supervisor.status(thread))
            .or(child.live_status)
            .is_some_and(super::super::queue_thread_busy);
        let can_steer = caps.is_some_and(|caps| caps.steer);
        let can_send_during_turn = caps.is_some_and(|caps| caps.mid_turn_prompt);
        if busy && !(can_steer || can_send_during_turn) {
            let key = child.target.key.clone();
            let now = self.sidebar.now_ms;
            self.enqueue_queue_prompt(key, &text, Vec::new(), now)?;
            self.close_child_followup();
            self.fill.note("実行中のためキューに入れました");
            return Ok(());
        }
        let send = self.child_prompt_sender(child, busy && can_steer)?;
        let draft = std::mem::take(&mut self.child_controls.followup_draft);
        self.close_child_followup();
        let revision = self.child_controls.followup_revision;
        match ThreadJob::spawn("thread.childFollowUp", move || {
            let _span = hisyocode_core::dlog::slow("thread.childFollowUp");
            send(&LivePanel::prompt_parts(&text, &[]))
        }) {
            Ok(job) => self.child_controls.followup_sends.push(ChildFollowUpSend {
                target, draft, revision, job,
            }),
            Err(error) => self.finish_child_followup(target, draft, revision, Err(error)),
        }
        Ok(())
    }

    fn child_prompt_sender(
        &self,
        child: &Child<'_>,
        steer: bool,
    ) -> Result<impl FnOnce(&[PromptPart]) -> Result<(), String> + use<>, String> {
        let client = self.child_client(&child.target)?;
        let thread = child.target.thread.clone();
        let remote = child.target.remote_id.as_ref().and_then(|id| self.remotes.iter().find(|panel| &panel.remote.id == id)).map(|panel| panel.agent());
        let cross_pc = child.cross_pc;
        let live = child.live();
        let supervisor = client.supervisor_handle();
        let options = self.thread_turn_options(&child.target.key);
        let resume = child.session.filter(|_| remote.is_none()).map(|session| {
            (
                self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir),
                crate::session_list::session_metadata(session),
                self.session_permission(session),
                child.parent_thread.clone(),
            )
        });
        Ok(move |parts: &[PromptPart]| {
            if let Some(remote) = remote {
                return if steer {
                    remote.steer_thread(&thread, parts)
                } else if live && !cross_pc {
                    remote.send_prompt_with_options(&thread, parts, &options)
                } else {
                    remote.resume_child_and_send(&thread, parts, &options)
                };
            }
            let status = match &supervisor {
                Some(supervisor) => supervisor.status_current(&thread).map_err(|error| error.to_string())?,
                None => None,
            };
            if let Some(supervisor) = &supervisor {
                if steer && status.is_some_and(super::super::queue_thread_busy) {
                    return supervisor.steer_prompt(&thread, parts).map_err(|error| error.to_string());
                }
            }
            if cross_pc {
                let supervisor = supervisor.ok_or("この子スレッドは再開できません")?;
                if status.is_none() {
                    let (home, session, permission, _) = resume.ok_or("この子スレッドは再開できません")?;
                    supervisor.resume_saved(&home, thread.clone(), &session, permission, &options).map_err(|error| error.to_string())?;
                }
                return supervisor.send_prompt_resuming_delegated(&thread, parts, &options)
                    .map_err(|error| error.to_string());
            }
            let thread = if status.is_some_and(|status| !status.is_exited()) {
                thread
            } else {
                let (home, session, permission, parent) = resume.ok_or("この子スレッドは再開できません")?;
                let supervisor = supervisor.ok_or("この子スレッドは再開できません")?;
                let _span = hisyocode_core::dlog::slow("thread.childFollowUp.resume");
                supervisor.resume_saved_child(&home, &session, parent, permission, &options).map_err(|error| error.to_string())?
            };
            client.send_prompt_with_options(&thread, parts, &options)
        })
    }

    fn finish_child_followup(
        &mut self,
        target: ChildFollowUpTarget,
        draft: String,
        revision: u64,
        result: Result<(), String>,
    ) {
        let same_parent = self.child_parent_key().as_ref() == Some(&target.parent);
        match result {
            Ok(()) if same_parent => {
                self.child_controls.failed_followup_drafts.remove(&target.child.key);
                self.fill.note(format!("「{}」に追記しました", target.title));
            }
            Ok(()) => {
                self.child_controls.failed_followup_drafts.remove(&target.child.key);
            }
            Err(error) => {
                let error = format!("「{}」に追記できませんでした\n{error}", target.title);
                let parent = target.parent.clone();
                let restored = same_parent
                    && self.child_controls.followup_revision == revision
                    && self.child_controls.followup_target.is_none();
                if restored {
                    self.child_controls.followup_target = Some(target);
                    self.child_controls.followup_draft = draft;
                    self.reset_child_text_input(InputField::ChildFollowUp);
                    if self.focus == Focus::Composer {
                        self.focus = Focus::ChildFollowUp;
                    }
                } else {
                    self.child_controls
                        .failed_followup_drafts
                        .insert(target.child.key.clone(), draft);
                }
                let _ = self.thread_failed(Some(parent), error);
            }
        }
    }

    pub(in crate::root) fn poll_child_prompt_jobs(&mut self) -> bool {
        let mut changed = false;
        let mut index = 0;
        while index < self.child_controls.followup_sends.len() {
            if let Some(result) = poll_child_job(&self.child_controls.followup_sends[index].job) {
                let ChildFollowUpSend { target, draft, revision, .. } =
                    self.child_controls.followup_sends.remove(index);
                self.finish_child_followup(target, draft, revision, result);
                changed = true;
            } else {
                index += 1;
            }
        }
        index = 0;
        while index < self.child_controls.resumed_queue_sends.len() {
            if let Some(result) = poll_child_job(&self.child_controls.resumed_queue_sends[index].job) {
                let send = self.child_controls.resumed_queue_sends.remove(index);
                self.finish_child_queue_send(send, result);
                changed = true;
            } else {
                index += 1;
            }
        }
        changed
    }

    pub(in crate::root) fn child_queue_resume_pending(&self, key: &ThreadKey) -> bool {
        self.child_controls.resumed_queue_sends.iter().any(|send| &send.item.thread == key)
    }

    pub(super) fn resume_child_queue(&mut self, key: &ThreadKey) -> Result<(), String> {
        let Some(item) = self.queue.threads.get(key).and_then(|queue| queue.items.first()).cloned() else {
            return Ok(());
        };
        if self.child_queue_sending(&item) {
            return Ok(());
        }
        let children = self.children();
        let child = children.iter().find(|child| &child.target.key == key)
            .ok_or("子スレッドが見つかりません")?;
        if child.live() {
            return self.resume_queue(key).map_err(str::to_owned);
        }

        let send = self.child_prompt_sender(child, false)?;
        let requested_from = self.child_parent_key();
        let remote = child.target.remote_id.as_ref().and_then(|id| self.remotes.iter().find(|panel| &panel.remote.id == id));
        let source = remote.map(|panel| panel.thread_source(&child.target.thread));
        let parent = self.cross_pc_parent_key(&child.target)
            .or_else(|| remote.map(|panel| panel.key(&child.parent_thread)))
            .or_else(|| requested_from.clone()).unwrap_or_else(|| key.clone());
        let parts = LivePanel::prompt_parts(&item.text, &item.images);
        self.resume_queue(key)?;
        match ThreadJob::spawn("queue.resumeChild", move || {
            let _span = hisyocode_core::dlog::slow("queue.resumeChild");
            send(&parts).map(|()| super::super::QueueDelivery::Sent(None))
        }) {
            Ok(job) => {
                self.child_controls.resumed_queue_sends.push(ChildQueueSend {
                    item, source, parent, requested_from, job,
                });
            }
            Err(error) => self.finish_child_queue_delivery(item, parent, requested_from, Err(error)),
        }
        Ok(())
    }

    pub(super) fn child_queue_sending(&self, item: &super::super::QueueItem) -> bool {
        self.refresh.queue_item_sending(&item.id)
            || self.child_controls.remote_queue_send.as_ref().is_some_and(|send| send.item.id == item.id)
            || self.child_queue_resume_pending(&item.thread)
    }

    pub(super) fn finish_child_queue_delivery(
        &mut self,
        item: super::super::QueueItem,
        parent: ThreadKey,
        requested_from: Option<ThreadKey>,
        result: Result<super::super::QueueDelivery, String>,
    ) {
        let displayed_parent = self.child_parent_key()
            .filter(|_| self.children().iter().any(|child| child.target.key == item.thread));
        if result.is_ok() {
            self.thread_errors.remove(&parent);
            for key in displayed_parent.iter().chain(requested_from.iter()) {
                self.thread_errors.remove(key);
            }
        }
        self.finish_queue_delivery_for(item, result, displayed_parent.or(Some(parent)));
    }

    fn finish_child_queue_send(&mut self, send: ChildQueueSend, result: Result<super::super::QueueDelivery, String>) {
        let ChildQueueSend { item, source, parent, requested_from, .. } = send;
        if result.is_ok() {
            if let Some(source) = source {
                if let Some(remote) = self.remotes.iter_mut().find(|remote| remote.owns(&source)) {
                    remote.wait_for_child_queue_poll(source.thread);
                }
            }
        }
        self.finish_child_queue_delivery(item, parent, requested_from, result);
    }

    pub(in crate::root) fn flush_remote_child_queue(&mut self) -> bool {
        if let Some(send) = &self.child_controls.remote_queue_send {
            let Some(result) = poll_child_job(&send.job) else { return false };
            let send = self.child_controls.remote_queue_send.take().unwrap();
            self.finish_child_queue_send(send, result);
            return true;
        }
        if !self.queue.threads.keys().any(|key| key.0.starts_with('@')) {
            return false;
        }
        for remote in self.remotes.iter().filter(|remote| remote.connected()) {
            for info in remote
                .panel
                .threads
                .iter()
                .filter(|info| info.status == SessionStatus::Idle)
            {
                let key = remote.key(&info.thread_id);
                if remote.child_queue_waits_for_poll(&info.thread_id)
                    || self.thread_controls.contains_key(&(key.0.clone(), true))
                    || hisyocode_core::threads::is_deleted(self.sidebar.store.threads.get(&key))
                {
                    continue;
                }
                let Some(item) = self.next_queued_prompt(&key, super::super::ThreadState::Idle) else {
                    continue;
                };
                let client = remote.agent();
                let thread = info.thread_id.clone();
                let source = remote.thread_source(&thread);
                let parent = self.cross_pc_parent_key(&ChildTarget {
                    remote_id: Some(remote.remote.id.clone()), key: key.clone(), thread: thread.clone(),
                })
                    .or_else(|| info.parent.as_ref().map(|parent| {
                        let resolved = remote.panel.thread_info(&parent.0).map_or(parent, |info| &info.thread_id);
                        remote.key(resolved)
                    })).unwrap_or_else(|| key.clone());
                let options = self.thread_turn_options(&key);
                let parts = LivePanel::prompt_parts(&item.text, &item.images);
                match super::super::refresh::ThreadJob::spawn("queue.remoteChild", move || {
                    client
                        .send_prompt_with_options(&thread, &parts, &options)
                        .map(|()| super::super::QueueDelivery::Sent(None))
                }) {
                    Ok(job) => {
                        self.queue_send_now_item.remove(&key);
                        self.queue_interrupt_item.remove(&key);
                        self.child_controls.remote_queue_send = Some(ChildQueueSend {
                            item, source: Some(source), parent, requested_from: None, job,
                        });
                    }
                    Err(error) => self.finish_child_queue_delivery(item, parent, None, Err(error)),
                }
                return true;
            }
        }
        false
    }

    pub(in crate::root) fn stop_launched_child(&mut self, remote: Option<String>, thread: ThreadId, parent: ThreadKey) {
        if let Some(id) = remote {
            let key = (id.clone(), thread.0.clone());
            if !self.child_controls.pending_remote_stops.contains_key(&key) {
                if let Some(panel) = self.remotes.iter().find(|panel| panel.remote.id == id && panel.connected()) {
                    if let Ok(job) = remote_stop_job(panel.agent(), thread) {
                        self.child_controls.pending_remote_stops.insert(key, PendingRemoteStop {
                            parent, job: Some(job), last_attempt: Some(panel.polls_finished),
                        });
                        return;
                    }
                }
                self.child_controls.pending_remote_stops.insert(key, PendingRemoteStop { parent, job: None, last_attempt: None });
            }
        } else {
            let client = self.live.client();
            if let Err(error) = self.start_thread_control(thread.0.clone(), thread, client, true, Some(parent.clone())) {
                let _ = self.thread_failed(Some(parent), error);
            }
        }
    }

    pub(super) fn stop_child(&mut self, target: &ChildTarget) -> Result<(), String> {
        let parent = self.child_parent_key().ok_or("子スレッドが見つかりません")?;
        let resolved_key = if target.remote_id.is_none() { target.key.clone() } else { Self::child_approval_key(target) };
        for key in [target.key.clone(), resolved_key] {
            let revision = self.delegation_stop_revisions.entry(key.clone()).or_default();
            *revision = revision.wrapping_add(1);
            if let Some(jobs) = self.delegation_cancellations.get(&key) {
                for cancellation in jobs { cancellation.store(true, std::sync::atomic::Ordering::Release); }
            }
        }
        let _ = self.suppress_delegation_replies(&BTreeSet::from([(
            target.remote_id.clone(), target.thread.0.clone(),
        )]));
        if let Some(id) = &target.remote_id {
            let panel = self.remotes.iter().find(|panel| panel.remote.id == *id && panel.connected())
                .ok_or("子スレッドの PC に接続できませんでした")?;
            let key = (id.clone(), target.thread.0.clone());
            if !self.child_controls.pending_remote_stops.contains_key(&key) {
                let job = remote_stop_job(panel.agent(), target.thread.clone())?;
                self.child_controls.pending_remote_stops.insert(key, PendingRemoteStop {
                    parent,
                    job: Some(job),
                    last_attempt: Some(panel.polls_finished),
                });
            }
            self.mark_work_split_child_stopping(target.remote_id.as_deref(), &target.thread);
            return Ok(());
        }
        let client = self.child_client(target)?;
        let thread = target.thread.clone();
        let key = Self::child_approval_key(target).0;
        self.start_thread_control(key, thread, client, true, Some(parent))?;
        self.mark_work_split_child_stopping(None, &target.thread);
        Ok(())
    }

    pub(super) fn child_stop_deferred(&self, child: &Child<'_>) -> bool {
        child.target.remote_id.as_ref().is_some_and(|id| {
            self.remotes.iter().find(|panel| panel.remote.id == *id).is_some_and(|panel| {
                !panel.connected() && !panel.panel.thread_info(&child.target.thread.0)
                    .is_some_and(|info| info.status.is_exited())
            })
        })
    }

    pub(super) fn live_child_targets(&self) -> Vec<ChildTarget> {
        self.children()
            .into_iter()
            .filter(|child| child.live() || self.child_stop_deferred(child))
            .map(|child| child.target)
            .collect()
    }

    pub(in crate::root) fn stop_all_children(&mut self) -> Result<(), String> {
        let children = self.live_child_targets();
        if children.is_empty() {
            return Err("実行中の子スレッドはありません".into());
        }
        self.stop_child_group(children)
    }

    fn stop_child_group(&mut self, children: Vec<ChildTarget>) -> Result<(), String> {
        let parent = self.child_parent_key().ok_or("子スレッドが見つかりません")?;
        let targets: BTreeSet<_> = children.iter().map(|target| (target.remote_id.clone(), target.thread.0.clone())).collect();
        let _ = self.suppress_delegation_replies(&targets);
        for target in &children {
            let key = if target.remote_id.is_none() { target.key.clone() } else { Self::child_approval_key(target) };
            let revision = self.delegation_stop_revisions.entry(key.clone()).or_default();
            *revision = revision.wrapping_add(1);
            if let Some(jobs) = self.delegation_cancellations.get(&key) {
                for cancellation in jobs { cancellation.store(true, std::sync::atomic::Ordering::Release); }
            }
        }
        let mut failures = Vec::new();
        let mut deferred = false;
        for target in children {
            if let Some(id) = &target.remote_id {
                if self.remotes.iter().any(|panel| panel.remote.id == *id && !panel.connected()) {
                    self.child_controls.pending_remote_stops.entry((id.clone(), target.thread.0))
                        .or_insert_with(|| PendingRemoteStop { parent: parent.clone(), job: None, last_attempt: None });
                    deferred = true;
                    continue;
                }
            }
            if let Err(error) = self.stop_child(&target) {
                failures.push(error);
            }
        }
        if deferred {
            failures.insert(0, CHILD_STOP_DEFERRED.into());
            return self.thread_failed(Some(parent), failures.join("\n"));
        }
        if failures.is_empty() { Ok(()) } else { Err(failures.join("\n")) }
    }

    #[cfg(test)]
    pub(in crate::root) fn pending_remote_stop_ids(&self) -> BTreeSet<(String, String)> {
        self.child_controls.pending_remote_stops.keys().cloned().collect()
    }

    pub(in crate::root) fn remote_stop_connection_changed(&mut self, id: &str) {
        for ((remote, _), pending) in &mut self.child_controls.pending_remote_stops {
            if remote == id {
                pending.last_attempt = None;
            }
        }
    }

    pub(in crate::root) fn confirm_remote_child_stopped(&mut self, remote: String, thread: ThreadId) {
        if let Some(pending) = self.child_controls.pending_remote_stops.remove(&(remote, thread.0)) {
            self.clear_deferred_stop_notices(BTreeSet::from([pending.parent]));
        }
    }

    pub(in crate::root) fn clear_pending_stops_for_removed_remotes(&mut self) {
        let mut parents = BTreeSet::new();
        self.child_controls.pending_remote_stops.retain(|(id, _), pending| {
            let exists = self.remotes.iter().any(|panel| &panel.remote.id == id);
            if !exists {
                parents.insert(pending.parent.clone());
            }
            exists
        });
        self.clear_deferred_stop_notices(parents);
    }

    fn clear_deferred_stop_notices(&mut self, parents: BTreeSet<ThreadKey>) {
        for parent in parents {
            if self.thread_errors.get(&parent).is_some_and(|error| error == CHILD_STOP_DEFERRED)
                && self.child_controls.pending_remote_stops.values().all(|pending| pending.parent != parent)
            {
                self.thread_errors.remove(&parent);
            }
        }
    }

    pub(in crate::root) fn drive_pending_remote_stops(&mut self) -> bool {
        let mut completed = BTreeSet::new();
        let mut failures = Vec::new();
        let mut deferred = BTreeSet::new();
        self.child_controls.pending_remote_stops.retain(|(id, thread), pending| {
            let panel = self.remotes.iter().find(|panel| panel.remote.id == *id && panel.connected() && panel.has_history);
            if let Some(job) = &pending.job {
                match job.poll() {
                    None => return true,
                    Some(Ok(true)) => {
                        completed.insert(pending.parent.clone());
                        return false;
                    }
                    Some(Err(error)) => {
                        failures.push((pending.parent.clone(), error));
                        return false;
                    }
                    Some(Ok(false)) => {
                        pending.job = None;
                        deferred.insert(pending.parent.clone());
                    }
                }
            }
            let Some(panel) = panel else { return true };
            if pending.last_attempt == Some(panel.polls_finished) {
                return true;
            }
            let id = ThreadId(thread.clone());
            if panel.panel.threads.iter().all(|info| info.thread_id != id || info.status.is_exited()) {
                completed.insert(pending.parent.clone());
                return false;
            }
            match remote_stop_job(panel.agent(), id) {
                Ok(job) => {
                    pending.last_attempt = Some(panel.polls_finished);
                    pending.job = Some(job);
                }

                Err(error) => {
                    failures.push((pending.parent.clone(), error));
                    return false;
                }
            }
            true
        });
        let changed = !completed.is_empty() || !failures.is_empty() || !deferred.is_empty();
        for parent in deferred {
            let _ = self.thread_failed(Some(parent), CHILD_STOP_DEFERRED.into());
        }
        self.clear_deferred_stop_notices(completed);
        for (parent, error) in failures {
            let _ = self.thread_failed(Some(parent), format!("子スレッドを停止できませんでした（{error}）"));
        }
        changed
    }

    pub(in crate::root) fn control_thread_with_children(&mut self, stop: bool) -> Result<(), String> {
        if !stop {
            return self.control_thread_only(false);
        }
        let plan_stop = self.child_parent_key().map_or(Ok(()), |parent| self.stop_work_splits_for_parent(&parent));
        let child_list = self.children();
        let mut targets: BTreeSet<_> = child_list.iter()
            .map(|child| (child.target.remote_id.clone(), child.target.thread.0.clone())).collect();
        if let Some((remote, thread)) = self.selected_remote() {
            targets.insert((Some(remote.remote.id.clone()), thread.0.clone()));
        } else if let Some((thread, _)) = self.local_thread_state(self.list.selected_session()) {
            targets.insert((None, thread.0));
        }
        if let Some(parent) = self.child_parent_key() {
            let stopped_keys = std::iter::once(parent.clone())
                .chain(child_list.iter().map(|child| child.target.key.clone()))
                .chain(self.child_controls.pending_remote_stops.iter().filter(|(_, pending)| pending.parent == parent).map(|((remote, thread), _)| {
                    ThreadKey(format!("@{remote}:{thread}"))
                })).collect::<BTreeSet<_>>();
            for key in stopped_keys {
                let revision = self.delegation_stop_revisions.entry(key.clone()).or_default();
                *revision = revision.wrapping_add(1);
                if let Some(jobs) = self.delegation_cancellations.get(&key) {
                    for cancellation in jobs { cancellation.store(true, std::sync::atomic::Ordering::Release); }
                }
            }
        }
        if let Some(parent) = self.child_parent_key() {
            targets.extend(self.child_controls.pending_remote_stops.iter()
                .filter(|(_, pending)| pending.parent == parent)
                .map(|((remote, thread), _)| (Some(remote.clone()), thread.clone())));
        }
        let suppressed = self.suppress_delegation_replies(&targets);
        let children = self.live_child_targets();
        if children.is_empty() {
            return self.control_thread_only(true).and(suppressed).and(plan_stop);
        }
        let parent_live = if let Some((remote, parent)) = self.selected_remote() {
            remote
                .panel
                .threads
                .iter()
                .any(|info| &info.thread_id == parent && !info.status.is_exited())
        } else {
            self.local_thread_state(self.list.selected_session())
                .is_some_and(|(_, status)| !status.is_exited())
        };
        let parent_result = if parent_live {
            self.control_thread_only(true)
        } else {
            Ok(())
        };
        self.stop_child_group(children).and(parent_result).and(suppressed).and(plan_stop)
    }
}
