use super::*;
use crate::session_list::AttentionReason;
use crate::theme::{SP_1, SP_2, SP_3, TEXT_SM};
use crate::ui;
use hisyocode_core::screen_reader::Speech;
use hisyocode_core::voice_conversation::{self as spoken, Action};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VoiceSelection {
    revision: u64,
    key: Option<ThreadKey>,
    pub(super) conversation: Option<u64>,
}

#[derive(Default)]
pub(super) struct VoiceConversation {
    pub(super) open: bool,
    generation: u64,
    selection: Option<VoiceSelection>,
    choosing: bool,
    pending: Option<PendingVoice>,
    next_delivery: u64,
    deliveries: BTreeMap<u64, VoiceDelivery>,
    pub(super) notice: Option<&'static str>,
    summary: Option<String>,
    waiting_progress: bool,
    last_reply: Option<ReplyStamp>,
    speech: Option<(Speech, mpsc::Receiver<&'static str>)>,
    #[cfg(test)]
    spoken: Vec<String>,
}

struct VoiceDelivery {
    owner: VoiceSelection,
    text: String,
    title: String,
    state: VoiceDeliveryState,
}

enum VoiceDeliveryState {
    Sending,
    Confirm(String),
}

#[derive(PartialEq, Eq)]
struct ReplyStamp {
    session: String,
    turn: Option<(u32, Option<u64>)>,
}

impl VoiceConversation {
    pub(super) fn stop_speech(&mut self) {
        self.speech = None;
    }

    fn say(&mut self, _lang: UiLanguage, text: String) {
        self.stop_speech();
        #[cfg(test)]
        self.spoken.push(text);
        #[cfg(not(test))]
        if let Some(speech) = Speech::start() {
            let result = speech.speak(text, if _lang == UiLanguage::Ja { "ja" } else { "en" });
            self.speech = Some((speech, result));
        }
    }
}

enum PendingVoice {
    Choose {
        candidates: Vec<ThreadKey>,
        action: VoiceAction,
        raw_text: String,
    },
    Confirm {
        owner: VoiceSelection,
        text: String,
    },
}

enum VoiceAction {
    Select,
    Progress,
    Send(String),
}

struct VoiceCandidate {
    key: ThreadKey,
    title: String,
    folder: Option<String>,
    agent: String,
    host: String,
    status: &'static str,
}

impl VoiceCandidate {
    fn aliases(&self, include_metadata: bool, status_label: &str) -> Vec<String> {
        let mut aliases = vec![self.title.clone()];
        aliases.extend(self.folder.iter().cloned());
        if include_metadata {
            aliases.extend([self.agent.clone(), self.host.clone(), self.status.into(), status_label.into()]);
        }
        aliases
    }
}

fn folder_name(path: &std::path::Path) -> Option<String> {
    let path = path.to_string_lossy();
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

fn voice_status(status: RowStatus) -> &'static str {
    match status {
        RowStatus::Attention(AttentionReason::Pending { approvals, questions }) => match (approvals, questions) {
            (0, _) => "質問に答えてください",
            (_, 0) => "承認待ち",
            _ => "質問と承認を確認してください",
        },
        RowStatus::Attention(AttentionReason::UsageLimit) => "利用上限に達しました",
        RowStatus::Attention(AttentionReason::Failure) => "失敗",
        RowStatus::Attention(AttentionReason::Disconnected) => "会話に接続できませんでした",
        RowStatus::Attention(AttentionReason::Stopped) => "会話が停止しています",
        _ => status.label(),
    }
}

impl RootView {
    pub(super) fn voice_selection(&self) -> VoiceSelection {
        VoiceSelection {
            revision: self.selection_revision,
            key: self.displayed_key(),
            conversation: self
                .voice_conversation
                .open
                .then_some(self.voice_conversation.generation),
        }
    }

    pub(crate) fn toggle_voice_conversation(&mut self) {
        let open = !self.voice_conversation.open;
        let generation = self.voice_conversation.generation + 1;
        let deliveries = std::mem::take(&mut self.voice_conversation.deliveries);
        let next_delivery = self.voice_conversation.next_delivery;
        self.cancel_voice_capture();
        self.voice_conversation = VoiceConversation {
            open,
            generation,
            deliveries,
            next_delivery,
            ..VoiceConversation::default()
        };
        if open {
            if self.settings.open {
                self.close_settings();
            }
            self.usage_page.open = false;
            self.sync_voice_selection();
        }
    }

    fn voice_candidates(&self) -> Vec<VoiceCandidate> {
        let mut candidates = Vec::new();
        for session in &self.list.sessions {
            let key = ThreadKey::of(session);
            if !self.is_thread_anchor(&key) || threads::is_deleted(self.sidebar.store.threads.get(&key)) {
                continue;
            }
            let active = self.active_switch_session(session);
            candidates.push(VoiceCandidate {
                title: self.presented_title(session).to_owned(),
                folder: session.cwd.as_deref().and_then(folder_name),
                host: self.label("この PC").into(),
                agent: session_list::runtime_name(&active.agent).into(),
                status: voice_status(self.local_row_status(session)),
                key,
            });
        }
        for remote in self.remotes.iter().filter(|remote| remote.connected()) {
            for thread in crate::remote::sidebar_threads(&remote.panel.threads) {
                let key = remote.key(&thread.thread_id);
                if threads::is_deleted(self.sidebar.store.threads.get(&key)) {
                    continue;
                }
                let session = remote.session(&thread.thread_id);
                candidates.push(VoiceCandidate {
                    title: session
                        .map(|session| self.presented_title(session))
                        .or(thread.prompt_title.as_deref())
                        .unwrap_or(&thread.thread_id.0)
                        .to_owned(),
                    folder: session.and_then(|session| session.cwd.as_deref()).and_then(folder_name),
                    host: remote.location_label(&thread.location),
                    agent: thread.provider.as_str().to_owned(),
                    status: voice_status(remote.thread_status(&thread.thread_id)),
                    key,
                });
            }
        }
        if self.hermes.connected() {
            candidates.extend(self.hermes.turn_statuses().map(|(key, title, status)| VoiceCandidate {
                key,
                title: title.to_owned(),
                folder: None,
                agent: "Hermes".into(),
                host: "Hermes".into(),
                status: voice_status(status),
            }));
        }
        candidates
    }

