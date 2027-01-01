use super::*;

impl QueueSendAction {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Send => "今すぐ送る",
            Self::SendWhenReady => "今すぐ送る",
            Self::Wait => "送信を予約",
            Self::Steer => "作業中に送る",
            Self::Interrupt => "中断して送る",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Send => "この文をすぐ送ります",
            Self::SendWhenReady => "開始または接続後すぐ送ります",
            Self::Wait => "送れるようになったら、ほかのキューより先にこの文を送ります",
            Self::Steer => "作業を止めずに、進行中のターンへこの文を足します",
            Self::Interrupt => "進行中の作業を止めてから、この文を送ります",
        }
    }

    fn acts_on_running_turn(self) -> bool {
        matches!(self, Self::Steer | Self::Interrupt)
    }
}

pub(in crate::root) fn queue_thread_busy(status: SessionStatus) -> bool {
    matches!(status, SessionStatus::Running | SessionStatus::WaitingApproval)
}

/// 作業中に送った文をアダプタが預かって同じターンへ取り込み、steer は持たないプロバイダーか。
fn queue_mid_turn_prompt(supervisor: &hisyocode_core::agent::Supervisor, thread: &ThreadId) -> bool {
    supervisor.list().iter().find(|info| &info.thread_id == thread)
        .and_then(|info| supervisor.provider_capabilities(&info.provider))
        .is_some_and(|caps| caps.mid_turn_prompt && !caps.steer)
}

pub(in crate::root) fn force_queued_prompt(
    supervisor: &hisyocode_core::agent::Supervisor, thread: &ThreadId, item: &QueueItem,
    action: QueueSendAction,
) -> Result<QueueDelivery, String> {
    use hisyocode_core::agent::{QueuedTurnAction, QueuedTurnOutcome};
    let action = match action {
        QueueSendAction::Steer => QueuedTurnAction::SendWhileBusy,
        QueueSendAction::Interrupt => QueuedTurnAction::Interrupt,
        QueueSendAction::Send | QueueSendAction::SendWhenReady | QueueSendAction::Wait => return Ok(QueueDelivery::Ready),
    };
    let parts = LivePanel::prompt_parts(&item.text, &item.images);
    match supervisor.act_on_queued_turn(thread, action, &parts).map_err(|error| error.to_string())? {
        QueuedTurnOutcome::Idle | QueuedTurnOutcome::Inactive => Ok(QueueDelivery::Ready),
        QueuedTurnOutcome::Steered => Ok(QueueDelivery::Steered),
        QueuedTurnOutcome::Interrupted => Ok(QueueDelivery::Interrupted),
        QueuedTurnOutcome::Deferred | QueuedTurnOutcome::SendWhileBusy => Ok(QueueDelivery::Deferred),
    }
}

#[derive(Clone, Copy)]
pub(in crate::root) enum GoalAction {
    Pause,
    Resume,
    Clear,
}

impl GoalAction {
    pub(in crate::root) fn from_slash(text: &str) -> Option<Self> {
        match parse_slash(text)? {
            SlashOp::GoalPause => Some(Self::Pause),
            SlashOp::GoalResume => Some(Self::Resume),
            SlashOp::GoalClear => Some(Self::Clear),
            _ => None,
        }
    }
}

impl RootView {
    pub(in crate::root) fn local_thread_state(&self, session: Option<&Session>) -> Option<(ThreadId, SessionStatus)> {
        let supervisor = self.conversation_supervisor();
        if let (Some(supervisor), Some(session)) = (&supervisor, session) {
            let thread = ThreadId(self.active_switch_thread_id(session).to_owned());
            if let Some(status) = supervisor.status(&thread) {
                return Some((thread, status));
            }
        }
        let current = session.map_or_else(
            || self.live.selected_thread(),
            |session| self.live.thread_info(self.active_switch_thread_id(session)),
        )?;
        let status = match supervisor {
            Some(supervisor) => supervisor.status(&current.thread_id)?,
            None => current.status,
        };
        Some((current.thread_id.clone(), status))
    }

