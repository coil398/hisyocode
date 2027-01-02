use super::*;

pub(in crate::root) struct ThreadJob<T>(pub(in crate::root) mpsc::Receiver<Result<T, String>>);

impl<T: Send + 'static> ThreadJob<T> {
    pub(in crate::root) fn spawn(
        name: &str, work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<Self, String> {
        Self::spawn_notifying(name, None, work)
    }

    pub(in crate::root) fn spawn_notifying(
        name: &str,
        wakeup: Option<Arc<super::super::terminal_worker::Wakeup>>,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<Self, String> {
        let (done, result) = mpsc::channel();
        std::thread::Builder::new().name(name.into()).spawn(move || {
            let _ = done.send(work());
            if let Some(wakeup) = wakeup {
                wakeup.signal(false);
            }
        }).map_err(|error| error.to_string())?;
        Ok(Self(result))
    }

    pub(in crate::root) fn poll(&self) -> Option<Result<T, String>> {
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("処理結果を受け取れません".into())),
        }
    }
}

pub(in crate::root) struct PendingQueueSend {
    pub(super) item: QueueItem,
    pub(super) job: ThreadJob<QueueDelivery>,
    pub(super) pending: Option<usize>,
}

enum QueueTarget {
    Running(ThreadId),
    Idle(Option<ThreadId>),
    SavedAutoResume(usize),
}

impl RefreshState {
    pub(in crate::root) fn reconnecting(&self, key: &ThreadKey) -> bool {
        self.reconnecting.contains_key(key) || self.waiting_for_wsl.contains_key(key)
    }

    pub(in crate::root) fn queue_item_sending(&self, id: &str) -> bool {
        self.queue_sending.values().any(|send| send.item.id == id)
    }

    pub(in crate::root) fn queue_item_shown_in_transcript(&self, id: &str) -> bool {
        self.queue_sending.values().any(|send| send.item.id == id && send.pending.is_some())
    }
}