    fn voice_target_available(&self, key: &ThreadKey) -> bool {
        if threads::is_deleted(self.sidebar.store.threads.get(key)) {
            return false;
        }
        if let Some(id) = self.hermes.selected.as_ref() {
            return self.hermes.connected() && hermes::hermes_key(id) == *key;
        }
        if let Some((remote, id)) = self.selected_remote() {
            return remote.connected() && remote.key(id) == *key && remote.panel.thread_info(&id.0).is_some();
        }
        self.selected_key().as_ref() == Some(key) && self.list.index_of(key).is_some()
    }

    pub(super) fn handle_voice_request(&mut self, text: &str) {
        self.sync_voice_selection();
        self.voice_conversation.notice = None;
        let previous = self.voice_conversation.pending.take();
        self.voice_conversation.choosing = false;
        let request = spoken::parse(text);
        let candidates = self.voice_candidates();
        let aliases: Vec<_> = candidates
            .iter()
            .map(|candidate| candidate.aliases(request.explicit_target || request.target.is_none(), self.label(candidate.status)))
            .collect();
        let matching = |name| spoken::matching(name, aliases.iter().map(Vec::as_slice));
        let bare = request.target.is_none() && matches!(request.action, Action::Send(_));
        let mut matches = request.target.map(matching).or_else(|| {
            bare.then(|| matching(request.raw_text.trim().trim_end_matches(['。', '？', '?', '.'])))
                .filter(|matches| matches.exact)
        });
        if !request.explicit_target {
            if let Some(matches) = &mut matches {
                if !matches.exact {
                    matches.candidates.clear();
                }
            }
        }
        let choosing = (bare && matches.is_some()) || matches!(request.action, Action::Select);
        let unmatched = matches.as_ref().is_some_and(|matches| matches.candidates.is_empty());
        let current = self
            .voice_selection()
            .key
            .filter(|key| self.voice_target_available(key));
        let mut action = match request.action {
            Action::Progress => VoiceAction::Progress,
            Action::Select if unmatched && !request.explicit_target => VoiceAction::Send(request.raw_text.into()),
            Action::Select => VoiceAction::Select,
            Action::Send(_) if unmatched => VoiceAction::Send(request.raw_text.into()),
            Action::Send(_) if choosing => VoiceAction::Select,
            Action::Send(instruction) => VoiceAction::Send(instruction.into()),
        };
        let mut raw_text = request.raw_text.into();
        let mut allow_auto = !unmatched && matches.as_ref().is_none_or(|matches| matches.exact);
        if let Some(PendingVoice::Choose {
            candidates: allowed,
            action: waiting,
            raw_text: waiting_text,
        }) = previous
        {
            if choosing && (!unmatched || request.explicit_target) {
                action = waiting;
                raw_text = waiting_text;
                allow_auto = false;
                if let Some(matches) = &mut matches {
                    matches
                        .candidates
                        .retain(|&index| allowed.contains(&candidates[index].key));
                }
                if matches.as_ref().is_none_or(|matches| matches.candidates.is_empty()) {
                    self.voice_conversation.notice = Some("会話が見つかりませんでした");
                    self.voice_conversation.pending = Some(PendingVoice::Choose {
                        candidates: allowed,
                        action,
                        raw_text,
                    });
                    self.voice_conversation.choosing = true;
                    return;
                }
            }
        }
        if unmatched && !request.explicit_target && current.is_some() {
            matches = None;
        }
        let indices = matches.as_ref().map(|matches| matches.candidates.as_slice());
        let target = match indices {
            Some([index]) => Some(candidates[*index].key.clone()),
            None => current,
            _ => None,
        };
        if let Some(target) = target {
            self.apply_voice_choice(target, action, allow_auto);
        } else {
            let choices = indices
                .filter(|indices| !indices.is_empty())
                .map(|indices| indices.iter().map(|&index| candidates[index].key.clone()).collect())
                .unwrap_or_else(|| candidates.into_iter().map(|candidate| candidate.key).collect());
            self.voice_conversation.notice = Some(match indices {
                Some([]) => "会話が見つかりませんでした",
                Some(_) => "候補の会話を選んでください",
                None => "送り先の会話を選んでください",
            });
            self.voice_conversation.pending = Some(PendingVoice::Choose {
                candidates: choices,
                action,
                raw_text,
            });
            self.voice_conversation.choosing = true;
        }
    }

    fn choose_voice_target(&mut self, key: ThreadKey) {
        self.sync_voice_selection();
        let action = match self.voice_conversation.pending.take() {
            Some(PendingVoice::Choose { candidates, action, .. }) if candidates.contains(&key) => action,
            Some(pending @ PendingVoice::Choose { .. }) => {
                self.voice_conversation.pending = Some(pending);
                return;
            }
            _ => VoiceAction::Select,
        };
        self.apply_voice_choice(key, action, false);
    }

    fn apply_voice_choice(&mut self, key: ThreadKey, action: VoiceAction, automatic: bool) {
        if self.displayed_key().as_ref() != Some(&key) {
            if let Some(id) = key.0.strip_prefix("hermes:") {
                if !self.hermes.connected() || self.select_hermes(id.to_owned(), None).is_err() {
                    self.voice_conversation.notice = Some("会話に接続できませんでした");
                    return;
                }
            } else {
                self.select_key(&key);
            }
        }
        self.sync_voice_selection();
        self.voice_conversation.choosing = false;
        self.voice_conversation.notice = None;
        if self.displayed_key().as_ref() != Some(&key) || !self.voice_target_available(&key) {
            self.voice_conversation.notice = Some("会話が見つかりませんでした");
            return;
        }
        match action {
            VoiceAction::Select => {}
            VoiceAction::Progress => self.read_voice_progress(),
            VoiceAction::Send(text) => {
                let auto =
                    automatic && self.fill.prefs.voice.conversation_auto_send && spoken::can_auto_send(&text);
                let owner = self.voice_selection();
                self.voice_conversation.pending = Some(PendingVoice::Confirm { owner, text });
                if self.voice_needs_input() {
                    self.read_voice_progress();
                    self.voice_conversation.notice = Some("確認が終わってから送ってください");
                } else if auto {
                    self.confirm_voice_send();
                }
            }
        }
    }

