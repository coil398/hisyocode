use super::*;

impl RootView {
    pub(in crate::root) fn sync_conversation(&mut self, owner: &Self) -> Option<ConversationHistory> {
        let mut request = None;
        let was_secret = self.composer_secret() || self.text_input.composer_secret.get();
        let pane = self.companion.as_mut().unwrap();
        let key = pane.key.clone();
        let is_grid_tile = pane.role == CompanionRole::GridTile;
        pane.supervisor = owner.conversation_supervisor();
        pane.queue_waiting = owner.conversation_queue_waiting(&key);
        pane.queue_send_when_ready = owner.conversation_queue_send_when_ready(&key);
        self.fill.prefs = owner.fill.prefs.clone();
        if is_grid_tile {
            self.live_durations = owner.live_durations.clone();
        }
        self.app_control.controller = owner.app_control.controller.clone();
        self.thread_errors = owner
            .thread_errors
            .get(&key)
            .map(|error| (key.clone(), error.clone()))
            .into_iter()
            .collect();

        let active = owner.active_switch_key(&key).clone();
        let local_session_opt = owner
            .list
            .selected_session()
            .filter(|session| ThreadKey::of(session) == key)
            .or_else(|| owner.sidebar_session(&key));
        let local_active_id = (owner.remote_conversation(&key).is_none())
            .then(|| local_session_opt.map(|session| owner.active_switch_thread_id(session)))
            .flatten();
        let mut scope_keys = BTreeSet::from([key.clone(), active.clone()]);
        if let Some(id) = local_active_id {
            scope_keys.insert(ThreadKey(id.to_owned()));
        }

        let mut scoped_queue = QueueStore::default();
        scoped_queue.version = owner.queue.version;
        scoped_queue.next_id = owner.queue.next_id;
        for scope_key in [&key, &active] {
            if let Some(thread_queue) = owner.queue.threads.get(scope_key) {
                scoped_queue.threads.insert(scope_key.clone(), thread_queue.clone());
            }
            if let Some(resume) = owner.queue.auto_resume.get(scope_key) {
                scoped_queue.auto_resume.insert(scope_key.clone(), resume.clone());
            }
        }
        self.queue = scoped_queue;
        self.approval_answers = owner
            .approval_answers
            .iter()
            .filter(|((owner_key, _), _)| scope_keys.contains(owner_key))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        self.input_answers = owner
            .input_answers
            .iter()
            .filter(|((owner_key, _), _)| scope_keys.contains(owner_key))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.input_choices = owner
            .input_choices
            .iter()
            .filter(|((owner_key, _), _)| scope_keys.contains(owner_key))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.sidebar.store.threads = owner
            .sidebar
            .store
            .threads
            .iter()
            .filter(|(k, _)| scope_keys.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.live.providers = owner.live.providers.clone();
        self.live.threads = local_active_id
            .map(|id| {
                owner
                    .live
                    .threads
                    .iter()
                    .filter(|info| info.thread_id.0 == id)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        self.live.pending = local_active_id
            .map(|id| {
                owner
                    .live
                    .pending
                    .iter()
                    .filter(|(owner_id, _)| owner_id.0 == id)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if let Some((remote, thread)) = owner.remote_conversation(&key) {
            self.remote_selected = Some((remote.remote.id.clone(), thread.clone()));
            if self.remotes.is_empty() {
                self.remotes.push(RemotePanel::new(remote.remote.clone()));
            }
            self.remotes[0].sync_conversation(remote, thread);
        } else if let Some(session) = local_session_opt {
            self.remote_selected = None;
            let chain = owner.provider_switch.store.chains.get(&key);
            let previous = self.provider_switch.store.chains.remove(&key);
            if let Some(chain) = chain {
                self.provider_switch
                    .store
                    .chains
                    .insert(key.clone(), chain.clone());
            }
            let switched = chain.filter(|chain| chain.segments.len() > 1);
            let load = owner.owned_history_target(session);
            let revision = owner.thread_revision(&key).wrapping_add(if active != key {
                owner.thread_revision(&active)
            } else {
                0
            });
            let version = HistoryVersion(revision, switched.cloned(), load.is_some());
            let active_session = (active != key).then(|| owner.sidebar_session(&active)).flatten();
            let memory_changed = load.is_none() && (self.list.selected_session() != Some(session)
                || self.sidebar_session(&active).filter(|_| active != key) != active_session);
            let reload = self.companion.as_ref().unwrap().history_request.as_ref() != Some(&version);
            let update = self.list.selected.is_none()
                || memory_changed
                || (switched.is_some() && reload)
                || previous.as_ref() != chain;
            let snapshots = if switched.is_some() && (update || (load.is_some() && reload)) {
                owner.provider_switch_snapshots(switched.unwrap())
            } else {
                Vec::new()
            };
            if update {
                self.list = if owner.list.is_opened_external(&key) {
                    let mut list = SessionList::new(Vec::new());
                    list.open_external(session.clone());
                    list
                } else {
                    let mut rows = vec![session.clone()];
                    rows.extend(active_session.cloned());
                    SessionList::new(rows)
                };
                self.list.select(self.list.index_of(&key).unwrap());
                if let Some(chain) = switched {
                    let (composed, attributions) = provider_switch_ui::compose_switch_history(
                        session,
                        Some(chain),
                        &snapshots,
                        |_| None,
                    );
                    self.set_companion_switch_history(
                        chain.clone(),
                        version.0,
                        composed,
                        attributions,
                    );
                } else {
                    self.clear_companion_switch_history();
                }
                self.local_conversation_plan(session_list::TranscriptPlan::prepare(
                    self.transcript_session().unwrap(),
                    None,
                ));
            }
            if reload {
                self.companion.as_mut().unwrap().history_request = Some(version.clone());
                if let Some(home) = load {
                    request = Some(ConversationHistory {
                        version,
                        home: home.to_path_buf(),
                        anchor: session.clone(),
                        snapshots,
                        supervisor: owner.live.supervisor_handle(),
                    });
                }
            }
        }
        let approval = self
            .current_input_position()
            .map(|(key, id, index, _)| (key, id, index));
        let secret = self.composer_secret();
        let pane = self.companion.as_mut().unwrap();
        if pane.approval_key != approval && (was_secret || secret) {
            self.clear_secret_input();
            self.reset_composer_input();
            self.companion.as_mut().unwrap().draft = PromptStash::default();
        }
        let pane = self.companion.as_mut().unwrap();
        self.text_input.composer_secret.set(secret);
        pane.approval_key = approval;
        if let Some(edit) = &mut self.queue_editing {
            if !edit.previous_was_secret {
                edit.previous = owner.conversation_draft(&key);
            }
        } else if !secret {
            let incoming = owner.conversation_draft(&key);
            let tracked = &self.companion.as_ref().unwrap().draft;
            if self.composer.draft == tracked.draft
                && self.composer.attachments == tracked.attachments
                && (self.composer.draft != incoming.draft
                    || self.composer.attachments != incoming.attachments)
            {
                self.composer.swap_draft(incoming);
                self.composer.reply = owner.conversation_reply(&key).cloned();
                self.reset_composer_input();
                self.companion.as_mut().unwrap().draft = self.conversation_prompt();
            }
        }
        request
    }

    fn local_conversation_plan(&mut self, plan: session_list::TranscriptPlan) {
        self.companion.as_mut().unwrap().local_plan = Some(plan);
    }

    pub(in crate::root) fn companion_transcript_plan(&self) -> Option<&session_list::TranscriptPlan> {
        self.companion.as_ref()?.local_plan.as_ref()
    }

    pub(in crate::root) fn load_conversation_history(
        &self,
        request: Option<ConversationHistory>,
        cx: &mut Context<Self>,
    ) {
        let Some(ConversationHistory {
            version,
            home,
            anchor,
            snapshots,
            supervisor,
        }) = request
        else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let chain = version.1.clone();
            let detail = cx
                .background_executor()
                .spawn(async move {
                    let (session, attributions) = if let Some(chain) = chain.as_ref() {
                        provider_switch_ui::compose_switch_history(
                            &anchor,
                            Some(chain),
                            &snapshots,
                            |key| {
                                provider_switch_ui::load_switch_segment(
                                    &home,
                                    supervisor.as_ref(),
                                    key,
                                )
                            },
                        )
                    } else {
                        (
                            session_list::load_thread(&home, &anchor.id.0, supervisor.as_ref())?,
                            Vec::new(),
                        )
                    };
                    let plan = session_list::TranscriptPlan::prepare(&session, None);
                    Some((session, plan, chain, attributions))
                })
                .await;
            let _ = this.update(cx, |pane, cx| {
                if pane.companion.as_ref().unwrap().history_request.as_ref() == Some(&version) {
                    if let Some((session, plan, chain, attributions)) = detail {
                        if let Some(chain) = chain {
                            pane.set_companion_switch_history(
                                chain,
                                version.0,
                                session,
                                attributions,
                            );
                        } else {
                            pane.list.set_detail(session);
                        }
                        pane.local_conversation_plan(plan);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Borrow the operation target for the duration of a synchronous dispatch.
    /// Background jobs keep the ThreadKey or provider thread ID they receive here.
    pub(super) fn dispatch_to_conversation(
        &mut self,
        key: &ThreadKey,
        composer: Composer,
        queue_selected: Option<String>,
        mut queue_editing: Option<QueueEdit>,
        action: ConversationInput,
    ) -> (
        Composer,
        Option<String>,
        Option<QueueEdit>,
        Result<(), String>,
    ) {
        if !self.conversation_exists(key) {
            return (
                composer,
                queue_selected,
                queue_editing,
                Err(NOT_FOUND.into()),
            );
        }
        if let Some(edit) = queue_editing.as_mut().filter(|edit| !edit.previous_was_secret) {
            edit.previous = self.conversation_draft(key);
        }
        self.claim_thread_draft();
        let remote = self
            .remote_conversation(key)
            .map(|(remote, thread)| (remote.remote.id.clone(), thread.clone()));
        let local = self.list.index_of(key);
        let remote_before = std::mem::replace(&mut self.remote_selected, remote);
        let local_before = std::mem::replace(&mut self.list.selected, local);
        let live_before = self.live.selected_thread;
        let hermes = self.hermes.selected.take();
        let plugin = self.plugins.selected.take();
        let fresh = std::mem::take(&mut self.new_thread.open);
        let composer_before = std::mem::replace(&mut self.composer, composer);
        let queue_before = std::mem::replace(&mut self.queue_selected, queue_selected);
        let edit_before = std::mem::replace(&mut self.queue_editing, queue_editing);
        let text_input = std::mem::take(&mut self.text_input);
        let secret_before = self.secret_question.clone();
        let focus_before = self.focus;
        self.focus = Focus::Composer;
        if !self.desktop_services
            && self.remote_selected.is_none()
            && matches!(
                action,
                ConversationInput::Approval(..) | ConversationInput::Send(..)
            )
        {
            self.live.refresh();
        }
        let secret = self.composer_secret();
        let stale = match &action {
            ConversationInput::Approval(_, target) => {
                target.is_none() || *target != self.conversation_approval_target()
            }
            ConversationInput::Send(target) => *target != self.conversation_approval_target(),
            _ => false,
        };
        use hisyocode_core::agent::prompt::{AppSlash, AppSlashRoute};
        let reopen_new = fresh && matches!(action, ConversationInput::Send(_)) && matches!(
            self.app_slash_route(), Some(AppSlashRoute::App(AppSlash::New, _))
        );
        let mut result = match action {
            _ if stale => Err("質問または承認の要求が変わりました".into()),
            ConversationInput::Send(_) if reopen_new => {
                self.composer.take_sent().map(|_| ())
            }
            ConversationInput::Send(_) => self.send_composer_prompt(true),
            ConversationInput::Approval(command, _) => {
                self.dispatch_with_queue_action(&command, None)
            }
            ConversationInput::Command(command, _)
                if matches!(command.as_str(), "thread.interrupt" | "thread.stop") =>
            {
                self.control_thread_only(command == "thread.stop")
            }
            ConversationInput::Queue(command, shown, selected) => {
                if selected
                    .as_ref()
                    .is_some_and(|id| !self.queue_items().iter().any(|item| &item.id == id))
                    && !matches!(
                        command.as_str(),
                        "queue.hold" | "queue.resume" | "queue.applyEdit"
                    )
                {
                    Err("キューに項目がありません".into())
                } else {
                    self.queue_selected = selected;
                    self.dispatch_with_queue_action(&command, shown)
                }
            }
            ConversationInput::Command(command, shown) => {
                self.dispatch_with_queue_action(&command, shown)
            }
            ConversationInput::Option(id, question, option) => {
                self.choose_input_option(&id, question, option)
            }
            ConversationInput::Enqueue => self.enqueue_conversation_draft(),
        };
        let opened_new = result.is_ok() && self.new_thread.open;
        let mut composer = std::mem::replace(&mut self.composer, composer_before);
        let queue_selected = std::mem::replace(&mut self.queue_selected, queue_before);
        self.text_input = text_input;
        let queue_editing = std::mem::replace(&mut self.queue_editing, edit_before);
        self.secret_question = secret_before;
        self.focus = focus_before;
        self.new_thread.open = fresh;
        self.plugins.selected = plugin;
        self.hermes.selected = hermes;
        self.live.selected_thread = live_before;
        self.list.selected = local_before;
        self.remote_selected = remote_before;
        if opened_new {
            let previous = self.displayed_key().map(|key| {
                let draft = self.conversation_draft(&key);
                (key, draft)
            });
            self.cancel_queue_edit();
            self.new_thread.open = true;
            composer.set_prompt_stashes(self.composer.take_prompt_stashes());
            let pane_composer = self.new_thread.previous_composer.take().unwrap_or_else(Composer::new);
            self.new_thread.previous_composer = Some(std::mem::replace(&mut self.composer, composer));
            composer = pane_composer;
            if let Some((key, draft)) = previous {
                self.save_conversation_draft(&key, draft);
            }
            self.focus_composer();
            self.reset_composer_input();
        } else if reopen_new && result.is_ok() {
            result = self.open_new_thread();
        }
        if !secret && !stale && queue_editing.is_none() {
            self.save_conversation_draft(key, PromptStash {
                draft: composer.draft.clone(),
                attachments: composer.attachments.clone(),
            });
            self.persist_thread_drafts();
        }
        (composer, queue_selected, queue_editing, result)
    }

    pub(in crate::root) fn enqueue_conversation_draft(&mut self) -> Result<(), String> {
        if !self.composer_has_prompt() || self.composer_answers_question() {
            return Ok(());
        }
        let text = self.composer.prompt_text();
        let images = self.composer_images()?;
        self.enqueue_draft(&text, images).map(|_| ())
    }

    pub(crate) fn new_thread_from_transcript(&mut self, text: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(pane) = &self.companion else {
            return self.open_new_thread_from_message(text);
        };
        let owner = pane.owner.clone();
        let key = pane.key.clone();
        let detached = pane.is_detached();
        let open = self.new_thread_from_message(text)?;
        cx.defer(move |cx| {
            let main = owner.update(cx, |root, cx| {
                root.last_error = if root.conversation_exists(&key) {
                    open(root).err()
                } else {
                    Some(NOT_FOUND.into())
                };
                cx.notify();
                root.conversations.main_window.filter(|_| detached && root.last_error.is_none())
            });
            if let Ok(Some(main)) = main {
                let _ = main.update(cx, |_, window, _| window.activate_window());
            }
        });
        Ok(())
    }

    pub(super) fn submit_companion_input(&mut self, action: ConversationInput, cx: &mut Context<Self>) {
        let pane = self.companion.as_ref().unwrap();
        let owner = pane.owner.clone();
        let key = pane.key.clone();
        let entity = cx.weak_entity();
        cx.defer(move |cx| {
            let Some(entity) = entity.upgrade() else {
                return;
            };
            let pane = entity.read(cx);
            let mut composer = pane.composer.clone();
            let unchanged = pane.unshared_conversation_draft().is_none();
            let queue_selected = pane.queue_selected.clone();
            let queue_editing = pane.queue_editing.clone();
            let result = owner.update(cx, |root, cx| {
                if matches!(action, ConversationInput::Send(None)) && unchanged && queue_editing.is_none()
                    && root.remote_conversation(&key).is_some()
                {
                    let shared = root.conversation_draft(&key);
                    if shared.draft != composer.draft || shared.attachments != composer.attachments {
                        composer.swap_draft(shared);
                        composer.reply = root.conversation_reply(&key).cloned();
                        return (composer, queue_selected, queue_editing, Ok(()));
                    }
                }
                let result = root.dispatch_to_conversation(
                    &key,
                    composer,
                    queue_selected,
                    queue_editing,
                    action,
                );
                cx.notify();
                result
            });
            entity.update(cx, |pane, cx| {
                match result {
                    Ok((composer, queue_selected, queue_editing, result)) => {
                        pane.composer = composer;
                        if queue_editing.is_none() && !pane.composer_secret() {
                            pane.companion.as_mut().unwrap().draft = pane.conversation_prompt();
                        }
                        pane.queue_selected = queue_selected;
                        pane.queue_editing = queue_editing;
                        pane.last_error = result.err();
                        pane.reset_composer_input();
                    }
                    Err(_) => pane.last_error = Some(NOT_FOUND.into()),
                }
                cx.notify();
            });
        });
    }

    pub(in crate::root) fn conversation_approval_target(&self) -> Option<ApprovalTarget> {
        let (owner, request) = if let Some((remote, thread)) = self.selected_remote() {
            (remote.key(thread), self.remote_approvals().next()?)
        } else {
            let (owner, request) = self.local_approvals().next()?;
            (ThreadKey(owner.0.clone()), request)
        };
        let question = self
            .current_input_position()
            .map(|(_, _, question, _)| question);
        Some(ApprovalTarget {
            owner,
            call_id: request.id.clone(),
            question,
        })
    }

    pub(in crate::root) fn dispatch_companion_approval(
        &mut self,
        command: &str,
        target: Option<ApprovalTarget>,
    ) -> bool {
        if let Some(pane) = &mut self.companion {
            pane.inputs
                .push(ConversationInput::Approval(command.into(), target));
            return true;
        }
        false
    }

    pub(in crate::root) fn queue_companion_send(&mut self, target: Option<ApprovalTarget>) {
        self.companion.as_mut().unwrap().inputs.push(ConversationInput::Send(target));
    }

    fn send_companion_when_ready(&mut self, target: Option<ApprovalTarget>) {
        self.window_picker = None;
        if !self.defer_send_for_attachments_to("composer.send", target.clone()) {
            self.queue_companion_send(target);
        }
    }

    pub(in crate::root) fn dispatch_companion(
        &mut self,
        command: &str,
        shown: Option<QueueSendAction>,
    ) -> bool {
        if self.companion.is_none() || !is_pane_command(command) {
            return false;
        }
        if command.starts_with("approval.") {
            return self.dispatch_companion_approval(command, self.conversation_approval_target());
        }
        if command == "composer.send" {
            let target = self.conversation_approval_target();
            self.send_companion_when_ready(target);
            return true;
        }
        let action = if command.starts_with("queue.") {
            ConversationInput::Queue(command.into(), shown, self.queue_selected.clone())
        } else {
            ConversationInput::Command(command.into(), shown)
        };
        self.companion.as_mut().unwrap().inputs.push(action);
        true
    }

    pub(in crate::root) fn choose_companion_option(
        &mut self,
        id: &str,
        question: usize,
        option: usize,
    ) -> bool {
        if let Some(pane) = &mut self.companion {
            pane.inputs
                .push(ConversationInput::Option(id.to_owned(), question, option));
            true
        } else {
            false
        }
    }

    pub(super) fn conversation_prompt(&self) -> PromptStash {
        PromptStash {
            draft: self.composer.draft.clone(),
            attachments: self.composer.attachments.clone(),
        }
    }

    pub(super) fn unshared_conversation_draft(&self) -> Option<PromptStash> {
        let tracked = &self.companion.as_ref()?.draft;
        if self.composer_secret()
            || self.text_input.composer_secret.get()
            || self.queue_editing.is_some()
        {
            return None;
        }
        let draft = self.conversation_prompt();
        (&draft != tracked).then_some(draft)
    }

    pub(super) fn persist_companion_input(&mut self, cx: &mut Context<Self>) {
        let draft = self.unshared_conversation_draft();
        let pane = self.companion.as_mut().unwrap();
        if let Some(draft) = draft {
            pane.draft = draft.clone();
            let key = pane.key.clone();
            let owner = pane.owner.clone();
            cx.defer(move |cx| {
                let _ = owner.update(cx, |root, cx| {
                    root.save_conversation_draft(&key, draft);
                    root.persist_thread_drafts();
                    cx.notify();
                });
            });
        }
        for action in std::mem::take(&mut pane.inputs) {
            self.submit_companion_input(action, cx);
        }
    }

    pub(in crate::root) fn render_companion(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        self.persist_companion_input(cx);
        self.drive_window_picker(cx);
        let pane = self.companion.as_ref().unwrap();
        let role = pane.role;
        let detached = role == CompanionRole::Detached;
        let is_grid_tile = role == CompanionRole::GridTile;
        let show_composer = pane.show_composer;
        let is_active_tile = pane.is_active_tile;
        let allocated_width = pane.allocated_width;
        let owner = pane.owner.clone();
        let key = pane.key.clone();
        if is_grid_tile {
            if let Some(durations) = &self.live_durations {
                let entity_id = cx.entity_id();
                durations.retain(|view| view != entity_id);
            }
        }
        let theme = Theme::current();
        if detached {
            self.palette.refresh_pane_commands(self.fill.prefs.language, |command| {
                is_pane_command(command) || matches!(command, window_capture_ui::COMMAND | app_control_ui::TAKE)
            });
        }
        let focus = self.ensure_focus(cx);
        if detached && window.focused(cx).is_none() {
            focus.focus(window);
        }
        self.sync_text_input(window, cx);
        self.sync_find(cx);
        if detached {
            window.set_rem_size(crate::theme::text_rem_size(self.fill.prefs.text_size));
        }
        let width = if detached {
            window.viewport_size().width
        } else if is_grid_tile {
            px((allocated_width - 2.).max(0.))
        } else {
            owner.upgrade().map_or(px(0.), |owner| {
                owner.read(cx).conversations.width.get() - px(2.)
            })
        };
        let width = (width - crate::theme::SP_4 * 2.).max(px(0.));
        let (title, status) = self.window_title_parts();
        if detached {
            self.set_window_title(window, title.as_deref(), status);
        }
        self.text_input.composer_secret.set(self.composer_secret());
        let shown_approval = self.conversation_approval_target();
        let is_running = status == Some(RowStatus::Running)
            || self.live.threads.iter().any(|info| info.status == SessionStatus::Running)
            || self
                .selected_remote()
                .is_some_and(|(remote, thread)| remote.thread_status(thread) == RowStatus::Running);
        let controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap_1()
            .when(!self.composer_secret(), |bar| bar.child(self.window_capture_button(cx)))
            .when(detached, |bar| bar.children(self.app_control_toggle(theme, cx)))
            .child(
                crate::ui::compact_button(
                    "companion-interrupt",
                    self.label("中断"),
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "companion-interrupt".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.submit_companion_input(
                        ConversationInput::Command("thread.interrupt".into(), None),
                        cx,
                    );
                })),
            )
            .when(!self.composer_answers_question(), |bar| {
                bar.child(
                    crate::ui::compact_button(
                        "companion-enqueue",
                        self.label("キューに追加"),
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(|| "companion-enqueue".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.submit_companion_input(ConversationInput::Enqueue, cx);
                    })),
                )
            })
            .child(
                crate::ui::compact_button(
                    "companion-send",
                    self.label("送信"),
                    ButtonVariant::Primary,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "companion-send".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.send_companion_when_ready(shown_approval.clone());
                    cx.notify();
                })),
            );
        let editor = show_composer.then(|| {
            self.composer.element(
                &self.text_input,
                controls.into_any_element(),
                self.render_window_picker(cx),
                width,
                focus.is_focused(window) && window.is_window_active(),
                self.label(if self.composer_answers_question() {
                    "ほかの答えを入力"
                } else {
                    "指示を入力"
                }),
                self.fill.prefs.composer_wysiwyg,
                self.fill.prefs.language,
                window,
                cx,
            )
        });
        let display_title = title.unwrap_or_else(|| key.0.clone());
        let header = if is_grid_tile {
            let drag_selector = format!("grid-tile-drag-{}", key.0);
            let drag_handle = session_grid::grid_drag_handle(
                div()
                    .id(SharedString::from(drag_selector.clone()))
                    .debug_selector(move || drag_selector)
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .child(
                        crate::theme::single_line(display_title.clone())
                            .flex_1()
                            .min_w_0()
                            .font_weight(if is_active_tile {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::MEDIUM
                            }),
                    ),
                key.clone(),
                display_title,
                theme,
            );
            let split_right_owner = owner.clone();
            let split_right_key = key.clone();
            let split_down_owner = owner.clone();
            let split_down_key = key.clone();
            let window_owner = owner.clone();
            let window_key = key.clone();
            let full_owner = owner.clone();
            let full_key = key.clone();
            let close_owner = owner.clone();
            let close_key = key.clone();
            let interrupt_sel = format!("grid-tile-interrupt-{}", key.0);
            let split_right_sel = format!("grid-tile-split-right-{}", key.0);
            let split_down_sel = format!("grid-tile-split-down-{}", key.0);
            let window_sel = format!("grid-tile-window-{}", key.0);
            let full_sel = format!("grid-tile-full-{}", key.0);
            let close_sel = format!("grid-tile-close-{}", key.0);
            div()
                .flex()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .h(crate::theme::CONTROL_H)
                .px(crate::theme::SP_2)
                .border_b_1()
                .border_color(rgb(theme.line))
                .bg(rgb(if is_active_tile { theme.bg[2] } else { theme.bg[0] }))
                .child(drag_handle)
                .when_some(status, |header, status| {
                    header.child(session_list::status_badge_label(
                        status,
                        self.label(status.label()),
                        theme,
                    ))
                })
                .when(is_running, |header| {
                    header.child(
                        crate::ui::compact_button(
                            SharedString::from(interrupt_sel.clone()),
                            self.label("中断"),
                            ButtonVariant::Ghost,
                            false,
                            true,
                            theme,
                        )
                        .debug_selector(move || interrupt_sel)
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            root.submit_companion_input(
                                ConversationInput::Command("thread.interrupt".into(), None),
                                cx,
                            );
                        })),
                    )
                })
                .child(
                    crate::ui::icon_button(
                        SharedString::from(split_right_sel.clone()),
                        Icon::Columns2,
                        self.label("右に分割"),
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .size(px(22.))
                    .debug_selector(move || split_right_sel)
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        let owner = split_right_owner.clone();
                        let target = split_right_key.clone();
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.open_grid_thread_picker(session_grid::GridPickTarget::Split {
                                    target,
                                    edge: hisyocode_core::project::session_groups::DropEdge::Right,
                                });
                                cx.notify();
                            });
                        });
                    })),
                )
                .child(
                    crate::ui::icon_button(
                        SharedString::from(split_down_sel.clone()),
                        Icon::ArrowDown,
                        self.label("下に分割"),
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .size(px(22.))
                    .debug_selector(move || split_down_sel)
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        let owner = split_down_owner.clone();
                        let target = split_down_key.clone();
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.open_grid_thread_picker(session_grid::GridPickTarget::Split {
                                    target,
                                    edge: hisyocode_core::project::session_groups::DropEdge::Bottom,
                                });
                                cx.notify();
                            });
                        });
                    })),
                )
                .child(
                    crate::ui::icon_button(
                        SharedString::from(window_sel.clone()),
                        Icon::ExternalLink,
                        self.label(WINDOW_LABEL),
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .size(px(22.))
                    .debug_selector(move || window_sel)
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        let owner = window_owner.clone();
                        let key = window_key.clone();
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.last_error = root
                                    .change_conversation("conversation.window", Some(key), cx)
                                    .err();
                                cx.notify();
                            });
                        });
                    })),
                )
                .child(
                    crate::ui::icon_button(
                        SharedString::from(full_sel.clone()),
                        Icon::Maximize2,
                        self.label(FULL_LABEL),
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .size(px(22.))
                    .debug_selector(move || full_sel)
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        let owner = full_owner.clone();
                        let key = full_key.clone();
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.last_error = root
                                    .change_conversation("conversation.full", Some(key), cx)
                                    .err();
                                cx.notify();
                            });
                        });
                    })),
                )
                .child(
                    crate::ui::icon_button(
                        SharedString::from(close_sel.clone()),
                        Icon::X,
                        self.label("タイルを閉じる"),
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .size(px(22.))
                    .debug_selector(move || close_sel)
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        let owner = close_owner.clone();
                        let key = close_key.clone();
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.remove_tile_from_grid(&key, cx);
                            });
                        });
                    })),
                )
        } else {
            div()
                .flex()
                .items_center()
                .gap_1()
                .px(crate::theme::SP_3)
                .child(
                    crate::theme::single_line(display_title)
                        .flex_1()
                        .min_w_0(),
                )
                .when_some(status, |header, status| {
                    header.child(session_list::status_badge_label(
                        status,
                        self.label(status.label()),
                        theme,
                    ))
                })
                .when(detached, |header| {
                    header.child(
                        crate::ui::icon_button(
                            "conversation-return",
                            Icon::Minimize2,
                            self.label(RETURN_LABEL),
                            ButtonVariant::Ghost,
                            false,
                            true,
                            theme,
                        )
                        .debug_selector(|| "conversation-return".into())
                        .on_click({
                            let key = key.clone();
                            let owner = owner.clone();
                            let view = cx.weak_entity();
                            move |_, window, cx| {
                                let main = owner
                                    .upgrade()
                                    .and_then(|owner| owner.read(cx).conversations.main_window);
                                Self::save_and_return_conversation(
                                    &view,
                                    owner.clone(),
                                    main,
                                    key.clone(),
                                    cx,
                                );
                                window.remove_window();
                            }
                        }),
                    )
                })
                .when(!detached, |header| {
                    header.children(self.conversation_buttons(Some(&key), true, theme, cx))
                })
        };
        let detail = self.render_detail(width, cx);
        let root_selector = if is_grid_tile {
            format!("grid-tile-companion-{}", key.0)
        } else {
            "conversation-companion".into()
        };
        let key_for_click = key.clone();
        div()
            .id(SharedString::from(root_selector.clone()))
            .debug_selector(move || root_selector)
            .track_focus(&focus)
            .key_context("hisyocode")
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .text_size(crate::theme::TEXT_SM)
            .text_color(rgb(theme.fg[0]))
            .bg(rgb(theme.bg[1]))
            .capture_any_mouse_down(cx.listener(
                move |pane, event: &gpui::MouseDownEvent, window, cx| {
                    if event.button != gpui::MouseButton::Left {
                        return;
                    }
                    if is_grid_tile {
                        let owner = owner.clone();
                        let key = key_for_click.clone();
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |root, cx| {
                                root.activate_grid_tile(&key, None, cx);
                            });
                        });
                        if show_composer {
                            pane.ensure_focus(cx).focus(window);
                        }
                    } else {
                        if !detached {
                            let owner = owner.clone();
                            cx.defer(move |cx| {
                                let _ = owner.update(cx, |root, cx| {
                                    root.conversations.companion_active = true;
                                    root.focus_composer();
                                    cx.notify();
                                });
                            });
                        }
                        pane.ensure_focus(cx).focus(window);
                    }
                    cx.notify();
                },
            ))
            .on_key_up(cx.listener(|pane, event: &gpui::KeyUpEvent, _, _| {
                if matches!(event.keystroke.key.as_str(), "enter" | "escape") {
                    pane.ime_cancel_key_up();
                }
            }))
            .on_key_down(cx.listener(move |pane, event: &KeyDownEvent, window, cx| {
                let stroke = keystroke_label(&event.keystroke);
                if pane.take_app_control_key(&stroke) {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                let printable = event
                    .keystroke
                    .key_char
                    .as_deref()
                    .is_some_and(|text| !text.chars().any(char::is_control));
                pane.reset_text_caret();
                let handled = if pane.ime_commit_key(&event.keystroke.key, cx) {
                    true
                } else if pane.is_composing() {
                    !printable
                } else if pane.window_picker_key(&stroke, cx) || pane.on_text_edit_key(&stroke, window, cx) {
                    true
                } else if pane.palette.open
                    && matches!(stroke.as_str(), "up" | "down" | "enter" | "escape" | "backspace")
                {
                    pane.handle_key(&stroke).is_ok()
                } else if !pane.palette.open && pane.find.open && pane.focus == Focus::Find {
                    match stroke.as_str() {
                        "escape" => {
                            if !pane.find.query.is_empty() {
                                pane.set_find_query(String::new());
                            } else {
                                pane.find.close();
                                pane.focus = Focus::Composer;
                                if !show_composer {
                                    if let Some(owner) = pane.companion.as_ref().map(|c| c.owner.clone()) {
                                        cx.defer(move |cx| {
                                            let _ = owner.update(cx, |root, cx| {
                                                root.focus = Focus::Composer;
                                                cx.notify();
                                            });
                                        });
                                    }
                                }
                            }
                            true
                        }
                        "enter" => {
                            pane.find.next();
                            true
                        }
                        "shift-enter" => {
                            pane.find.prev();
                            true
                        }
                        "backspace" => {
                            let mut query = pane.find.query.clone();
                            query.pop();
                            pane.set_find_query(query);
                            true
                        }
                        _ => pane.lookup_key(&stroke).is_some_and(|command| {
                            if matches!(command.as_str(), "find.open" | "find.next" | "find.prev") {
                                let _ = pane.dispatch(&command);
                                true
                            } else {
                                false
                            }
                        }),
                    }
                } else if !pane.palette.open && pane.composer_menu_key(&stroke) {
                    true
                } else {
                    match stroke.as_str() {
                        "enter" | "shift-enter"
                            if !pane.palette.open
                                && (stroke == "shift-enter") == pane.fill.prefs.shift_enter_sends =>
                        {
                            if !event.is_held {
                                let _ = pane.dispatch("composer.send");
                            }
                            true
                        }
                        "enter" | "shift-enter" if !pane.palette.open => {
                            pane.type_text("\n");
                            true
                        }
                        "escape" if !pane.palette.open && pane.queue_editing.is_some() => {
                            pane.cancel_queue_edit();
                            true
                        }
                        _ => pane
                            .lookup_key(&stroke)
                            .is_some_and(|command| {
                                if command == window_capture_ui::COMMAND
                                    || matches!(command.as_str(), "find.open" | "find.next" | "find.prev")
                                    || detached && command == "palette.open"
                                {
                                    let _ = pane.dispatch(&command);
                                    true
                                } else {
                                    pane.dispatch_companion(&command, None)
                                }
                            }),
                    }
                };
                if handled || !printable {
                    cx.stop_propagation();
                }
                cx.notify();
            }))
            .child(header)
            .child(detail)
            .when(!self.showing_external_thread(), |pane| {
                let has_approval = self.conversation_approval_target().is_some();
                pane.when(show_composer || has_approval, |pane| {
                    pane.child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_shrink_0()
                            .min_h_0()
                            .w(width)
                            .mx_auto()
                            .pb(if show_composer {
                                crate::theme::SP_4
                            } else {
                                crate::theme::SP_2
                            })
                            .child(
                                div()
                                    .id("companion-dock")
                                    .min_h_0()
                                    .max_h(window.viewport_size().height * 0.35)
                                    .overflow_y_scroll()
                                    .when(show_composer, |dock| dock.child(self.render_queue(cx)))
                                    .when(show_composer, |dock| {
                                        dock.child(self.render_composer_notices(width, cx))
                                    })
                                    .when(show_composer || has_approval, |dock| {
                                        dock.child(self.render_approval_dock(cx))
                                    }),
                            )
                            .children(editor),
                    )
                })
            })
            .child(self.text_mouse_capture(cx))
            .children(self.render_context_menu(cx))
            .when(detached && self.palette.open, |pane| pane.child(self.render_palette_layer(window, cx)))
            .into_any_element()
    }
}