impl RootView {
    pub(in crate::root) fn enqueue_scheduled_queue(
        &mut self,
        key: ThreadKey,
        prompt: String,
        at_ms: u64,
        options: hisyocode_core::queue::ScheduledPrompt,
    ) -> Result<(), String> {
        let map_err = |err: &'static str| {
            if err == "queue file" {
                "キューを保存できません".to_string()
            } else {
                err.to_string()
            }
        };
        if let Some(writer) = &self.state_writer {
            let (queue, ()) = writer
                .update_queue(move |queue| queue.enqueue_scheduled(key, &prompt, at_ms, options).map(|_| ()))
                .map_err(map_err)?;
            self.queue = queue;
            return Ok(());
        }
        if !self.desktop_services {
            let (queue, ()) = QueueStore::update(&self.schedule_home(), |queue| {
                queue.enqueue_scheduled(key, &prompt, at_ms, options).map(|_| ())
            })
            .map_err(map_err)?;
            self.queue = queue;
            return Ok(());
        }
        Err("キューを保存できません".into())
    }

    pub(in crate::root) fn external_writer_active_for(&self, key: &ThreadKey) -> bool {
        self.list.external_writers.contains(key)
            || self.list.external_writers.contains(self.active_switch_key(key))
    }

    // The RPC can return while the supervisor still reports Idle. Keep the next
    // prompt in the queue until the turn notification identifies a steer target.
    pub(in crate::root) fn track_codex_turn(&mut self, key: &ThreadKey, text: &str) {
        if self.refresh.agent_job_wakeup.is_some() && key.0.starts_with("codex/")
            && self.active_switch_key(key) == key && parse_slash(text).is_none()
        {
            self.refresh.awaiting_codex_turns.insert(key.clone());
        }
    }

    pub(in crate::root) fn thread_send_pending(&self, key: &ThreadKey) -> bool {
        self.sending_threads.contains_key(key)
            || self.refresh.queue_sending.contains_key(key)
            || self.refresh.awaiting_codex_turns.contains(key)
            || self.queued_local_sends.contains_key(key)
            || self.external_writer_active_for(key)
    }

    pub(in crate::root) fn poll_thread_send(&mut self, key: &ThreadKey) -> Option<bool> {
        if let Some(send) = self.sending_threads.get(key) {
            let result = send.job.poll()?;
            let accepted = result.is_ok();
            let send = self.sending_threads.remove(key).unwrap();
            self.finish_composer_send(key.clone(), send, result);
            self.start_next_queued_local_send(key);
            return Some(accepted);
        }
        let result = self.refresh.queue_sending.get(key)?.job.poll()?;
        let succeeded = result.is_ok();
        let send = self.refresh.queue_sending.remove(key).unwrap();
        if !matches!(result, Ok(QueueDelivery::Sent(_))) {
            self.refresh.awaiting_codex_turns.remove(key);
        }
        if !matches!(result, Ok(QueueDelivery::Sent(_) | QueueDelivery::Steered)) {
            self.remove_pending_prompt(key, send.pending);
        }
        self.finish_queue_delivery(send.item, result);
        self.start_next_queued_local_send(key);
        Some(succeeded)
    }

    pub(in crate::root) fn poll_agent_jobs(&mut self) -> bool {
        let jobs_finished = self.collect_agent_jobs();
        let controls = self.thread_controls.len();
        let controls_finished = self.finish_thread_controls() || self.thread_controls.len() != controls;
        let changed = jobs_finished || controls_finished;
        if changed {
            self.drive_background_queue();
        }
        changed
    }

    // The receiver reports completion even if a worker panics before sending a result.
    pub(super) fn collect_agent_jobs(&mut self) -> bool {
        self.recent_sent_prompts.retain(|_, sent| sent.at.elapsed() < super::super::DUPLICATE_QUEUE_WINDOW);
        let mut keys = self.sending_threads.keys().cloned().collect::<Vec<_>>();
        keys.extend(self.refresh.queue_sending.keys().cloned());
        let mut changed = false;
        for key in keys {
            changed |= self.poll_thread_send(&key).is_some();
        }

        changed |= self.collect_wsl_checks();

        let selected = self.selected_key();
        let hibernated = &mut self.ops.hibernated;
        self.refresh.reconnecting.retain(|key, job| {
            let Some(result) = job.poll() else { return true };
            match result {
                Ok(ResumeAttempt::Connected(_)) => { hibernated.remove(key); }
                Ok(ResumeAttempt::WslTimeout { distro, error }) => {
                    if self.queue.threads.get(key).is_some_and(|queue| !queue.items.is_empty()) {
                        self.refresh.waiting_for_wsl.insert(key.clone(), distro);
                    } else if selected.as_ref() == Some(key) {
                        self.thread_errors.insert(key.clone(), error);
                    }
                }
                Err(error) => {
                    if selected.as_ref() == Some(key) {
                        self.thread_errors.insert(key.clone(), error);
                    }
                    if let Some(item) = self.queue.threads.get(key).and_then(|queue| queue.items.iter().find(|item| {
                        item.front && item.scheduled.is_none()
                            && parse_slash(&item.text).is_none()
                            && self.queue_explicit_front.contains(&(key.clone(), item.id.clone()))
                    }))
                    {
                        self.auto_resume_queue_head.insert(key.clone(), item.id.clone());
                    }
                }
            }
            changed = true;
            false
        });
        self.start_project_runner_after_resume();

        changed
    }

    // The probe never owns a prompt. Recheck edits, removals and holds on the UI thread.
    fn collect_wsl_checks(&mut self) -> bool {
        let mut changed = false;
        let mut finished = Vec::new();
        self.refresh.wsl_checks.retain(|distro, job| {
            let Some(result) = job.poll() else { return true };
            if !matches!(result, Ok(false)) {
                self.refresh.waiting_for_wsl.retain(|key, waiting| {
                    if waiting != distro { return true; }
                    finished.push((key.clone(), result.clone()));
                    false
                });
            }
            changed = true;
            false
        });
        for (key, result) in finished {
            let Some(item) = self.next_queued_prompt(&key, ThreadState::Idle) else { continue };
            if let Err(error) = result {
                self.finish_queue_delivery(item, Err(error));
            } else if parse_slash(&item.text).is_none() {
                self.auto_resume_queue_head.insert(key, item.id);
            }
        }
        changed
    }

    fn start_wsl_check(&mut self, distro: String) -> Result<(), String> {
        let target = distro.clone();
        let job = ThreadJob::spawn_notifying("queue.wsl", self.refresh.agent_job_wakeup(), move || {
            let started = Instant::now();
            let ready = hisyocode_core::agent::location::wsl_responding(&target)
                .map_err(|error| error.to_string())?;
            if !ready {
                std::thread::sleep(Duration::from_secs(1).saturating_sub(started.elapsed()));
            }
            Ok(ready)
        })?;
        self.refresh.wsl_checks.insert(distro, job);
        Ok(())
    }

    pub(super) fn update_auto_resumes(&mut self, now_ms: u64) -> bool {
        let mut changed = false;
        let mut scheduled = Vec::new();
        for session in &self.list.sessions {
            let Some(completed_at_ms) = session_list::usage_limit_completed_at(session)
                .filter(|&completed_at_ms| completed_at_ms >= self.started_at_ms)
            else { continue };
            let key = ThreadKey::of(session);
            if threads::is_deleted(self.sidebar.store.threads.get(&key))
                || self.queue.auto_resume.get(&key).is_some_and(|entry| entry.completed_at_ms == completed_at_ms)
                || self.auto_resume_finished.contains(&(key.clone(), completed_at_ms))
            {
                continue;
            }
            let reset_at_ms = self.local_thread_limit(session).and_then(|limit| {
                limit.snapshot.windows.iter()
                    .filter(|window| window.used_percent >= 100.0)
                    .filter_map(|window| window.resets_at_ms)
                    .filter(|&reset| reset > completed_at_ms)
                    .max()
            });
            let message_reset_at_ms = session.turns.last()
                .and_then(|turn| turn.items.iter().rev().find_map(|item| match item {
                    TurnItem::Error { class: ErrorClass::UsageLimit, message } => Some(message),
                    _ => None,
                }))
                .and_then(|message| hisyocode_core::providers::limit_actions::reset_from_message(message))
                .filter(|&reset| reset > completed_at_ms);
            let (reset_at_ms, estimated) = match reset_at_ms.or(message_reset_at_ms) {
                Some(reset_at_ms) => (reset_at_ms, false),
                None if now_ms < completed_at_ms.saturating_add(60_000) => continue,
                None => (completed_at_ms.saturating_add(29 * 60_000), true),
            };
            hisyocode_core::dlog::kv("queue.auto_resume", &[
                ("thread", &key.0), ("completed_at_ms", &completed_at_ms.to_string()),
                ("reset_at_ms", &reset_at_ms.to_string()),
                ("estimated", if estimated { "true" } else { "false" }), ("result", "scheduled"),
            ]);
            scheduled.push((key, AutoResume { completed_at_ms, reset_at_ms, cancelled: false, estimated }));
        }
        if !scheduled.is_empty() {
            changed = self.update_queue(move |queue| {
                queue.auto_resume.extend(scheduled.clone());
                Ok(())
            }).is_ok();
        }

        let due: Vec<_> = self.queue.auto_resume.iter()
            .filter(|(key, entry)| {
                if self.refresh.owned_previews.contains_key(*key) {
                    return false;
                }
                now_ms >= entry.resume_at_ms()
                    // A successful later turn proves that the old limit reservation
                    // no longer describes this thread. Retire it before dispatching
                    // the queue, even when its recorded reset is still in the future.
                    || self.list.index_of(key).and_then(|index| self.list.sessions[index].turns.last())
                        .is_some_and(|turn| turn.status == TurnStatus::Completed
                            && turn.completed_at.is_some_and(|at| at > entry.completed_at_ms))
            })
            .map(|(key, entry)| (key.clone(), *entry))
            .collect();
        for (key, entry) in due {
            let session = self.list.index_of(&key).map(|index| &self.list.sessions[index]);
            let disposition = if entry.cancelled {
                Some("expired_cancelled")
            } else if session.is_none() && self.desktop_services && self.refresh.revision == 0 {
                continue;
            } else if session.and_then(session_list::usage_limit_completed_at) != Some(entry.completed_at_ms)
                || threads::is_deleted(self.sidebar.store.threads.get(&key))
            {
                Some("turn_changed")
            } else if self.thread_send_pending(&key) || self.recent_sent_prompts.contains_key(&key)
                || self.local_thread_state(session).is_some_and(|(_, status)| queue_thread_busy(status))
            {
                // 手動送信の結果が一覧のターンに反映されるまで待つ。
                continue;
            } else {
                None
            };
            if self.state_writer.as_ref().is_some_and(|writer| !writer.can_write_queue()) {
                continue;
            }
            let queue_key = key.clone();
            let mut created_item = None;
            let mut resumed = false;
            let (id, result) = if let Some(disposition) = disposition {
                (None, disposition)
            } else {
                let existing = self.queue.threads.get(&queue_key).and_then(|thread| thread.items.first().cloned());
                let (id, result) = if let Some(head) = existing {
                    (head.id, "queued_prompt")
                } else {
                    let Ok(item) = self.queue.enqueue(queue_key.clone(), "続き", now_ms) else { continue };
                    let id = item.id.clone();
                    created_item = Some(item);
                    (id, "queued_continue")
                };
                self.queue.resume(&queue_key);
                resumed = true;
                (Some(id), result)
            };
            self.queue.auto_resume.remove(&queue_key);
            if let Some(writer) = &self.state_writer {
                let persist_key = queue_key;
                if let Err(error) = writer.persist_queue_async(move |queue| {
                    if let Some(item) = created_item {
                        queue.insert_item(item)?;
                    }
                    if resumed {
                        queue.resume(&persist_key);
                    }
                    if queue.auto_resume.get(&persist_key)
                        .is_some_and(|current| current.completed_at_ms == entry.completed_at_ms)
                    {
                        queue.auto_resume.remove(&persist_key);
                    }
                    Ok(())
                }, self.refresh.agent_job_wakeup()) {
                    hisyocode_core::dlog::err("queue.update", error);
                }
            }
            if let Some(id) = id {
                self.auto_resume_queue_head.insert(key.clone(), id);
            }
            hisyocode_core::dlog::kv("queue.auto_resume", &[
                ("thread", &key.0), ("completed_at_ms", &entry.completed_at_ms.to_string()), ("result", result),
            ]);
            self.auto_resume_finished.insert((key, entry.completed_at_ms));
            changed = true;
        }
        changed
    }

    pub(in crate::root) fn finish_auto_resume_after_fallback(&mut self, key: &ThreadKey, completed_at_ms: u64) {
        if self.queue.auto_resume.get(key)
            .is_some_and(|entry| entry.completed_at_ms == completed_at_ms)
        {
            self.queue.auto_resume.remove(key);
        }
        self.auto_resume_finished.insert((key.clone(), completed_at_ms));
        if let Some(writer) = &self.state_writer {
            let key = key.clone();
            if let Err(error) = writer.persist_queue_async(move |queue| {
                if queue.auto_resume.get(&key)
                    .is_some_and(|entry| entry.completed_at_ms == completed_at_ms)
                {
                    queue.auto_resume.remove(&key);
                }
                Ok(())
            }, self.refresh.agent_job_wakeup()) {
                hisyocode_core::dlog::err("queue.update", error);
            }
        }
        hisyocode_core::dlog::kv("queue.auto_resume", &[
            ("thread", &key.0), ("completed_at_ms", &completed_at_ms.to_string()), ("result", "switched"),
        ]);
    }

    pub(in crate::root) fn flush_queue_background(&mut self, cx: &mut Context<Self>) {
        // A poll that finished a job already drove the queue.
        if self.poll_agent_jobs() || self.drive_background_queue() {
            cx.notify();
        }
    }

    fn drive_background_queue(&mut self) -> bool {
        let _span = ui_diagnostics::span("queue.flush");
        let mut changed = self.update_auto_resumes(self.sidebar.now_ms);
        self.refresh.queue_flush_skips.retain(|key, (id, _)| {
            self.queue.threads.get(key).and_then(|queue| queue.items.first())
                .is_some_and(|item| &item.id == id)
        });
        if self.queue.threads.is_empty() {
            return changed;
        }
        let selected = self.queue_key();
        let mut keys = selected.iter().cloned().collect::<Vec<_>>();
        keys.extend(self.queue.threads.keys().filter(|key| Some(*key) != selected.as_ref()).cloned());
        for key in keys {
            if !matches!(self.try_start_queue_send(&key), Ok(false)) {
                changed = true;
            }
        }
        changed
    }

    #[cfg(test)]
    pub(in crate::root) fn queue_skip_reason(&self, key: &ThreadKey) -> Option<&'static str> {
        self.refresh.queue_flush_skips.get(key).map(|(_, reason)| *reason)
    }

    fn queue_target(&self, item: &QueueItem) -> Result<(QueueTarget, Option<LocalSendTarget>), &'static str> {
        let key = &item.thread;
        if self.queue.auto_resume.get(key).is_some_and(|entry| self.sidebar.now_ms < entry.resume_at_ms())
            && self.queue_send_now_item.get(key) != Some(&item.id)
        {
            return Err("usage_limit");
        }
        if self.project_git.switching {
            return Err("branch_switch");
        }
        if self.refresh.reconnecting.contains_key(key) {
            return Err("reconnecting");
        }
        if self.fresh_launch_waiting(key) {
            return Err("starting");
        }
        if threads::is_deleted(self.sidebar.store.threads.get(key)) {
            return Err("deleted");
        }
        if item.scheduled.is_some()
            && (!self.local_thread_accepts_send(key) || !self.local_thread_accepts_send(self.active_switch_key(key)))
        {
            return Err("external");
        }
        if self.refresh.owned_previews.contains_key(key)
            && self.queue_send_now_item.get(key) != Some(&item.id)
            && (item.scheduled.is_some() || self.auto_resume_queue_head.get(key) == Some(&item.id))
        {
            return Err("session_missing");
        }
        if self.thread_send_pending(key) {
            return Err("send_in_flight");
        }
        let index = self.list.index_of(key).ok_or("session_missing")?;
        let session = &self.list.sessions[index];
        let live = self.local_thread_state(Some(session));
        let id = live.as_ref().map_or(session.id.0.as_str(), |(id, _)| id.0.as_str());
        if self.thread_controls.keys().any(|(thread, _)| thread == id) {
            return Err("thread_control");
        }
        let selected = self.queue_key().as_ref() == Some(key);
        if let Some(pending) = self.pending_provider_switch_for(key)
            .filter(|_| item.scheduled.is_some() || parse_slash(&item.text).is_none())
        {
            let active = self.active_switch_session(session);
            let busy = live.as_ref().map_or_else(
                || !active.pending_approvals.is_empty()
                    || matches!(session_list::last_turn_status(active), TurnStatus::Running | TurnStatus::WaitingApproval),
                |(_, status)| matches!(status, SessionStatus::Running | SessionStatus::WaitingApproval),
            );
            if busy {
                return Err("switch_waiting_for_idle");
            }
            let target = self.provider_switch_target(session, pending).map_err(|_| "switch_target_unavailable")?;
            return Ok((QueueTarget::Idle(None), Some(target)));
        }
        let target = match live {
            Some((_, status)) if queue_thread_busy(status) && item.scheduled.is_some() => return Err("scheduled_waiting_for_idle"),
            Some((id, status)) if queue_thread_busy(status) => QueueTarget::Running(id),
            Some((id, SessionStatus::Idle)) => QueueTarget::Idle(Some(id)),
            None if selected && self.is_selected_busy() => return Err("history_busy"),
            None | Some((_, SessionStatus::Exited { .. })) if item.scheduled.is_some()
                || self.auto_resume_queue_head.get(key) == Some(&item.id)
                || self.external_resume_queue_head.get(key) == Some(&item.id) => {
                let active = self.active_switch_session(session);
                if item.scheduled.is_some() && ThreadKey::of(active) != *self.active_switch_key(key) {
                    return Err("session_missing");
                }
                if schedule_ui::schedule_session_busy(active) {
                    return Err("history_busy");
                }
                QueueTarget::SavedAutoResume(index)
            }
            _ if !selected => return Err("disconnected_unselected"),
            _ => QueueTarget::Idle(None),
        };
        Ok((target, None))
    }

    pub(in crate::root) fn try_start_queue_send(&mut self, key: &ThreadKey) -> Result<bool, String> {
        if self.external_writer_active_for(key) || self.refresh.queue_sending.contains_key(key) {
            return Ok(false);
        }
        let Some(mut item) = self.next_queued_prompt(key, ThreadState::Idle) else {
            self.refresh.queue_flush_skips.remove(key);
            if self.queue.threads.get(key).is_none_or(|queue| queue.items.is_empty() || queue.held) {
                self.refresh.waiting_for_wsl.remove(key);
            }
            return Ok(false);
        };
        if let Some(distro) = self.refresh.waiting_for_wsl.get(key) {
            let Some(index) = self.list.index_of(key) else { return Ok(false) };
            if threads::is_deleted(self.sidebar.store.threads.get(key)) {
                self.refresh.waiting_for_wsl.remove(key);
                return Ok(false);
            }
            if self.local_thread_state(self.list.sessions.get(index))
                .is_some_and(|(_, status)| !status.is_exited())
            {
                self.refresh.waiting_for_wsl.remove(key);
            } else {
                if !self.refresh.wsl_checks.contains_key(distro) {
                    if let Err(error) = self.start_wsl_check(distro.clone()) {
                        self.refresh.waiting_for_wsl.remove(key);
                        self.finish_queue_delivery(item, Err(error.clone()));
                        return Err(error);
                    }
                }
                return Ok(false);
            }
        }
        let target = self.live.supervisor_handle().ok_or("supervisor_missing")
            .and_then(|supervisor| self.queue_target(&item).map(|target| (supervisor, target)));
        let (supervisor, (target, switch_target)) = match target {
            Ok(target) => {
                self.refresh.queue_flush_skips.remove(key);
                target
            }
            Err(reason) => {
                let state = (item.id, reason);
                if self.refresh.queue_flush_skips.get(key) != Some(&state) {
                    hisyocode_core::dlog::kv("queue.flush", &[
                        ("thread", &key.0), ("item", &state.0), ("reason", reason),
                    ]);
                    self.refresh.queue_flush_skips.insert(key.clone(), state);
                }
                return Ok(false);
            }
        };
        let force_interrupt = self.queue_interrupt_item.get(key) == Some(&item.id);

        let busy_item = self.next_queued_prompt(key, ThreadState::Busy);
        if let QueueTarget::Running(thread) = &target {
            if busy_item.is_none() {
                return Ok(false);
            }
            // This display state is only a scheduling hint. The worker rechecks at delivery.
            if !force_interrupt && !supervisor.thread_capabilities(thread)
                .is_some_and(|caps| caps.steer || caps.mid_turn_prompt)
            {
                return Ok(false);
            }
        }

        if self.external_resume_queue_head.get(key) == Some(&item.id) {
            if let Some(writer) = &self.state_writer {
                let check_key = key.clone();
                let check_id = item.id.clone();
                let expected_id = check_id.clone();
                let (latest, still_queued) = writer.update_queue(move |queue| Ok(
                    queue.next_to_send(&check_key, ThreadState::Idle).filter(|saved| saved.id == expected_id)
                )).map_err(str::to_owned)?;
                self.queue = latest;
                let Some(saved) = still_queued else {
                    self.external_resume_queue_head.remove(key);
                    if self.queue_selected.as_ref() == Some(&check_id) {
                        self.queue_selected = None;
                    }
                    return Ok(false);
                };
                item = saved;
            }
        }

        let starts_turn = !force_interrupt && switch_target.is_none() && !matches!(target, QueueTarget::Running(_));
        let (job, pending) = match target {
            QueueTarget::Running(thread) | QueueTarget::Idle(Some(thread)) if force_interrupt => {
                let job_item = item.clone();
                (ThreadJob::spawn_notifying("queue.force", self.refresh.agent_job_wakeup(), move || {
                    force_queued_prompt(&supervisor, &thread, &job_item, QueueSendAction::Interrupt)
                }), None)
            }
            target => {
                let running = matches!(target, QueueTarget::Running(_));
                let busy_allowed = busy_item.as_ref().is_some_and(|next| next.id == item.id);
                let scheduled_send = item.scheduled.is_some();
                let target = switch_target.map_or_else(|| match target {
                    QueueTarget::Running(thread) | QueueTarget::Idle(Some(thread)) => {
                        Ok(self.active_send_target(self.active_switch_key(key), thread))
                    }
                    QueueTarget::Idle(None) => self.local_send_target(&item.text, scheduled_send),
                    QueueTarget::SavedAutoResume(index) => Ok(self.saved_send_target(&self.list.sessions[index])),
                }, Ok);
                let pending = self.show_pending_prompt(key, &item.text, &item.images, item.front);
                let job = target.and_then(|target| {
                    let client = self.live.client();
                    let mut options = self.thread_turn_options(&item.thread);
                    let mut target = target;
                    if let Some(scheduled) = &item.scheduled {
                        options = TurnOptions::default();
                        let scheduled_options = |provider| schedule_ui::schedule_options(
                            scheduled.provider.as_ref(),
                            provider,
                            scheduled.model.clone(),
                            scheduled.permission.clone(),
                        );
                        match &mut target {
                            LocalSendTarget::Saved { session, permission, .. } => {
                                let provider = ProviderId(session_list::runtime_name(&session.agent).to_owned());
                                (options.model, *permission) = scheduled_options(&provider);
                            }
                            LocalSendTarget::Active { .. } => {}
                            LocalSendTarget::SwitchProvider { pending, params, .. } => {
                                let provider = ProviderId(pending.provider.clone());
                                let (model, permission) = scheduled_options(&provider);
                                params.model = model.or_else(|| params.model.clone());
                                params.permission_mode = permission;
                            }
                        }
                    }
                    options.send_id = self.track_pending_send(key, pending);
                    let session = if self.selected_key().as_ref() == Some(key) {
                        self.list.selected_session()
                    } else {
                        self.list.index_of(key).and_then(|index| self.list.sessions.get(index))
                    };
                    let execution_thread = session.map(|session| ThreadId(self.active_switch_thread_id(session).to_owned()));
                    let session = session.map(|session| self.active_switch_session(session));
                    let cutoff = if running { None } else { self.cache_compact_cutoff(session, &item.text) };
                    let (text, images) = (item.text.clone(), item.images.clone());
                    let scheduled = item.scheduled.clone();
                    ThreadJob::spawn_notifying("queue.send", self.refresh.agent_job_wakeup(), move || {
                        use hisyocode_core::agent::{QueuedTurnAction, QueuedTurnOutcome};
                        let mut cutoff = cutoff;
                        if let LocalSendTarget::Active { thread, .. } = &target {
                            let action = if busy_allowed && !scheduled_send {
                                QueuedTurnAction::SendWhileBusy
                            } else {
                                QueuedTurnAction::Wait
                            };
                            let parts = LivePanel::prompt_parts(&text, &images);
                            match supervisor.act_on_queued_turn(thread, action, &parts).map_err(|error| error.to_string())? {
                                QueuedTurnOutcome::Idle => {}
                                QueuedTurnOutcome::SendWhileBusy => { cutoff = None; }
                                QueuedTurnOutcome::Steered => return Ok(QueueDelivery::Steered),
                                QueuedTurnOutcome::Deferred | QueuedTurnOutcome::Inactive => {
                                    return Ok(QueueDelivery::Deferred);
                                }
                                QueuedTurnOutcome::Interrupted => unreachable!("queue delivery did not request interruption"),
                            }
                            if let Some(scheduled) = scheduled {
                                let (provider, params, _) = supervisor.start_meta_current(thread)
                                    .map_err(|error| error.to_string())?.ok_or("送り先の会話を開けませんでした")?;
                                let (model, permission) = schedule_ui::schedule_options(
                                    scheduled.provider.as_ref(), &provider, scheduled.model, scheduled.permission,
                                );
                                options.model = model;
                                if params.permission_mode != permission
                                    || hisyocode_core::providers::mode_filter::declared_for(provider.as_str()).is_some()
                                {
                                    options.permission_mode = Some(permission);
                                }
                            }
                        } else if let Some(thread) = execution_thread {
                            let state = supervisor.act_on_queued_turn(&thread, QueuedTurnAction::Wait, &[])
                                .map_err(|error| error.to_string())?;
                            let ready = match target {
                                LocalSendTarget::Saved { .. } => state == QueuedTurnOutcome::Inactive,
                                LocalSendTarget::SwitchProvider { .. } => {
                                    matches!(state, QueuedTurnOutcome::Idle | QueuedTurnOutcome::Inactive)
                                }
                                LocalSendTarget::Active { .. } => unreachable!("active delivery was handled above"),
                            };
                            if !ready {
                                return Ok(QueueDelivery::Deferred);
                            }
                        }
                        target.send(client.as_ref(), &text, &images, options, cutoff, "queue_send", scheduled_send)
                            .map(|attempt| match attempt {
                                ResumeAttempt::Connected((_, error)) => QueueDelivery::Sent(error),
                                ResumeAttempt::WslTimeout { distro, .. } => QueueDelivery::WaitingForWsl(distro),
                            })
                    })
                });
                (job, pending)
            }
        };
        match job {
            Ok(job) => {
                if starts_turn {
                    self.track_codex_turn(key, &item.text);
                }
                self.refresh.queue_sending.insert(key.clone(), PendingQueueSend { item, job, pending });
                Ok(true)
            }
            Err(error) => {
                self.remove_pending_prompt(key, pending);
                self.finish_queue_delivery(item, Err(error.clone()));
                Err(error)
            }
        }
    }
}

#[cfg(test)]
pub(in crate::root) fn wait_agent_jobs(root: &mut RootView) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(3);
    while !root.sending_threads.is_empty() || !root.refresh.reconnecting.is_empty()
        || !root.refresh.queue_sending.is_empty() || !root.queued_local_sends.is_empty()
    {
        // Tests can inspect completed jobs before explicitly driving the next queue item.
        root.collect_agent_jobs();
        assert!(Instant::now() < deadline, "agent job did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
}