    fn voice_needs_input(&self) -> bool {
        self.has_open_approval()
            || self
                .displayed_turn()
                .is_some_and(|(_, status)| matches!(status, RowStatus::Attention(AttentionReason::Pending { .. })))
    }

    fn confirm_voice_send(&mut self) {
        let Some(PendingVoice::Confirm { owner, text }) = self.voice_conversation.pending.take() else {
            return;
        };
        let Some(key) = owner.key.as_ref() else {
            return;
        };
        if !self.voice_conversation.open || owner != self.voice_selection() {
            return;
        }
        if !self.voice_target_available(key) {
            self.voice_conversation.notice = Some("会話に接続できませんでした");
            self.voice_conversation.pending = Some(PendingVoice::Confirm { owner, text });
            return;
        }
        if self.voice_needs_input() {
            self.read_voice_progress();
            self.voice_conversation.notice = Some("確認が終わってから送ってください");
            self.voice_conversation.pending = Some(PendingVoice::Confirm { owner, text });
            return;
        }
        // Send using the conversation's normal mode while keeping its typed draft.
        let mut spoken = Composer::new();
        spoken.send_mode = self.composer.send_mode.clone();
        spoken.set_draft(text.clone());
        let original = std::mem::replace(&mut self.composer, spoken);
        let delivery = (self.displaying_hermes() || self.remote_selected.is_some())
            .then(|| self.start_voice_delivery(owner.clone(), text.clone()));
        let result = if let Some(id) = delivery {
            if self.displaying_hermes() {
                self.send_hermes(Some(id)).map(|()| true)
            } else {
                self.send_voice_remote(&text, id)
            }
        } else {
            self.send_composer_inner(false).map(|()| false)
        };
        self.composer = original;
        match (delivery, result) {
            (_, Ok(true)) => self.voice_conversation.notice = None,
            (Some(id), result) => self.finish_voice_delivery(id, result.map(|_| ())),
            (None, Ok(false)) => self.voice_conversation.notice = Some("指示を受け付けました"),
            (None, Err(_)) => {
                self.voice_conversation.notice = Some("音声の指示を送信できませんでした");
                self.voice_conversation.pending = Some(PendingVoice::Confirm { owner, text });
            }
        }
    }

    pub(super) fn start_voice_delivery(&mut self, owner: VoiceSelection, text: String) -> u64 {
        let title = self.displayed_turn().map(|(title, _)| title.to_owned())
            .or_else(|| owner.key.as_ref().map(|key| key.0.clone()))
            .unwrap_or_default();
        let id = self.voice_conversation.next_delivery;
        self.voice_conversation.next_delivery += 1;
        self.voice_conversation.deliveries.insert(id, VoiceDelivery {
            owner,
            text,
            title,
            state: VoiceDeliveryState::Sending,
        });
        id
    }