    pub(in crate::root) fn is_selected_busy(&self) -> bool {
        if self.selected_key().is_some_and(|key| self.thread_send_pending(&key) || self.fresh_launch_waiting(&key)) {
            return true;
        }
        let session = self.list.selected_session();
        if let Some((_, status)) = self.local_thread_state(session) {
            return queue_thread_busy(status);
        }
        let Some(session) = session.map(|session| self.active_switch_session(session)) else {
            return false;
        };
        if !session.pending_approvals.is_empty() {
            return true;
        }
        matches!(
            session_list::last_turn_status(session),
            TurnStatus::Running | TurnStatus::WaitingApproval
        )
    }

    pub(in crate::root) fn enqueue_draft(&mut self, text: &str, images: Vec<std::path::PathBuf>) -> Result<bool, String> {
        self.enqueue_draft_at(text, images, false)
    }

    /// `front` は作業中でもキューの先頭から送る。
    pub(in crate::root) fn enqueue_draft_at(&mut self, text: &str, images: Vec<std::path::PathBuf>, front: bool) -> Result<bool, String> {
        let _span = ui_diagnostics::span("queue.enqueue");
        let key = self.queue_key().ok_or_else(|| "未選択".to_string())?;
        if !text.trim().is_empty() && self.recent_sent_prompts.get(&key).is_some_and(|sent| {
            sent.at.elapsed() < DUPLICATE_QUEUE_WINDOW && sent.text.trim() == text.trim()
        }) {
            hisyocode_core::dlog::kv("queue.enqueue.skip", &[
                ("thread", &key.0), ("reason", "recent_send"),
            ]);
            return Ok(false);
        }
        let external_writer = self.external_writer_active_for(&key);
        let now = self.sidebar.now_ms;
        let text = text.to_owned();
        let item = self.enqueue_queue_prompt_with_front(key.clone(), &text, images, now, front)?;
        if external_writer {
            self.external_resume_queue_head.entry(key).or_insert_with(|| item.id.clone());
        }
        self.composer.take_sent()?;
        self.queue_selected = Some(item.id);
        Ok(true)
    }