    pub(super) fn finish_voice_delivery(&mut self, id: u64, result: Result<(), String>) {
        let deliveries = &mut self.voice_conversation.deliveries;
        match result {
            Err(error) => {
                if let Some(delivery) = deliveries.get_mut(&id) {
                    delivery.state = VoiceDeliveryState::Confirm(error);
                }
            }
            Ok(()) => {
                if deliveries.remove(&id).is_some_and(|delivery| delivery.owner == self.voice_selection()) {
                    self.voice_conversation.notice = Some("指示を受け付けました");
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn assert_voice_delivery_failed(&self, id: u64, key: &ThreadKey, text: &str, error: &str) {
        let delivery = &self.voice_conversation.deliveries[&id];
        assert_eq!(delivery.owner.key.as_ref(), Some(key));
        assert_eq!(delivery.text, text);
        assert!(matches!(&delivery.state, VoiceDeliveryState::Confirm(reason) if reason == error));
    }

    #[cfg(test)]
    pub(super) fn voice_delivery_exists(&self, id: u64) -> bool {
        self.voice_conversation.deliveries.contains_key(&id)
    }

    fn retry_voice_delivery(&mut self, id: u64) {
        let Some(delivery) = self.voice_conversation.deliveries.get(&id) else { return };
        let VoiceDeliveryState::Confirm(_) = delivery.state else { return };
        let Some(key) = delivery.owner.key.clone() else { return };
        let text = delivery.text.clone();
        if !self.voice_candidates().iter().any(|candidate| candidate.key == key) {
            self.finish_voice_delivery(id, Err("会話に接続できませんでした".into()));
            return;
        }
        self.voice_conversation.pending = None;
        self.apply_voice_choice(key, VoiceAction::Send(text), false);
        if matches!(self.voice_conversation.pending, Some(PendingVoice::Confirm { .. })) {
            self.voice_conversation.deliveries.remove(&id);
            self.confirm_voice_send();
        }
    }

    fn send_voice_remote(&mut self, text: &str, delivery: u64) -> Result<bool, String> {
        let (remote, id) = self.selected_remote().ok_or("会話が見つかりませんでした")?;
        let thread = remote.panel.thread_info(&id.0).ok_or("会話が見つかりませんでした")?;
        if !queue_thread_busy(thread.status) {
            return self.send_remote_prompt(false, false, Some(delivery)).map(|()| true);
        }
        let caps = remote
            .panel
            .providers
            .iter()
            .find(|provider| provider.id == thread.provider)
            .map(|provider| provider.capabilities)
            .unwrap_or_else(Capabilities::none);
        match self.composer.send_mode.as_str() {
            "steer" if caps.steer => {
                let agent = remote.agent();
                let source = remote.thread_source(id);
                let thread = id.clone();
                let key = remote.key(id);
                let parts = LivePanel::prompt_parts(text, &[]);
                let pending = self.show_pending_prompt(&key, text, &[], false);
                self.queue_remote_composer(Some(key.clone()), false, Some(delivery), pending, move || {
                    agent.steer_thread(&thread, &parts)?;
                    Ok(Box::new(move |root| {
                        if let Some(remote) = root.remotes.iter_mut().find(|remote| remote.owns(&source)) {
                            remote.wait_for_child_queue_poll(source.thread);
                        }
                        root.thread_errors.remove(&key);
                        Ok(())
                    }))
                }).map(|()| true)
            }
            "now" if caps.mid_turn_prompt => self.send_remote_prompt(false, false, Some(delivery)).map(|()| true),
            _ => self.enqueue_draft(text, Vec::new()).map(|_| false),
        }
    }

    fn read_voice_progress(&mut self) {
        self.sync_voice_selection();
        if !self
            .displayed_key()
            .is_some_and(|key| self.voice_target_available(&key))
        {
            self.voice_conversation.notice = Some("会話を選んでください");
            return;
        }
        let Some((title, status)) = self.displayed_turn() else {
            return;
        };
        let lang = self.fill.prefs.language;
        let transcript = self.voice_transcript();
        let reply = transcript.and_then(spoken::latest_reply);
        let waiting = transcript.is_none();
        let summary = if waiting {
            self.label("進捗を読み込んでいます").to_owned()
        } else {
            spoken::progress(lang, title, voice_status(status), reply)
        };
        self.voice_conversation.waiting_progress = waiting;
        if waiting {
            self.voice_conversation.summary = Some(summary);
            return;
        }
        self.voice_conversation.summary = Some(summary.clone());
        self.voice_conversation.say(lang, summary);
    }

    fn sync_voice_selection(&mut self) -> bool {
        if !self.voice_conversation.open {
            return false;
        }
        let selection = self.voice_selection();
        if self.voice_conversation.selection.as_ref() == Some(&selection) {
            return false;
        }
        self.voice_conversation.selection = Some(selection);
        self.voice_conversation.pending = None;
        self.voice_conversation.notice = None;
        self.voice_conversation.summary = None;
        self.voice_conversation.waiting_progress = false;
        self.voice_conversation.stop_speech();
        self.voice_conversation.last_reply = self.completed_voice_reply().map(|(stamp, _)| stamp);
        true
    }

    fn voice_transcript(&self) -> Option<&Session> {
        if self.desktop_services
            && !self.displaying_hermes()
            && self.remote_selected.is_none()
            && !self.showing_external_thread()
            && self.list.selected_detail().is_none()
            && self.provider_switch_transcript().is_none()
            && !self
                .refresh
                .detail
                .as_ref()
                .is_some_and(|(loaded, _)| self.selected_key().as_ref() == Some(loaded))
        {
            return None;
        }
        self.transcript_session()
    }

    fn completed_voice_reply(&self) -> Option<(ReplyStamp, Option<&str>)> {
        let session = self.voice_transcript()?;
        let completed = session
            .turns
            .iter()
            .rev()
            .find(|turn| turn.status == TurnStatus::Completed);
        let stamp = ReplyStamp {
            session: session.id.0.clone(),
            turn: completed.map(|turn| (turn.index, turn.completed_at)),
        };
        Some((stamp, completed.and_then(spoken::turn_reply)))
    }

    pub(super) fn poll_voice_conversation(&mut self) -> bool {
        if !self.voice_conversation.open {
            return false;
        }
        let mut changed = self.sync_voice_selection();
        if let Some((_, result)) = &self.voice_conversation.speech {
            let failure = match result.try_recv() {
                Ok(result) => Some(result != "sent"),
                Err(mpsc::TryRecvError::Disconnected) => Some(true),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(failure) = failure {
                self.voice_conversation.stop_speech();
                if failure {
                    self.voice_conversation.notice = Some("読み上げられませんでした");
                }
                changed = true;
            }
        }
        let Some(key) = self.displayed_key().filter(|key| self.voice_target_available(key)) else {
            self.voice_conversation.stop_speech();
            return changed;
        };
        if self.voice_capture_active() {
            return changed;
        }
        let Some((stamp, reply)) = self.completed_voice_reply() else {
            return changed;
        };
        if self.voice_conversation.waiting_progress {
            self.voice_conversation.last_reply = Some(stamp);
            self.read_voice_progress();
            return true;
        }
        if let (Some(previous), Some(reply)) = (&self.voice_conversation.last_reply, reply) {
            if previous != &stamp && !self.thread_muted(&key) {
                if let Some((title, status)) = self.displayed_turn() {
                    let lang = self.fill.prefs.language;
                    let summary = spoken::progress(lang, title, voice_status(status), Some(reply));
                    self.voice_conversation.summary = Some(summary.clone());
                    self.voice_conversation.say(lang, summary);
                    changed = true;
                }
            }
        }
        self.voice_conversation.last_reply = Some(stamp);
        changed
    }

    pub(super) fn render_voice_conversation(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let voice = &self.voice_conversation;
        if !voice.open {
            return None;
        }
        let theme = Theme::current();
        let selection = self.voice_selection();
        let current = voice.selection.as_ref() == Some(&selection);
        let target = selection.key.as_ref().filter(|key| self.voice_target_available(key));
        let selected = target.and_then(|_| self.displayed_turn());
        let choose = voice_control(
            cx,
            theme,
            "voice-choose",
            self.label("会話を選ぶ"),
            ButtonVariant::Secondary,
            |root| {
                root.sync_voice_selection();
                root.voice_conversation.choosing = !root.voice_conversation.choosing;
                root.voice_conversation.pending = None;
                root.voice_conversation.notice = None;
            },
        );
        let controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(SP_1)
            .child(command_button(
                cx,
                "voice.toggle",
                self.label(self.voice_record_button()),
                theme,
            ))
            .child(choose)
            .when(selected.is_some() && !self.voice_capture_active(), |bar| {
                bar.child(voice_control(
                    cx,
                    theme,
                    "voice-progress",
                    self.label("進捗を聞く"),
                    ButtonVariant::Secondary,
                    Self::read_voice_progress,
                ))
            })
            .when(
                current && voice.summary.is_some() && !voice.waiting_progress && !self.voice_capture_active(),
                |bar| {
                    bar.child(voice_control(
                        cx,
                        theme,
                        "voice-repeat",
                        self.label("もう一度読み上げる"),
                        ButtonVariant::Ghost,
                        |root| {
                            root.sync_voice_selection();
                            if let Some(text) = root.voice_conversation.summary.clone() {
                                root.voice_conversation.say(root.fill.prefs.language, text);
                            }
                        },
                    ))
                },
            )
            .when(current && (voice.speech.is_some() || voice.waiting_progress), |bar| {
                bar.child(voice_control(
                    cx,
                    theme,
                    "voice-stop-speaking",
                    self.label("読み上げを止める"),
                    ButtonVariant::Ghost,
                    |root| {
                        if std::mem::take(&mut root.voice_conversation.waiting_progress) {
                            root.voice_conversation.summary = None;
                        }
                        root.voice_conversation.stop_speech();
                    },
                ))
            });
        let mut panel = ui::popover_surface(theme)
            .id("voice-conversation-panel")
            .debug_selector(|| "voice-conversation-panel".into())
            .mx(SP_3)
            .my(SP_2)
            .p(SP_3)
            .flex()
            .flex_col()
            .gap(SP_2)
            .max_h(gpui::relative(0.55))
            .overflow_y_scroll()
            .text_size(TEXT_SM)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(SP_2)
                    .child(
                        div()
                            .flex_1()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(self.label("音声会話")),
                    )
                    .child(
                        ui::icon_close_button("voice-conversation-close", self.label("閉じる"), theme).on_click(
                            cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.activate_from_button("voice.conversation", window, cx);
                            }),
                        ),
                    ),
            )
            .child(controls);
        if let Some((title, status)) = selected {
            let host = self
                .selected_remote()
                .map(|(remote, _)| remote.remote.name.as_str())
                .unwrap_or_else(|| {
                    if self.displaying_hermes() {
                        "Hermes"
                    } else {
                        self.label("この PC")
                    }
                });
            panel = panel.child(crate::theme::single_line(format!(
                "{title} · {host} · {}",
                self.label(voice_status(status))
            )));
        }
        if current {
            panel = panel
                .children(
                    voice
                        .notice
                        .map(|notice| div().whitespace_normal().child(self.label(notice))),
                )
                .children(
                    voice
                        .summary
                        .as_ref()
                        .map(|summary| div().whitespace_normal().child(summary.clone())),
                );
        }
        if voice.choosing || target.is_none() {
            let choices = self.voice_candidates();
            let keys = match &voice.pending {
                Some(PendingVoice::Choose { candidates, raw_text, .. }) if current => {
                    panel = panel.child(div().whitespace_normal().child(raw_text.clone()));
                    Some(candidates)
                }
                _ => None,
            };
            let mut rows = choices
                .into_iter()
                .filter(|item| keys.is_none_or(|keys| keys.contains(&item.key)))
                .peekable();
            if rows.peek().is_none() {
                panel = panel.child(self.label("つながっている会話はありません"));
            }
            panel = panel.children(rows.map(|item| {
                let key = item.key;
                let details = [
                    item.folder.as_deref(),
                    Some(item.agent.as_str()),
                    Some(item.host.as_str()),
                    Some(self.label(item.status)),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                ui::choice_row(
                    SharedString::from(format!("voice-target-{}", key.0)),
                    item.title,
                    details,
                    target == Some(&key),
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.choose_voice_target(key.clone());
                    cx.notify();
                }))
            }));
        }
        if let Some(PendingVoice::Confirm { owner, text }) = &voice.pending {
            if *owner == selection {
                let (expected_owner, expected_text) = (owner.clone(), text.clone());
                panel = panel.child(div().whitespace_normal().child(text.clone()))
                    .child(div().flex().flex_wrap().gap(SP_2)
                        .child(voice_control(cx, theme, "voice-confirm-send", self.label("送信"), ButtonVariant::Primary,
                            move |root| {
                                if matches!(&root.voice_conversation.pending, Some(PendingVoice::Confirm { owner, text })
                                    if *owner == expected_owner && *text == expected_text) {
                                    root.confirm_voice_send();
                                }
                            }))
                        .child(voice_control(cx, theme, "voice-cancel-send", self.label("キャンセル"), ButtonVariant::Ghost,
                            |root| {
                                root.voice_conversation.pending = None;
                                root.voice_conversation.notice = None;
                            })));
            }
        }
        panel = panel.children(voice.deliveries.iter().map(|(&id, delivery)| {
            let row = div().flex().flex_col().gap(SP_1)
                .child(crate::theme::single_line(delivery.title.clone()))
                .child(div().whitespace_normal().child(delivery.text.clone()));
            match &delivery.state {
                VoiceDeliveryState::Sending => row.child(self.label("送信中")),
                VoiceDeliveryState::Confirm(error) => row
                    .child(div().whitespace_normal().child(hisyocode_core::i18n::format_error(
                        self.fill.prefs.language, error,
                    )))
                    .child(div().flex().flex_wrap().gap(SP_2)
                        .child(voice_control(cx, theme, format!("voice-retry-{id}"), self.label("送信"),
                            ButtonVariant::Primary, move |root| root.retry_voice_delivery(id)))
                        .child(voice_control(cx, theme, format!("voice-dismiss-{id}"), self.label("キャンセル"),
                            ButtonVariant::Ghost, move |root| {
                                root.voice_conversation.deliveries.remove(&id);
                            }))),
            }
        }));
        Some(panel)
    }
}

fn voice_control(
    cx: &mut Context<RootView>,
    theme: Theme,
    id: impl Into<SharedString>,
    label: &'static str,
    variant: ButtonVariant,
    action: impl Fn(&mut RootView) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let id = id.into();
    ui::compact_button(id.clone(), label, variant, false, true, theme)
        .debug_selector(move || id.to_string())
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            action(root);
            cx.notify();
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript, ItemKind, ItemPhase, TurnOutcome};

    #[test]
    fn spoken_progress_examples_use_the_current_or_named_conversation() {
        let selected = test_session("selected", "作業", TurnStatus::Completed);
        let billing = test_session("billing", "請求", TurnStatus::Completed);
        let (selected_key, billing_key) = (ThreadKey::of(&selected), ThreadKey::of(&billing));
        let mut root = RootView::with_sessions(vec![selected, billing]);
        root.select_key(&selected_key);
        root.toggle_voice_conversation();

        for text in ["現在の進捗を教えて", "今の状況を教えて"] {
            root.handle_voice_request(text);
            assert_eq!(root.displayed_key().as_ref(), Some(&selected_key));
            assert!(root.voice_conversation.summary.as_deref().unwrap().contains("作業"));
        }
        root.handle_voice_request("請求に現在の進捗を教えて");
        assert_eq!(root.displayed_key().as_ref(), Some(&billing_key));
        assert!(root.voice_conversation.summary.as_deref().unwrap().contains("請求"));
    }

    #[test]
    fn ordinary_instructions_keep_the_entire_utterance_and_exact_names_switch_conversations() {
        let selected = test_session("selected", "作業", TurnStatus::Completed);
        let tests = test_session("tests", "テスト計画", TurnStatus::Completed);
        let billing = test_session("billing", "請求", TurnStatus::Completed);
        let english = test_session("english", "Billing", TurnStatus::Completed);
        let (selected_key, billing_key, english_key) =
            (ThreadKey::of(&selected), ThreadKey::of(&billing), ThreadKey::of(&english));
        let mut root = RootView::with_sessions(vec![selected, tests, billing, english]);
        root.select_key(&selected_key);
        root.toggle_voice_conversation();
        for instruction in [
            "READMEに使い方を追記して",
            "次にテストを実行して",
            "テストに失敗した理由を調べて",
            "設定ファイルを開いて",
            "mainに切り替えて",
            "Open the config file and fix the typo.",
        ] {
            root.handle_voice_request(instruction);
            assert_eq!(root.displayed_key().as_ref(), Some(&selected_key));
            assert!(matches!(&root.voice_conversation.pending,
                Some(PendingVoice::Confirm { owner, text })
                    if *owner == root.voice_selection() && text == instruction));
        }
        root.handle_voice_request("請求にテストも足して");
        assert_eq!(root.displayed_key().as_ref(), Some(&billing_key));
        assert!(matches!(&root.voice_conversation.pending,
            Some(PendingVoice::Confirm { text, .. }) if text == "テストも足して"));
        root.select_key(&selected_key);
        root.handle_voice_request("請求を開いて");
        assert_eq!(root.displayed_key().as_ref(), Some(&billing_key));
        assert!(root.voice_conversation.pending.is_none());
        root.handle_voice_request("open ＢＩＬＬＩＮＧ");
        assert_eq!(root.displayed_key().as_ref(), Some(&english_key));
        root.handle_voice_request("請求。");
        assert_eq!(root.displayed_key().as_ref(), Some(&billing_key));
        root.handle_voice_request("経理を選んで");
        assert!(matches!(&root.voice_conversation.pending,
            Some(PendingVoice::Choose { raw_text, action: VoiceAction::Select, .. }) if raw_text == "経理を選んで"));
        root.choose_voice_target(english_key);
        assert!(root.voice_conversation.pending.is_none());

        let instruction = "経理の会話にテストを足して";
        root.handle_voice_request(instruction);
        assert!(matches!(&root.voice_conversation.pending,
            Some(PendingVoice::Choose { raw_text, .. }) if raw_text == instruction));
        root.choose_voice_target(billing_key);
        assert!(matches!(&root.voice_conversation.pending,
            Some(PendingVoice::Confirm { text, .. }) if text == instruction));

        let progress = "経理の状況を教えて";
        root.handle_voice_request(progress);
        assert!(matches!(&root.voice_conversation.pending,
            Some(PendingVoice::Choose { raw_text, action: VoiceAction::Progress, .. }) if raw_text == progress));
    }