    pub(crate) fn enqueue_queue_prompt(
        &mut self,
        key: ThreadKey,
        text: &str,
        images: Vec<std::path::PathBuf>,
        now: u64,
    ) -> Result<QueueItem, &'static str> {
        self.enqueue_queue_prompt_with_front(key, text, images, now, false)
    }

    pub(crate) fn enqueue_queue_prompt_with_front(
        &mut self,
        key: ThreadKey,
        text: &str,
        images: Vec<std::path::PathBuf>,
        now: u64,
        front: bool,
    ) -> Result<QueueItem, &'static str> {
        let _span = ui_diagnostics::span("queue.save");
        if let Some(writer) = &self.state_writer {
            if !writer.can_write_queue() {
                hisyocode_core::dlog::err("queue.update", "キューを保存できません");
                return Err("キューを保存できません");
            }
        }
        let mut item = self.queue.enqueue_prompt(key.clone(), text, images, now)?;
        if front {
            self.queue.send_next(&item.id)?;
            item.front = true;
            self.queue_explicit_front.insert((key.clone(), item.id.clone()));
        }
        if let Some(writer) = &self.state_writer {
            let persisted = item.clone();
            if let Err(error) = writer.persist_queue_async(
                move |queue| queue.insert_item(persisted),
                self.refresh.agent_job_wakeup(),
            ) {
                hisyocode_core::dlog::err("queue.update", error);
            }
        }
        Ok(item)
    }

    pub(in crate::root) fn update_queue<T: Send + 'static>(
        &mut self,
        apply: impl Fn(&mut QueueStore) -> Result<T, &'static str> + Send + 'static,
    ) -> Result<T, &'static str> {
        let _span = ui_diagnostics::span("queue.save");
        if let Some(writer) = &self.state_writer {
            if !writer.can_write_queue() {
                hisyocode_core::dlog::err("queue.update", "キューを保存できません");
                return Err("キューを保存できません");
            }
            let result = apply(&mut self.queue)?;
            if let Err(error) = writer.persist_queue_async(
                move |queue| apply(queue).map(|_| ()),
                self.refresh.agent_job_wakeup(),
            ) {
                hisyocode_core::dlog::err("queue.update", error);
            }
            Ok(result)
        } else {
            apply(&mut self.queue)
        }
    }

    pub(crate) fn cancel_auto_resume(&mut self, key: &ThreadKey, completed_at_ms: u64) -> bool {
        if !self.queue.auto_resume.get(key)
            .is_some_and(|entry| entry.completed_at_ms == completed_at_ms && !entry.cancelled)
        {
            return false;
        }
        let queue_key = key.clone();
        let cancelled = self.update_queue(move |queue| {
            let Some(reservation) = queue.auto_resume.get_mut(&queue_key)
                .filter(|reservation| reservation.completed_at_ms == completed_at_ms && !reservation.cancelled)
            else { return Ok(false) };
            reservation.cancelled = true;
            Ok(true)
        }).unwrap_or(false);
        if cancelled {
            hisyocode_core::dlog::kv("queue.auto_resume", &[
                ("thread", &key.0), ("completed_at_ms", &completed_at_ms.to_string()), ("result", "cancelled"),
            ]);
        }
        cancelled
    }

    pub(in crate::root) fn queue_key(&self) -> Option<ThreadKey> {
        if self.new_thread.open || self.displaying_hermes() || self.displaying_web_plugin() {
            return None;
        }
        self.selected_remote().map(|(remote, thread)| remote.key(thread)).or_else(|| self.selected_key())
    }

    pub(in crate::root) fn auto_resume_banner(&self, key: &ThreadKey, session: &Session) -> Option<&AutoResume> {
        if self.remote_selected.is_some() {
            return None;
        }
        self.queue.auto_resume.get(key).filter(|entry| {
            session_list::usage_limit_completed_at(session) == Some(entry.completed_at_ms)
        })
    }

    pub(in crate::root) fn queue_items(&self) -> &[hisyocode_core::queue::QueueItem] {
        self.queue_key().and_then(|key| self.queue.threads.get(&key))
            .map_or(&[], |queue| queue.items.as_slice())
    }

    pub(in crate::root) fn selected_queue_item(&self) -> Result<&QueueItem, &'static str> {
        let items = self.queue_items();
        let item = self.queue_selected.as_ref().and_then(|id| items.iter().find(|item| &item.id == id))
            .or_else(|| items.first()).ok_or("キューに項目がありません")?;
        if self.refresh.queue_item_sending(&item.id) {
            return Err("送信中");
        }
        Ok(item)
    }

    fn selected_queue_id(&self) -> Result<String, String> {
        Ok(self.selected_queue_item()?.id.clone())
    }

    pub(in crate::root) fn queue_hold(&mut self, held: bool) -> Result<(), String> {
        let key = self.queue_key().ok_or_else(|| "未選択".to_string())?;
        let queue_key = key.clone();
        self.update_queue(move |queue| {
            if held {
                queue.hold(&queue_key);
            } else {
                queue.resume(&queue_key);
            }
            Ok(())
        })?;
        self.queue_send_now_item.remove(&key);
        self.queue_interrupt_item.remove(&key);
        if held {
            self.queue_explicit_front.retain(|(thread, _)| thread != &key);
            self.refresh.waiting_for_wsl.remove(&key);
        }
        if !held && !self.desktop_services {
            self.flush_queue();
        }
        Ok(())
    }

    pub(in crate::root) fn resume_queue(&mut self, key: &ThreadKey) -> Result<(), &'static str> {
        let key = key.clone();
        self.update_queue(move |queue| {
            queue.resume(&key);
            Ok(())
        })
    }

    pub(in crate::root) fn queue_remove(&mut self) -> Result<(), String> {
        let id = self.selected_queue_id()?;
        self.remove_queue_item(&id)?;
        self.queue_selected = None;
        Ok(())
    }

    pub(in crate::root) fn remove_queue_item(&mut self, id: &str) -> Result<(), String> {
        let queue_id = id.to_owned();
        let item = self.update_queue(move |queue| queue.remove(&queue_id))?;
        if !self.queue.threads.contains_key(&item.thread) {
            self.refresh.waiting_for_wsl.remove(&item.thread);
        }
        if self.queue_send_now_item.get(&item.thread).is_some_and(|selected| selected == id) {
            self.queue_send_now_item.remove(&item.thread);
        }
        self.queue_explicit_front.remove(&(item.thread.clone(), id.to_owned()));
        if self.queue_interrupt_item.get(&item.thread).is_some_and(|selected| selected == id) {
            self.queue_interrupt_item.remove(&item.thread);
        }
        if self.auto_resume_queue_head.get(&item.thread).is_some_and(|head| head == id) {
            self.auto_resume_queue_head.remove(&item.thread);
        }
        if self.external_resume_queue_head.get(&item.thread).is_some_and(|head| head == id) {
            self.external_resume_queue_head.remove(&item.thread);
        }
        if self.queue_editing.as_ref().is_some_and(|edit| edit.id == id) {
            self.cancel_queue_edit();
        }
        if self.queue_selected.as_deref() == Some(id) {
            self.queue_selected = None;
        }
        Ok(())
    }

    pub(in crate::root) fn queue_move(&mut self, delta: i32) -> Result<(), String> {
        let id = self.selected_queue_id()?;
        self.update_queue(move |queue| {
            if delta < 0 { queue.move_up(&id) } else { queue.move_down(&id) }
        })?;
        Ok(())
    }

    pub(in crate::root) fn queue_edit(&mut self) -> Result<(), String> {
        let id = self.selected_queue_id()?;
        let item = self
            .queue_items()
            .iter()
            .find(|item| item.id == id)
            .cloned()
            .ok_or_else(|| "キューに項目がありません".to_string())?;
        if self.queue_editing.as_ref().is_some_and(|edit| edit.id == id) {
            self.focus_composer();
            return Ok(());
        }
        self.cancel_queue_edit();
        let previous_was_secret = self.composer_secret() || self.text_input.composer_secret.get();
        let previous = PromptStash {
            draft: std::mem::take(&mut self.composer.draft),
            attachments: std::mem::take(&mut self.composer.attachments),
        };
        self.composer.set_draft(item.text);
        self.composer.attachments = item.images.into_iter().map(|path| {
            let meta = path.metadata().ok();
            let is_dir = meta.as_ref().is_some_and(|meta| meta.is_dir());
            Attachment { path, bytes: if is_dir { 0 } else { meta.map_or(0, |meta| meta.len()) }, is_dir }
        }).collect();
        self.queue_editing = Some(QueueEdit { key: item.thread, id, previous, previous_was_secret });
        self.focus_composer();
        Ok(())
    }

    pub(in crate::root) fn cancel_queue_edit(&mut self) {
        let ordinary = self.queue_editing.as_ref()
            .filter(|edit| edit.previous_was_secret && !self.composer_secret())
            .map(|edit| self.conversation_draft(&edit.key));
        if let Some(edit) = self.queue_editing.take() {
            if edit.previous_was_secret && ordinary.is_none() {
                self.text_input.composer_secret.set(true);
            }
            let previous = ordinary.unwrap_or(edit.previous);
            self.composer.set_draft(previous.draft);
            self.composer.attachments = previous.attachments;
            if self.displayed_key().as_ref() == Some(&edit.key) {
                self.restore_failed_fresh_draft(&edit.key);
            }
        }
    }

    pub(in crate::root) fn queue_apply_edit(&mut self) -> Result<(), String> {
        let edit = self.queue_editing.as_ref().ok_or("編集中の項目がありません")?;
        if self.queue_key().as_ref() != Some(&edit.key) {
            self.cancel_queue_edit();
            return Err("編集中のスレッドを選んでください".into());
        }
        let id = edit.id.clone();
        let text = self.composer.prompt_text();
        let images = self.composer.image_paths();
        let queue_id = id.clone();
        self.update_queue(move |queue| queue.edit_prompt(&queue_id, &text, images.clone()))?;
        self.cancel_queue_edit();
        self.queue_selected = Some(id);
        Ok(())
    }

    pub(in crate::root) fn queue_send_plan(&self, item: &QueueItem) -> Result<(QueueSendAction, Option<ThreadId>), &'static str> {
        let key = &item.thread;
        if let Some((remote, thread)) = self.selected_remote() {
            let idle = remote.connected() && remote.panel.thread_info(&thread.0)
                .is_some_and(|info| info.status == SessionStatus::Idle);
            return Ok((if idle { QueueSendAction::Send } else { QueueSendAction::Wait }, None));
        }
        let waiting = self.conversation_queue_waiting(key);
        if item.scheduled.is_none() && parse_slash(&item.text).is_none()
            && self.conversation_queue_send_when_ready(key)
        {
            return Ok((QueueSendAction::SendWhenReady, None));
        }
        if waiting {
            return Ok((QueueSendAction::Wait, None));
        }
        if !self.is_selected_busy() {
            return Ok((QueueSendAction::Send, None));
        }
        if item.scheduled.is_some() {
            return Ok((QueueSendAction::Wait, None));
        }
        if self.pending_provider_switch_for(key).is_some() && parse_slash(&item.text).is_none() {
            return Ok((QueueSendAction::Wait, None));
        }
        let thread = self.selected_owned_thread().ok_or("このスレッドはアプリから操作できません")?;
        if parse_slash(&item.text).is_some() {
            return Err("作業中はこの操作をすぐ送れません");
        }
        let supervisor = self.conversation_supervisor().ok_or("このスレッドはアプリから操作できません")?;
        let action = QueueSendAction::for_busy(&supervisor, &thread)?;
        Ok((action, Some(thread)))
    }

    pub(in crate::root) fn queue_send_now(&mut self, shown: Option<QueueSendAction>) -> Result<(), String> {
        let _span = ui_diagnostics::span("queue.send_now");
        let selected = self.selected_queue_item()?;
        let mut plan = self.queue_send_plan(selected);
        if let Some(shown) = shown {
            let (action, _) = plan.as_ref().map_err(|error| *error)?;
            let newly_available_steer = shown == QueueSendAction::SendWhenReady && *action == QueueSendAction::Steer;
            let ready_interrupt = shown == QueueSendAction::SendWhenReady && *action == QueueSendAction::Interrupt;
            if action.acts_on_running_turn() && *action != shown && !newly_available_steer && !ready_interrupt {
                return Err("作業の状態が変わった。もう一度押して".into());
            }
        }
        if matches!(plan, Ok((QueueSendAction::Interrupt, _))) {
            if shown == Some(QueueSendAction::Interrupt) {
                return self.queue_interrupt_and_send();
            }
            plan = Ok((QueueSendAction::Wait, None));
        }
        let (id, key) = (selected.id.clone(), selected.thread.clone());
        let queue_id = id.clone();
        self.update_queue(move |queue| queue.send_now(&queue_id))?;
        self.queue_explicit_front.insert((key.clone(), id.clone()));
        self.queue_interrupt_item.remove(&key);
        self.queue_selected = Some(id.clone());
        let result = (|| {
            let (action, thread) = plan?;
            if self.queue_editing.as_ref().is_some_and(|edit| edit.key == key) {
                self.cancel_queue_edit();
            }
            if self.remote_selected.is_some() {
                self.queue_send_now_item.insert(key.clone(), id.clone());
                self.flush_remote_child_queue();
                return Ok(());
            }
            if self.desktop_services {
                if action == QueueSendAction::Wait {
                    self.defer_queue_send(&id)?;
                }
                self.queue_send_now_item.insert(key.clone(), id.clone());
                return self.try_start_queue_send(&key).map(|_| ());
            }
            if let Some(thread) = thread {
                let item = self.queue_items().first().cloned().ok_or("キューに項目がありません")?;
                let supervisor = self.live.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
                if queue_mid_turn_prompt(&supervisor, &thread) {
                    return self.send_queued_prompt(item);
                }
                let delivered = force_queued_prompt(&supervisor, &thread, &item, action);
                if matches!(delivered, Ok(QueueDelivery::Steered)) {
                    self.show_pending_prompt(&key, &item.text, &item.images, true);
                }
                if matches!(delivered, Ok(QueueDelivery::Interrupted | QueueDelivery::Ready))
                    && self.queue_is_held()
                {
                    self.queue_send_now_item.insert(key.clone(), id.clone());
                }
                let error = delivered.as_ref().err().cloned();
                self.finish_queue_delivery(item, delivered);
                if let Some(error) = error {
                    return Err(error);
                }
                return Ok(());
            }
            if action == QueueSendAction::SendWhenReady {
                self.queue_send_now_item.insert(key.clone(), id.clone());
                return Ok(());
            }
            if action == QueueSendAction::Wait {
                self.defer_queue_send(&id)?;
                if self.queue_is_held() {
                    self.queue_send_now_item.insert(key.clone(), id.clone());
                }
                return Ok(());
            }
            let item = self.queue_items().first().cloned().ok_or("キューに項目がありません")?;
            self.send_queued_prompt(item)
        })();
        if result.is_err() {
            self.queue_explicit_front.remove(&(key.clone(), id.clone()));
            if self.queue_send_now_item.get(&key) == Some(&id) {
                self.queue_send_now_item.remove(&key);
            }
            let _ = self.defer_queue_send(&id);
        }
        result
    }

    pub(in crate::root) fn queue_can_interrupt_send(&self, item: &QueueItem) -> bool {
        let Ok((QueueSendAction::Steer, Some(thread))) = self.queue_send_plan(item) else { return false };
        self.live.supervisor_handle().and_then(|supervisor| supervisor.thread_capabilities(&thread))
            .is_some_and(|caps| caps.interrupt)
    }

    pub(in crate::root) fn queue_interrupt_and_send(&mut self) -> Result<(), String> {
        let selected = self.selected_queue_item()?;
        let (id, key) = (selected.id.clone(), selected.thread.clone());
        let (action, thread) = self.queue_send_plan(selected)?;
        if matches!(action, QueueSendAction::Send | QueueSendAction::SendWhenReady | QueueSendAction::Wait) {
            return self.queue_send_now(None);
        }
        let supervisor = self.live.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
        if thread.as_ref().is_some_and(|thread| {
            !supervisor.thread_capabilities(thread).is_some_and(|caps| caps.interrupt)
        }) {
            return Err("このスレッドは中断できません".into());
        }
        let queue_id = id.clone();
        self.update_queue(move |queue| queue.send_now(&queue_id))?;
        self.queue_selected = Some(id.clone());
        if self.queue_editing.as_ref().is_some_and(|edit| edit.key == key) {
            self.cancel_queue_edit();
        }
        if self.desktop_services {
            self.queue_send_now_item.insert(key.clone(), id.clone());
            self.queue_interrupt_item.insert(key.clone(), id.clone());
            if let Err(error) = self.try_start_queue_send(&key) {
                self.queue_send_now_item.remove(&key);
                self.queue_interrupt_item.remove(&key);
                self.defer_queue_send(&id)?;
                return Err(error);
            }
        } else {
            let thread = thread.ok_or("このスレッドはアプリから操作できません")?;
            let item = self.queue_items().first().cloned().ok_or("キューに項目がありません")?;
            let delivered = force_queued_prompt(&supervisor, &thread, &item, QueueSendAction::Interrupt);
            if matches!(delivered, Ok(QueueDelivery::Interrupted | QueueDelivery::Ready))
                && self.queue_is_held()
            {
                self.queue_send_now_item.insert(key.clone(), id.clone());
            }
            let error = delivered.as_ref().err().cloned();
            self.finish_queue_delivery(item, delivered);
            if let Some(error) = error {
                self.defer_queue_send(&id)?;
                return Err(error);
            }
        }
        Ok(())
    }

    fn defer_queue_send(&mut self, id: &str) -> Result<(), &'static str> {
        let id = id.to_owned();
        self.update_queue(move |queue| {
            queue.defer_send_now(&id);
            Ok(())
        })
    }

    pub(in crate::root) fn next_queued_prompt(&self, key: &ThreadKey, state: ThreadState) -> Option<hisyocode_core::queue::QueueItem> {
        if self.child_queue_resume_pending(key) {
            return None;
        }
        let queue = self.queue.threads.get(key)?;
        let editing = self.queue_editing.as_ref().filter(|edit| &edit.key == key);
        if let Some(item) = self.auto_resume_queue_head.get(key)
            .filter(|id| self.queue_explicit_front.contains(&(key.clone(), (*id).clone())))
            .and_then(|id| queue.items.iter().find(|item| &item.id == id)) {
            return (editing.is_none_or(|edit| edit.id != item.id)
                && (state == ThreadState::Idle || (item.front && parse_slash(&item.text).is_none())))
                .then(|| item.clone());
        }
        if queue.held || editing.is_some() {
            let item = self.queue_send_now_item.get(key)
                .and_then(|id| queue.items.iter().find(|item| &item.id == id))
                .or_else(|| queue.items.iter().find(|item| self.queue_explicit_front.contains(&(key.clone(), item.id.clone()))))?;
            return (editing.is_none_or(|edit| edit.id != item.id)
                && (state == ThreadState::Idle || (item.front && parse_slash(&item.text).is_none())))
                .then(|| item.clone());
        }
        self.queue.next_to_send(key, state)
    }

    pub(in crate::root) fn flush_queue(&mut self) {
        if self.remote_selected.is_some()
            || self.queue_key().is_some_and(|key| self.refresh.queue_sending.contains_key(&key))
            || self.is_selected_busy()
        {
            return;
        }
        let Some(key) = self.queue_key() else {
            return;
        };
        let Some(item) = self.next_queued_prompt(&key, ThreadState::Idle) else { return };
        self.queue_send_now_item.remove(&key);
        self.queue_interrupt_item.remove(&key);
        if let Err(error) = self.send_queued_prompt(item) {
            self.thread_errors.insert(key, error);
        }
    }

    fn send_queued_prompt(&mut self, item: hisyocode_core::queue::QueueItem) -> Result<(), String> {
        let result = self.send_local_prompt(&item.text, &item.images, "queue_send", item.front, item.scheduled.as_ref());
        log_queue_send(&item, if result.is_ok() { "sent" } else { "failed" });
        let sent = result.is_ok();
        self.save_queue_delivery_sync(item, sent);
        result
    }

    pub(in crate::root) fn selected_owned_thread(&self) -> Option<ThreadId> {
        self.list.selected_session().and_then(|session| self.local_thread_state(Some(session)))
            .filter(|(_, status)| !status.is_exited())
            .map(|(thread, _)| thread)
    }

    pub(in crate::root) fn finish_queue_delivery(
        &mut self, item: QueueItem, result: Result<QueueDelivery, String>,
    ) {
        self.finish_queue_delivery_for(item, result, None);
    }

    pub(in crate::root) fn finish_queue_delivery_for(
        &mut self, item: QueueItem, result: Result<QueueDelivery, String>, error_key: Option<ThreadKey>,
    ) {
        if matches!(&result, Err(error) if error == hisyocode_core::agent::HISTORY_IN_USE)
            && self.recheck_owned_writer(&item.thread)
        {
            let active_key = self.active_switch_key(&item.thread).clone();
            self.list.external_writers.insert(item.thread.clone());
            self.list.external_writers.insert(active_key.clone());
            hisyocode_core::dlog::kv("queue.delivery", &[
                ("thread", &item.thread.0), ("item", &item.id), ("result", "waiting_for_writer"),
            ]);
            return;
        }
        if self.queue_interrupt_item.get(&item.thread) == Some(&item.id) {
            self.queue_interrupt_item.remove(&item.thread);
        }
        log_queue_send(&item, match &result {
            Ok(QueueDelivery::Sent(_)) => "sent",
            Ok(QueueDelivery::Steered) => "steered",
            Ok(QueueDelivery::Interrupted) => "interrupted",
            Ok(QueueDelivery::Ready) => "idle",
            Ok(QueueDelivery::Deferred) => "waiting",
            Ok(QueueDelivery::WaitingForWsl(_)) => "waiting_for_wsl",
            Err(_) => "failed",
        });
        if matches!(result, Ok(QueueDelivery::Sent(_) | QueueDelivery::Steered) | Err(_)) {
            self.queue_explicit_front.remove(&(item.thread.clone(), item.id.clone()));
            if self.queue_send_now_item.get(&item.thread) == Some(&item.id) {
                self.queue_send_now_item.remove(&item.thread);
            }
            if self.auto_resume_queue_head.get(&item.thread) == Some(&item.id) {
                self.auto_resume_queue_head.remove(&item.thread);
            }
            if self.external_resume_queue_head.get(&item.thread) == Some(&item.id) {
                self.external_resume_queue_head.remove(&item.thread);
            }
        }
        match result {
            Ok(delivery @ (QueueDelivery::Sent(_) | QueueDelivery::Steered)) => {
                self.finish_provider_switch(&item.thread);
                self.thread_errors.remove(&item.thread);
                self.recent_sent_prompts.insert(item.thread.clone(), AcceptedPrompt { text: item.text.clone(), at: Instant::now() });
                if let QueueDelivery::Sent(Some(error)) = delivery {
                    self.fill.note(error);
                }
                self.save_queue_delivery(item, true);
            }
            Ok(QueueDelivery::Interrupted | QueueDelivery::Ready) => {
                let _ = self.defer_queue_send(&item.id);
            }
            Ok(QueueDelivery::Deferred) => {}
            Ok(QueueDelivery::WaitingForWsl(distro)) => {
                self.refresh.waiting_for_wsl.insert(item.thread, distro);
            }
            Err(error) => {
                let key = error_key.unwrap_or_else(|| item.thread.clone());
                self.save_queue_delivery(item, false);
                let _ = self.thread_failed(Some(key), error);
            }
        }
    }

    fn save_queue_delivery(&mut self, item: QueueItem, sent: bool) {
        self.queue_explicit_front.remove(&(item.thread.clone(), item.id.clone()));
        self.queue.finish_delivery(item.clone(), sent);
        if let Some(writer) = &self.state_writer {
            if let Err(error) = writer.finish_queue_delivery_async(item, sent, self.refresh.agent_job_wakeup()) {
                hisyocode_core::dlog::err("queue.delivery.save", error);
            }
        }
    }

    fn save_queue_delivery_sync(&mut self, item: QueueItem, sent: bool) {
        self.queue_explicit_front.remove(&(item.thread.clone(), item.id.clone()));
        if let Some(writer) = &self.state_writer {
            match writer.finish_queue_delivery(item.clone(), sent) {
                Ok(queue) => {
                    self.queue = queue;
                    return;
                }
                Err(error) => hisyocode_core::dlog::err("queue.delivery.save", error),
            }
        }
        self.queue.finish_delivery(item, sent);
    }

    pub(in crate::root) fn cite_current(&mut self) -> Result<(), String> {
        let selected = self.list.selected_session().ok_or("未選択")?;
        let read = self.read_owned_history(selected);
        let hit = self.find.current().map(|hit| (hit.turn, hit.item));
        self.manual_command("history.cite", move || {
            let session = read();
            if let Some((index, item)) = hit {
                if let Some(text) = session.turns.iter().find(|turn| turn.index == index)
                    .and_then(|turn| turn.items.get(item)).and_then(session_list::item_text)
                {
                    return Ok(text);
                }
            }
            session.turns.iter().rev().flat_map(|turn| turn.items.iter().rev())
                .find_map(|item| match item {
                    hisyocode_core::session::TurnItem::UserMessage { text }
                    | hisyocode_core::session::TurnItem::AssistantMessage { text } => Some(text.clone()),
                    _ => None,
                })
                .ok_or_else(|| "引用する発言がありません".to_string())
        }, |root, text| {
            root.composer.cite(&text);
            root.focus = Focus::Composer;
            Ok(())
        })
    }

    pub(in crate::root) fn queue_is_held(&self) -> bool {
        let Some(key) = self.queue_key() else {
            return false;
        };
        self.queue
            .threads
            .get(&key)
            .map(|queue| queue.held)
            .unwrap_or(false)
    }
}