    #[test]
    fn current_references_and_ordinary_english_requests_confirm_on_the_selected_conversation() {
        let selected = test_session("selected", "作業", TurnStatus::Completed);
        let readme = test_session("readme", "README 更新", TurnStatus::Completed);
        let selected_key = ThreadKey::of(&selected);
        let mut root = RootView::with_sessions(vec![selected, readme]);
        root.select_key(&selected_key);
        root.toggle_voice_conversation();

        let tell = "Tell me how to run the tests.";
        let ask = "Ask me to confirm before deleting files.";
        for (instruction, expected_text) in [
            ("この会話にテストを足して", "テストを足して"),
            ("今の会話にテストを足して", "テストを足して"),
            ("選択中の会話にテストを足して", "テストを足して"),
            (tell, tell),
            (ask, ask),
        ] {
            root.handle_voice_request(instruction);
            assert_eq!(root.displayed_key().as_ref(), Some(&selected_key), "{instruction}");
            assert!(matches!(&root.voice_conversation.pending,
                Some(PendingVoice::Confirm { owner, text })
                    if owner.key.as_ref() == Some(&selected_key) && text == expected_text), "{instruction}");
        }
    }

    #[test]
    fn failed_remote_voice_sends_preserve_the_typed_draft_and_return_to_confirmation() {
        use hisyocode_core::agent::{Availability, ProviderInfo};

        for (status, mode) in [(SessionStatus::Idle, "now"), (SessionStatus::Running, "steer")] {
            // A bound socket with no HTTP server rejects the request when the socket is closed.
            let endpoint = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut root = RootView::with_sessions(Vec::new());
            root.set_remotes(vec![Remote {
                id: "laptop".into(),
                name: "Laptop".into(),
                origin: format!("http://{}", endpoint.local_addr().unwrap()),
                token: String::new(),
                routes: Vec::new(),
            }]);
            let remote = &mut root.remotes[0];
            remote.state = crate::remote::RemoteState::Connected;
            let id = ThreadId("billing-remote".into());
            let key = remote.key(&id);
            let provider = ProviderId("codex".into());
            remote.panel.providers.push(ProviderInfo {
                id: provider.clone(),
                availability: Availability::Ready { version: "test".into() },
                capabilities: Capabilities::all(),
            });
            remote.panel.threads.push(ThreadInfo {
                thread_id: id,
                parent: None,
                delegated: false,
                provider,
                account_profile: None,
                native_session_id: None,
                status,
                pending_approvals_count: 0,
                started_at_ms: 0,
                location: Location::Native,
                supports_images: false,
                prompt_title: Some("請求".into()),
                available_commands: None,
                sidebar: None,
            });
            root.select_key(&key);
            root.toggle_voice_conversation();
            root.composer.set_draft("Typed draft");
            root.composer.send_mode = mode.into();
            root.handle_voice_request("テストも足して");
            root.confirm_voice_send();
            assert!(matches!(root.voice_conversation.deliveries[&0].state, VoiceDeliveryState::Sending));
            assert_eq!(root.composer.draft, "Typed draft");

            drop(endpoint);
            let complete = root.take_remote_job().unwrap()().unwrap();
            root.remote_busy = false;
            complete(&mut root).unwrap();
            let error = root.thread_errors[&key].clone();
            root.assert_voice_delivery_failed(0, &key, "テストも足して", &error);
            assert_eq!(root.composer.draft, "Typed draft");
            assert_eq!(root.voice_conversation.notice, None);
            root.retry_voice_delivery(0);
            assert!(!root.voice_delivery_exists(0));
            assert!(matches!(root.voice_conversation.deliveries[&1].state, VoiceDeliveryState::Sending));
        }
    }

    #[test]
    fn ambiguous_local_and_remote_targets_require_a_choice_and_confirmation() {
        let local = test_session("billing-local", "Billing", TurnStatus::Completed);
        let local_key = ThreadKey::of(&local);
        let mut root = RootView::with_sessions(vec![local]);
        root.select_key(&local_key);
        root.set_remotes(vec![Remote {
            id: "laptop".into(),
            name: "Laptop".into(),
            origin: "http://127.0.0.1:1".into(),
            token: String::new(),
            routes: Vec::new(),
        }]);
        let remote = &mut root.remotes[0];
        remote.state = crate::remote::RemoteState::Connected;
        let remote_thread = ThreadId("billing-remote".into());
        let remote_key = remote.key(&remote_thread);
        remote.panel.threads.push(ThreadInfo {
            thread_id: remote_thread,
            parent: None,
            delegated: false,
            provider: ProviderId("codex".into()),
            account_profile: None,
            native_session_id: None,
            status: SessionStatus::Running,
            pending_approvals_count: 0,
            started_at_ms: 0,
            location: Location::Native,
            supports_images: false,
            prompt_title: Some("Billing".into()),
            available_commands: None,
            sidebar: None,
        });
        root.fill.prefs.voice.conversation_auto_send = true;
        root.toggle_voice_conversation();
        root.handle_voice_request("Tell Billing to summarize your progress");
        let Some(PendingVoice::Choose { candidates, .. }) = &root.voice_conversation.pending else {
            panic!("expected local and remote choices");
        };
        assert_eq!(candidates, &[local_key, remote_key.clone()]);
        assert!(root.queue.threads.is_empty());
        root.handle_voice_request("select Laptop");
        assert_eq!(root.displayed_key(), Some(remote_key.clone()));
        assert!(matches!(
            root.voice_conversation.pending,
            Some(PendingVoice::Confirm { .. })
        ));
        assert!(root.queue.threads.is_empty());
        root.composer.send_mode = "queue".into();
        root.confirm_voice_send();
        let queued = &root.queue.threads[&remote_key].items;
        assert_eq!(queued[0].text, "summarize your progress");
    }

    #[test]
    fn finishing_old_recordings_and_confirmations_cannot_send_after_selection_changes() {
        let first = test_session("first", "First", TurnStatus::Running);
        let second = test_session("second", "Second", TurnStatus::Running);
        let (first_key, second_key) = (ThreadKey::of(&first), ThreadKey::of(&second));
        let mut root = RootView::with_sessions(vec![first, second]);
        root.select_key(&first_key);
        root.toggle_voice_conversation();
        let capture = root.voice_selection();
        root.handle_voice_request("Keep working");
        assert!(root.voice_conversation.pending.is_some());
        root.select_key(&second_key);
        root.select_key(&first_key);
        root.confirm_voice_send();
        root.finish_voice_transcript(capture, "Keep working");
        assert!(root.voice_conversation.pending.is_none());
        assert!(root.queue.threads.is_empty());

        let capture = root.voice_selection();
        root.toggle_voice_conversation();
        root.toggle_voice_conversation();
        root.finish_voice_transcript(capture, "Keep working");
        assert!(root.voice_conversation.pending.is_none());
    }

    #[test]
    fn waits_for_approval_and_keeps_destructive_requests_for_manual_confirmation() {
        let waiting = test_session("waiting", "Waiting", TurnStatus::WaitingApproval);
        let key = ThreadKey::of(&waiting);
        let mut root = RootView::with_sessions(vec![waiting]);
        root.select_key(&key);
        root.fill.prefs.voice.conversation_auto_send = true;
        root.toggle_voice_conversation();
        root.handle_voice_request("Summarize your progress");
        assert!(matches!(
            root.voice_conversation.pending,
            Some(PendingVoice::Confirm { .. })
        ));
        assert_eq!(root.voice_conversation.notice, Some("確認が終わってから送ってください"));
        assert_eq!(root.voice_conversation.spoken.len(), 1);
        root.confirm_voice_send();
        assert!(root.queue.threads.is_empty());

        root.list.selected_session_mut().unwrap().turns[0].status = TurnStatus::Running;
        root.handle_voice_request("Delete the repository");
        assert!(matches!(
            root.voice_conversation.pending,
            Some(PendingVoice::Confirm { .. })
        ));
        assert!(root.queue.threads.is_empty());
        root.composer.send_mode = "queue".into();
        root.handle_voice_request("Summarize your progress");
        assert_eq!(root.queue.threads[&key].items[0].text, "Summarize your progress");
    }

    #[test]
    fn confirmed_voice_prompt_and_reply_replay_in_the_original_conversation() {
        use hisyocode_core::event_replay;
        let base = tempfile::tempdir().unwrap();
        let thread = ThreadId("voice-original".into());
        let mut script = FakeScript::new("native-voice");
        script.rules.push(FakeRule {
            text: "Continue with the tests.".into(),
            events: vec![
                AgentEvent::TurnStarted {
                    turn_id: "voice-reply".into(),
                },
                AgentEvent::Item {
                    turn_id: "voice-reply".into(),
                    item_id: "answer".into(),
                    phase: ItemPhase::Completed,
                    kind: ItemKind::AgentMessage,
                    text: "The tests passed.".into(),
                    exit_code: None,
                    outcome: None,
                },
                AgentEvent::TurnCompleted {
                    turn_id: "voice-reply".into(),
                    outcome: TurnOutcome::Completed,
                },
            ],
        });
        let mut original = test_session(&thread.0, "Billing", TurnStatus::Completed);
        original.agent = AgentKind::Other("fake".into());
        let key = ThreadKey::of(&original);
        let mut root =
            RootView::with_sessions(vec![original, test_session("other", "Other", TurnStatus::Completed)]);
        root.live = LivePanel::fake(script);
        root.term_base = Some(base.path().to_path_buf());
        let supervisor = root.live.supervisor_handle().unwrap();
        event_replay::persist_supervised(base.path().to_path_buf(), &supervisor);
        let (tx, rx) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| {
            if matches!(event.event, AgentEvent::TurnCompleted { .. }) {
                let _ = tx.send(event.thread_id.clone());
            }
        }));
        supervisor
            .start_reserved(
                &ProviderId("fake".into()),
                StartParams {
                    project: None,
                    account_profile: None,
                    side_session: false,
                    cwd: base.path().to_path_buf(),
                    additional_folders: Vec::new(),
                    model: None,
                    effort: None,
                    permission_mode: hisyocode_core::session::PermissionMode::Supervised,
                    initial_prompt: None,
                    resume_native_id: None,
                    fork_from_native_id: None,
                    service_tier: None,
                    location: Location::Native,
                },
                thread.clone(),
            )
            .unwrap();
        root.live.refresh();
        root.select_key(&key);
        root.fill.prefs.language = UiLanguage::En;
        root.fill.prefs.voice.conversation_auto_send = false;
        root.composer.set_draft("My typed draft");
        root.toggle_voice_conversation();
        root.handle_voice_request("Tell Billing to Continue with the tests.");
        assert!(matches!(
            root.voice_conversation.pending,
            Some(PendingVoice::Confirm { .. })
        ));
        assert!(rx.try_recv().is_err());
        root.confirm_voice_send();
        assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), thread);
        assert_eq!(root.composer.draft, "My typed draft");
        let session = event_replay::replay(base.path(), &thread.0).unwrap();
        assert!(
            session.turns.iter().flat_map(|turn| &turn.items).any(|item| {
                matches!(item, TurnItem::UserMessage { text } if text == "Continue with the tests.")
            })
        );
        assert_eq!(spoken::latest_reply(&session), Some("The tests passed."));
        let (session, _) = session_list::finish_owned_thread(base.path(), &thread.0, session);
        root.list.set_detail(session);
        root.poll_voice_conversation();
        assert!(
            root.voice_conversation
                .spoken
                .last()
                .unwrap()
                .ends_with("The tests passed.")
        );
        let spoke = root.voice_conversation.spoken.len();
        root.poll_voice_conversation();
        assert_eq!(root.voice_conversation.spoken.len(), spoke);
        root.handle_voice_request("status of Billing");
        assert_eq!(root.voice_conversation.spoken.len(), spoke + 1);
        assert!(
            root.voice_conversation
                .summary
                .as_deref()
                .unwrap()
                .contains("Latest reply")
        );
    }

    #[gpui::test]
    fn shortcut_opens_panel_and_english_controls(cx: &mut gpui::TestAppContext) {
        let mut root = RootView::with_sessions(vec![test_session("local", "Billing", TurnStatus::Completed)]);
        root.list.select(0);
        root.fill.prefs.language = UiLanguage::En;
        let (view, cx) = cx.add_window_view(|_, _| root);
        view.update(cx, |root, cx| {
            assert_eq!(root.label("音声会話"), "Voice conversation");
            assert_eq!(root.label("もう一度読み上げる"), "Read aloud again");
            assert_eq!(
                root.label("音声の指示を送信できませんでした"),
                "Could not send the spoken instruction"
            );
            assert!(root.render_voice_conversation(cx).is_none());
            root.handle_key("f8").unwrap();
            assert!(root.render_voice_conversation(cx).is_some());
            root.handle_key("f8").unwrap();
            assert!(root.render_voice_conversation(cx).is_none());
        });
    }
}
