use super::plugin_host::NativePlugin;
use crate::composer::PromptStash;
use std::collections::{BTreeSet, VecDeque};
use super::sidebar_reorder::{drag_handle, reorder_target, SidebarItem};
use super::{
    disclosure_icon, dispatch_icon_button, input_field, Focus, InputField, RootView, Theme,
    TurnProgress,
};
use crate::session_list::TranscriptPlan;
use crate::ui::{icon_button, provider_logo, ButtonVariant, Icon, ProviderAsset};
use gpui::prelude::*;
use gpui::{div, px, rgb, AnyElement, ClickEvent, ClipboardItem, Context, SharedString};
use hisyocode_core::agent::{ApprovalKind, ApprovalRequest, SlashCommand};
use hisyocode_core::hermes::{
    self, Action, Capabilities, Client, Config, DetailDisplay, SessionRow, Status, Update,
};
use hisyocode_core::session::Session;
use hisyocode_core::sidebar_plugins::SidebarBlock;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::notify::Kind;

const ID: &str = "hermes";
const LOGO: ProviderAsset = ProviderAsset {
    id: ID,
    path: "providers/nousresearch.svg",
    bytes: include_bytes!("../assets/providers/nousresearch.svg"),
    color: false,
};

pub(super) struct HermesPlugin;

impl NativePlugin for HermesPlugin {
    fn id(&self) -> &'static str {
        ID
    }

    fn logo(&self) -> Option<&'static ProviderAsset> {
        Some(&LOGO)
    }

    fn enabled(&self, root: &RootView) -> bool {
        root.hermes.enabled()
    }

    fn toggle(&self, root: &mut RootView) -> Result<(), String> {
        root.toggle_hermes()
    }

    fn select(&self, root: &mut RootView) -> Result<(), String> {
        root.leave_plugin();
        root.plugins.config.state_mut(ID).collapsed = false;
        let _ = root.save_plugins_config();
        if !root.hermes.panel_dismissed {
            root.open_hermes_panel();
        }
        Ok(())
    }

    fn render_sidebar(&self, root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> AnyElement {
        root.render_hermes_group(theme, cx)
    }

    fn render_settings(&self, root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> AnyElement {
        root.render_hermes_settings(theme, cx)
    }

    fn field_text<'a>(&self, root: &'a RootView, key: &str) -> &'a str {
        match key {
            "host" => &root.hermes.host,
            "profile" => &root.hermes.profile,
            _ => "",
        }
    }

    fn set_field_text(&self, root: &mut RootView, key: &str, text: String) {
        match key {
            "host" => root.hermes.host = text,
            "profile" => root.hermes.profile = text,
            _ => {}
        }
    }

    fn submit_field(&self, root: &mut RootView, _key: &str) -> Result<(), String> {
        root.save_hermes(root.hermes.enabled())
    }
}

#[derive(Default)]
struct HermesSidebar {
    expanded: bool,
}

fn logo(root: &RootView) -> Option<gpui::Div> {
    let icon = root.plugins.descriptor(ID)?.icon.as_deref()?;
    provider_logo(icon, px(14.))
}

#[derive(Default)]
pub(crate) struct HermesPanel {
    config: Config,
    client: Option<Client<HermesTranscript>>,
    status: Option<Status>,
    caps: Capabilities,
    commands: Vec<SlashCommand>,
    rows: Vec<SessionRow>,
    has_listing: bool,
    unread_badges: std::cell::Cell<Option<(u64, (u64, u64))>>,
    detail: Option<DetailDisplay>,
    progress: Option<TurnProgress>,
    pub(super) transcript_plan: Option<TranscriptPlan>,
    pub(super) transcript_revision: u64,
    next_generation: u64,
    selection_generation: u64,
    loading_transcript: bool,
    pub(super) selected: Option<String>,
    pub(crate) editing: Option<InputField>,
    pub(super) host: String,
    pub(super) profile: String,
    pub(super) panel_dismissed: bool,
    pub(super) panel_scroll: gpui::ScrollHandle,
    sending: bool,
    voice_submission: Option<u64>,
    in_flight_draft: Option<(String, PromptStash)>,
    pending_sends: VecDeque<PendingHermesSend>,
    create_selection: Option<(Option<ThreadKey>, u64)>,
    pub(super) approval_answer_pending: bool,
    answers: Vec<String>,
    completed_pushed: BTreeSet<String>,
    announced_requests: std::collections::HashMap<String, BTreeSet<String>>,
    failed_turns: std::collections::HashMap<String, u64>,
    #[cfg(test)]
    test_actions: Option<std::sync::mpsc::Sender<Action>>,
}

struct PendingHermesSend {
    session: String,
    text: String,
    voice: Option<u64>,
    draft: Option<PromptStash>,
}

struct HermesTranscript {
    detail: DetailDisplay,
    progress: Option<TurnProgress>,
    plan: TranscriptPlan,
}

pub(super) fn active_turn(session: &Session) -> Option<&hisyocode_core::session::Turn> {
    session.turns.iter().rev().find(|turn| turn.status.is_active())
}

impl HermesTranscript {
    fn prepare(detail: DetailDisplay) -> Self {
        let session = &detail.session;
        let progress = active_turn(session).map(TurnProgress::from_turn);
        let plan = TranscriptPlan::prepare(session, None);
        Self { detail, progress, plan }
    }
}

impl HermesPanel {
    pub(super) fn new() -> Self {
        Self {
            host: Config::default().host,
            ..Self::default()
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.config.enabled
    }

    #[cfg(test)]
    pub(super) fn enable_for_sidebar_test(&mut self) {
        self.config.enabled = true;
    }

    fn configure(&mut self, config: Config) {
        self.stop();
        self.status = config.enabled.then_some(Status::Connecting);
        self.host = config.host.clone();
        self.profile = config.profile.clone();
        self.client = config.enabled.then(|| {
            Client::start_with_detail(config.clone(), HermesTranscript::prepare)
        });
        self.config = config;
        self.rows.clear();
        self.has_listing = false;
        self.unread_badges.set(None);
        self.selected = None;
        self.clear_detail();
        self.caps = Capabilities::default();
        self.sending = false;
        self.voice_submission = None;
        self.in_flight_draft = None;
        self.pending_sends.clear();
        self.create_selection = None;
    }

    pub(super) fn stop(&mut self) {
        if let Some(client) = self.client.take() {
            client.stop_background();
        }
    }

    fn clear_detail(&mut self) {
        self.transcript_revision += 1;
        self.detail = None;
        self.commands.clear();
        self.progress = None;
        self.transcript_plan = None;
        self.loading_transcript = false;
        self.approval_answer_pending = false;
        self.answers.clear();
    }

    fn label(&self) -> String {
        self.status
            .as_ref()
            .map_or_else(|| "オフ".into(), Status::label)
    }

    fn row(&self, id: &str) -> Option<&SessionRow> {
        self.rows.iter().find(|row| row.id == id)
    }

    fn action(&self, action: Action) -> Result<(), String> {
        if !matches!(&self.status, Some(Status::Connected(_))) {
            return Err(self.label());
        }
        #[cfg(test)]
        if let Some(sender) = &self.test_actions {
            return sender.send(action).map_err(|_| "Hermes に未接続".to_owned());
        }
        self.client
            .as_ref()
            .ok_or("Hermes に未接続")?
            .send(action)
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = hisyocode_core::threads::ThreadKey> + '_ {
        self.rows.iter().map(|row| hermes_key(&row.id))
    }

    pub(super) fn waiting_keys(&self) -> Vec<hisyocode_core::threads::ThreadKey> {
        let visible = hermes::filter_rows(&self.rows, &self.config.source_filter);
        let mut ids: Vec<_> = visible.iter().filter(|row| row.waiting).map(|row| row.id.clone()).collect();
        ids.sort();
        ids.into_iter().map(|id| hermes_key(&id)).collect()
    }

    pub(super) fn title(&self, id: &str) -> &str {
        self.row(id).map_or("Hermes", |row| row.title.as_str())
    }

    fn row_turn_status(&self, row: &SessionRow) -> crate::session_list::RowStatus {
        use crate::session_list::{AttentionReason, RowStatus};
        if self.failed_turns.contains_key(&row.id) {
            RowStatus::Attention(AttentionReason::Failure)
        } else if row.waiting {
            RowStatus::Attention(AttentionReason::Pending { approvals: 1, questions: 0 })
        } else if row.running {
            RowStatus::Running
        } else {
            RowStatus::Completed
        }
    }

    pub(super) fn turn_status(&self, id: &str) -> Option<crate::session_list::RowStatus> {
        self.row(id).map(|row| self.row_turn_status(row)).or_else(|| {
            let detail = self.detail.as_ref().filter(|detail| detail.session.id.0 == id)?;
            Some(crate::session_list::row_status(&detail.session))
        })
    }

    pub(crate) fn has_listing(&self) -> bool {
        self.has_listing
    }

    pub(crate) fn turn_statuses(&self) -> impl Iterator<Item = (ThreadKey, &str, crate::session_list::RowStatus)> {
        self.rows.iter().map(|row| (hermes_key(&row.id), row.title.as_str(), self.row_turn_status(row)))
    }

    pub(super) fn transcript(&self) -> Option<&Session> {
        self.detail.as_ref().map(|detail| &detail.session)
    }

    pub(super) fn progress(&self) -> Option<&TurnProgress> {
        self.progress.as_ref()
    }

    pub(super) fn connected(&self) -> bool {
        matches!(self.status, Some(Status::Connected(_)))
    }

    pub(super) fn can_interrupt(&self) -> bool {
        self.caps.interrupt && self.connected()
    }

    fn next_generation(&mut self) -> u64 {
        self.next_generation += 1;
        self.next_generation
    }

    fn apply_detail(&mut self, HermesTranscript { detail, progress, plan }: HermesTranscript) -> bool {
        if detail.generation != self.selection_generation
            || self.selected.as_ref() != Some(&detail.session.id.0)
        {
            return false;
        }
        let old = self.detail.as_ref().and_then(|detail| detail.prompt.as_ref());
        if old.map(|prompt| &prompt.request(0).id)
            != detail.prompt.as_ref().map(|prompt| &prompt.request(0).id)
        {
            self.approval_answer_pending = false;
            self.answers.clear();
        }
        self.loading_transcript = false;
        self.detail = Some(detail);
        self.transcript_revision += 1;
        self.progress = progress;
        self.transcript_plan = Some(plan);
        true
    }

    fn apply_transcript_metadata(&mut self) {
        let Some(detail) = &mut self.detail else {
            return;
        };
        let row = self.rows.iter().find(|row| row.id == detail.session.id.0);
        detail.session.title = row.map(|row| row.title.clone());
        detail.session.model.model = row.and_then(|row| row.model.clone());
        detail.session.updated_at = row.map(|row| row.activity);
    }

    pub(super) fn approval(&self) -> Option<&ApprovalRequest> {
        self.detail.as_ref()?.prompt.as_ref()
            .filter(|_| matches!(self.status, Some(Status::Connected(_))))
            .map(|prompt| prompt.request(self.answers.len()))
    }

    pub(super) fn prompt_choices(&self) -> Option<&[String]> {
        self.detail
            .as_ref()?
            .prompt
            .as_ref()
            .map(|prompt| prompt.choices.as_slice())
    }

    pub(super) fn prompt_count(&self) -> usize {
        self.detail
            .as_ref()
            .map_or(0, |detail| detail.prompt_count)
    }

    pub(super) fn can_compose(&self) -> bool {
        self.caps.submit
            || matches!(
                self.approval().map(|request| &request.kind),
                Some(ApprovalKind::UserInput { .. })
            )
    }

    pub(super) fn slash_commands(&self) -> &[SlashCommand] {
        &self.commands
    }
}

fn terminal_activity(kind: hisyocode_core::notify::Kind) -> bool {
    matches!(kind, hisyocode_core::notify::Kind::Completed | hisyocode_core::notify::Kind::Approval
        | hisyocode_core::notify::Kind::Question | hisyocode_core::notify::Kind::Failed)
}

fn listing_completion(
    row: &SessionRow, old: Option<&SessionRow>,
    completed_pushed: &mut BTreeSet<String>, pushed_terminal: &BTreeSet<String>,
) -> bool {
    if row.running {
        completed_pushed.remove(&row.id);
        return false;
    }
    old.is_some_and(|old| old.running)
        && !completed_pushed.remove(&row.id)
        && !pushed_terminal.contains(&row.id)
}

struct HermesInputSpec<'a> {
    field: InputField,
    id: &'static str,
    label: &'static str,
    value: &'a str,
    placeholder: &'static str,
    box_bg: u32,
    focus_target: Focus,
}

pub(super) fn hermes_key(id: &str) -> hisyocode_core::threads::ThreadKey {
    hisyocode_core::threads::ThreadKey(format!("hermes:{id}"))
}

impl RootView {
    #[cfg(test)]
    pub(super) fn connect_collapsed_hermes_for_sidebar_test(&mut self) {
        self.hermes.config.enabled = true;
        self.hermes.status = Some(Status::Connected("v0.23.2".into()));
        self.hermes.caps.create = true;
        self.hermes.rows = (1..=8).map(|id| SessionRow {
            id: id.to_string(),
            title: format!("Hermes {id}"),
            source: "gui".into(),
            activity: id,
            running: false,
            waiting: false,
            tool_activity: None,
            model: None,
        }).collect();
        self.plugins.config.state_mut(ID).collapsed = true;
        self.unread.set_hermes_keys(self.hermes.keys().collect());
        self.mark_thread_unread(&hermes_key("1"), true);
    }

    pub(super) fn start_hermes(&mut self, config: Config, cx: &mut Context<Self>) {
        self.configure_hermes(config);
        cx.on_app_quit(|root, cx| {
            let client = root.hermes.client.take();
            cx.background_executor().spawn(async move { drop(client); })
        })
        .detach();
    }

    pub(super) fn reload_hermes(&mut self, config: Config) -> bool {
        if self.hermes.config == config {
            return false;
        }
        self.configure_hermes(config);
        true
    }

    fn configure_hermes(&mut self, config: Config) {
        if let Some(id) = self.hermes.voice_submission.take() {
            self.finish_voice_delivery(id, Err("Hermes との接続が切れました".into()));
        }
        self.hermes.configure(config);
        self.fill.reset_hermes_announcements();
        self.unread.set_hermes_keys(self.hermes.keys().collect());
        self.plugins.native_state.get_mut::<HermesSidebar>().expanded = false;
    }

    pub(crate) fn displaying_hermes(&self) -> bool {
        !self.new_thread.open && self.hermes.selected.is_some()
    }

    pub(super) fn toggle_hermes(&mut self) -> Result<(), String> {
        if self.hermes.enabled() {
            let next = Config {
                enabled: false,
                ..self.hermes.config.clone()
            };
            self.apply_hermes_config(next)
        } else {
            self.save_hermes(true)
        }
    }

    pub(super) fn save_hermes(&mut self, enabled: bool) -> Result<(), String> {
        let next = Config {
            enabled,
            host: self.hermes.host.trim().to_owned(),
            profile: self.hermes.profile.trim().to_owned(),
            source_filter: self.hermes.config.source_filter.clone(),
        };
        self.apply_hermes_config(next)
    }

    pub(super) fn reconnect_hermes(&mut self) -> Result<(), String> {
        self.save_hermes(true)
    }

    pub(super) fn refresh_hermes(&mut self) -> Result<(), String> {
        self.hermes.action(Action::Refresh)
    }

    pub(super) fn open_hermes_panel(&mut self) {
        self.hermes.panel_dismissed = false;
        self.show_panel_tab(super::PanelTab::Hermes);
    }

    pub(super) fn toggle_hermes_panel(&mut self) -> Result<(), String> {
        self.toggle_panel_tab(super::PanelTab::Hermes)
    }

    pub(super) fn set_hermes_source_filter(&mut self, filter: &str) -> Result<(), String> {
        let mut next = self.hermes.config.clone();
        next.source_filter = filter.trim().to_owned();
        let home = self
            .term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let snapshot = next.clone();
        self.save_state_file("hermes.settings.save", move || hisyocode_core::settings_catalog::update(|| snapshot.save(&home)))?;
        self.hermes.config.source_filter = next.source_filter;
        self.hermes.unread_badges.set(None);
        Ok(())
    }

    fn apply_hermes_config(&mut self, next: Config) -> Result<(), String> {
        let home = self
            .term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let enabled = next.enabled;
        let snapshot = next.clone();
        self.save_state_file("hermes.settings.save", move || hisyocode_core::settings_catalog::update(|| snapshot.save(&home)))?;
        self.hermes.editing = None;
        if matches!(self.plugins.settings_editing, Some((InputField::NativePlugin(ID, _), _))) {
            self.plugins.settings_editing = None;
        }
        self.configure_hermes(next);
        if enabled {
            self.mark_plugin_visible(ID);
        }
        Ok(())
    }

    pub(super) fn leave_hermes(&mut self) {
        if self.hermes.selected.take().is_none() {
            return;
        }
        self.hermes.clear_detail();
        if let Some(client) = &self.hermes.client {
            let _ = client.send(Action::Close);
        }
    }

    pub(super) fn select_hermes(&mut self, id: String, created: Option<u64>) -> Result<(), String> {
        self.claim_thread_draft();
        self.pending_deep_link = None;
        let generation = if let Some(generation) = created {
            generation
        } else {
            let generation = self.hermes.next_generation();
            // A disconnected listing still identifies which conversation to reopen.
            self.hermes
                .client
                .as_ref()
                .ok_or("Hermes に未接続")?
                .send(Action::Open { id: id.clone(), generation })?;
            generation
        };
        if self.hermes.selected.as_ref() != Some(&id) {
            self.selection_revision += 1;
            self.refresh.live_select = None;
            self.dismiss_selection_notices();
            self.hermes.clear_detail();
        } else if self.hermes.selection_generation != generation {
            self.hermes.commands.clear();
        }
        self.cancel_queue_edit();
        self.leave_plugin();
        if self.new_thread.open {
            self.close_new_thread();
        }
        self.hermes.selected = Some(id);
        self.reopen_unread_item();
        self.hermes.selection_generation = generation;
        self.hermes.loading_transcript = created.is_none() && self.hermes.detail.is_none();
        self.remote_selected = None;
        self.list.selected = None;
        self.live.selected_thread = None;
        self.marked.clear();
        self.find.close();
        self.composer_menu = None;
        self.thread_actions_open = false;
        if !self.hermes.panel_dismissed {
            self.show_panel_tab(super::PanelTab::Hermes);
        }
        self.sync_thread_draft();
        self.focus_composer();
        self.reset_tool_expansion_for_thread();
        Ok(())
    }

    pub(super) fn drive_hermes(&mut self, cx: &mut Context<Self>) {
        let updates: Vec<_> = self
            .hermes
            .client
            .as_ref()
            .map_or_else(Vec::new, |client| client.updates().collect());
        self.apply_hermes_updates(updates, cx);
    }

    fn apply_hermes_updates(&mut self, updates: Vec<Update<HermesTranscript>>, cx: &mut Context<Self>) {
        use hisyocode_core::announce::{TurnNotice, TurnNoticeKind};

        if updates.is_empty() {
            return;
        }
        let mut refresh_metadata = false;
        let mut activity = Vec::new();
        let mut turn_notices = Vec::new();
        let pushed_terminal: BTreeSet<String> = updates.iter().filter_map(|update| match update {
            Update::Activity { id, activity, .. } if terminal_activity(activity.kind) => Some(id.clone()),
            _ => None,
        }).collect();
        for update in updates {
            let mut turn_changed = false;
            match update {
                Update::Status(status) => {
                    if let Status::Failed(reason) = &status {
                        let drained: Vec<_> = self.hermes.pending_sends.drain(..).collect();
                        if let Some(id) = self.hermes.voice_submission.take() {
                            self.finish_voice_delivery(id, Err(reason.clone()));
                        } else if let Some((failed_session, draft)) = self.hermes.in_flight_draft.take() {
                            let mut pending_drafts = Vec::new();
                            for pending in drained {
                                if let Some(id) = pending.voice {
                                    self.finish_voice_delivery(id, Err(reason.clone()));
                                } else if let Some(draft) = pending.draft {
                                    pending_drafts.push((pending.session, draft));
                                }
                            }
                            for (pending_session, draft) in pending_drafts.into_iter().rev() {
                                self.recover_failed_send(hermes_key(&pending_session), draft, reason.clone());
                            }
                            self.recover_failed_send(hermes_key(&failed_session), draft, reason.clone());
                        } else {
                            for pending in drained {
                                if let Some(id) = pending.voice {
                                    self.finish_voice_delivery(id, Err(reason.clone()));
                                }
                            }
                        }
                        self.hermes.sending = false;
                        self.hermes.create_selection = None;
                        self.hermes.approval_answer_pending = false;
                    }
                    self.hermes.status = Some(status);
                }
                Update::Capabilities(caps) => self.hermes.caps = caps,
                Update::Commands { selection, commands } => {
                    let matches_selection = match selection {
                        Some((id, generation)) => self.hermes.selected.as_ref() == Some(&id)
                            && self.hermes.selection_generation == generation,
                        None => self.hermes.selected.is_none(),
                    };
                    if matches_selection {
                        self.hermes.commands = commands;
                    }
                }
                Update::Prefill { session, original, text } => {
                    self.hermes.sending = false;
                    self.hermes.voice_submission = None;
                    self.hermes.in_flight_draft = None;
                    if self.hermes.selected.as_ref() == Some(&session)
                        && (self.composer.prompt_text() == original || self.composer.prompt_text().trim().is_empty())
                    {
                        self.composer.set_draft(text);
                    }
                    self.flush_pending_hermes_send();
                }
                Update::Sessions(rows) => {
                    use hisyocode_core::notify::{Activity, Kind};
                    let previous: std::collections::HashMap<_, _> = self.hermes.rows.iter()
                        .map(|row| (row.id.as_str(), row)).collect();
                    let changes = rows.iter().filter_map(|row| {
                        let key = hermes_key(&row.id);
                        if row.running { self.hermes.completed_pushed.remove(&row.id); }
                        if pushed_terminal.contains(&row.id) { return None; }
                        let old = previous.get(row.id.as_str());
                        let completed = !row.running && old.is_some_and(|old| old.running)
                            && listing_completion(row, old.copied(), &mut self.hermes.completed_pushed, &pushed_terminal);
                        let transition = old.is_some_and(|old| {
                            row.waiting && !old.waiting || completed
                        });
                        let committed = row.waiting || !row.running;
                        if !transition && (!committed || old.is_some_and(|old| row.activity <= old.activity)) {
                            return None;
                        }
                        let question = self.hermes.detail.as_ref()
                            .filter(|detail| detail.session.id.0 == row.id)
                            .and_then(|detail| detail.prompt.as_ref())
                            .is_some_and(|prompt| matches!(prompt.request(0).kind, ApprovalKind::UserInput { .. }));
                        let kind = if row.waiting && question { Kind::Question }
                            else if row.waiting { Kind::Approval } else { Kind::Completed };
                        let at = if transition { super::unread::now_ms() } else { row.activity };
                        let marker = (at != 0).then_some(Activity { at, seq: 0, kind });
                        Some((key, marker, row.title.clone()))
                    }).collect::<Vec<_>>();
                    // Gateway push events have richer completion and failure information.
                    self.observe_thread_activity(std::mem::take(&mut activity), false, cx);
                    self.observe_thread_activity(changes, !self.hermes.has_listing, cx);
                    self.hermes.failed_turns.retain(|id, failed_at| rows.iter().any(|row| {
                        row.id == *id && !(row.running && row.activity > *failed_at)
                    }));
                    self.hermes.announced_requests.retain(|id, _| rows.iter().any(|row| row.id == *id && row.running));
                    self.hermes.rows = rows;
                    turn_changed = true;
                    self.hermes.has_listing = true;
                    self.hermes.unread_badges.set(None);
                    self.unread.set_hermes_keys(self.hermes.keys().collect());
                    refresh_metadata = true;
                }
                Update::TurnStarted { id, at, seq } => {
                    turn_notices.push((hermes_key(&id), (at, seq), TurnNotice::new(TurnNoticeKind::Started, None)));
                }
                Update::Activity { id, activity: marker, request_id } => {
                    let kind = match marker.kind {
                        Kind::Completed => Some(TurnNoticeKind::Completed),
                        Kind::Failed => Some(TurnNoticeKind::Failed),
                        Kind::Approval | Kind::Question => request_id.map_or(true, |request| {
                            self.hermes.announced_requests.entry(id.clone()).or_default().insert(request)
                        }).then_some(TurnNoticeKind::NeedsInput),
                        Kind::Other => None,
                    };
                    if terminal_activity(marker.kind) {
                        self.hermes.announced_requests.remove(&id);
                    }
                    if let Some(kind) = kind {
                        turn_notices.push((hermes_key(&id), marker.marker(), TurnNotice::new(kind, None)));
                    }
                    match marker.kind {
                        Kind::Failed => {
                            self.hermes.failed_turns.insert(id.clone(), marker.at);
                            turn_changed = true;
                        }
                        Kind::Completed => {
                            self.hermes.completed_pushed.insert(id.clone());
                        }
                        Kind::Other => {
                            turn_changed = self.hermes.failed_turns.remove(&id).is_some();
                        }
                        _ => {}
                    }
                    let title = self.hermes.row(&id).map_or_else(|| "Hermes".to_owned(), |row| row.title.clone());
                    activity.push((hermes_key(&id), Some(marker), title));
                }
                Update::Detail(detail) => refresh_metadata |= self.hermes.apply_detail(*detail),
                Update::Created { id, generation } => {
                    self.finish_hermes_create(id, generation);
                }
                Update::Accepted { session, text, voice } => {
                    self.hermes.failed_turns.remove(&session);
                    if voice == self.hermes.voice_submission {
                        self.hermes.sending = false;
                        self.hermes.voice_submission = None;
                        let had_stashed = self.hermes.in_flight_draft.take().is_some();
                        if let Some(id) = voice {
                            self.finish_voice_delivery(id, Ok(()));
                            self.fill.announce(hisyocode_core::announce::sent());
                        } else if self.hermes.selected.as_ref() == Some(&session) {
                            if !had_stashed && self.composer.prompt_text() == text {
                                self.composer.set_draft("");
                            }
                            self.fill.announce(hisyocode_core::announce::sent());
                        }
                        self.flush_pending_hermes_send();
                    }
                }
                Update::SubmitFailed { voice, reason } => {
                    if voice == self.hermes.voice_submission {
                        self.hermes.sending = false;
                        self.hermes.voice_submission = None;
                        let stashed = self.hermes.in_flight_draft.take();
                        if let Some(id) = voice {
                            self.finish_voice_delivery(id, Err(reason.clone()));
                        } else if let Some((session, draft)) = stashed {
                            self.recover_failed_send(hermes_key(&session), draft, reason.clone());
                        }
                        self.last_error = Some(reason);
                        self.flush_pending_hermes_send();
                    } else {
                        self.last_error = Some(reason);
                    }
                }
                Update::Error(reason) => {
                    self.hermes.loading_transcript = false;
                    self.hermes.create_selection = None;
                    self.hermes.approval_answer_pending = false;
                    self.last_error = Some(reason);
                }
            }
            if turn_changed {
                self.sync_turn_announcements(std::mem::take(&mut turn_notices));
            }
        }
        self.observe_thread_activity(activity, false, cx);
        if !turn_notices.is_empty() {
            self.sync_turn_announcements(turn_notices);
        }
        if refresh_metadata {
            self.hermes.apply_transcript_metadata();
        }
        cx.notify();
    }

    pub(super) fn send_hermes(&mut self, voice: Option<u64>) -> Result<(), String> {
        let text = self.composer.prompt_text();
        let trimmed = text.trim();
        if voice.is_none() && self.hermes.caps.create && (trimmed.eq_ignore_ascii_case("/new") || trimmed.eq_ignore_ascii_case("/reset")) {
            self.create_hermes()?;
            self.composer.set_draft("");
            return Ok(());
        }
        if voice.is_none() && self.hermes.can_interrupt() && trimmed.eq_ignore_ascii_case("/stop") {
            self.interrupt_hermes()?;
            self.composer.set_draft("");
            return Ok(());
        }
        let session = self
            .hermes
            .selected
            .clone()
            .ok_or("Hermes のセッションを選んでください")?;
        if !self.hermes.caps.submit {
            return Err("Hermes に送れません".into());
        }
        if !self.composer.attachments.is_empty() {
            return Err("Hermes にはテキスト以外を送れません".into());
        }
        if trimmed.is_empty() {
            return Err("空".into());
        }
        let draft = voice.is_none().then(|| PromptStash {
            draft: self.composer.draft.clone(),
            attachments: self.composer.attachments.clone(),
        });
        if self.hermes.sending {
            if !matches!(&self.hermes.status, Some(Status::Connected(_))) {
                return Err(self.hermes.label());
            }
            if voice.is_none() {
                self.composer.take_sent()?;
            }
            self.hermes.pending_sends.push_back(PendingHermesSend { session, text, voice, draft });
            return Ok(());
        }
        self.hermes.action(Action::Submit { session: session.clone(), text, voice })?;
        if voice.is_none() {
            self.composer.take_sent()?;
        }
        self.hermes.voice_submission = voice;
        self.hermes.in_flight_draft = draft.map(|stash| (session, stash));
        self.hermes.sending = true;
        Ok(())
    }

    fn flush_pending_hermes_send(&mut self) {
        while !self.hermes.sending {
            let Some(next) = self.hermes.pending_sends.pop_front() else {
                break;
            };
            match self.hermes.action(Action::Submit {
                session: next.session.clone(),
                text: next.text,
                voice: next.voice,
            }) {
                Ok(()) => {
                    self.hermes.voice_submission = next.voice;
                    self.hermes.in_flight_draft = next.draft.map(|draft| (next.session, draft));
                    self.hermes.sending = true;
                }
                Err(reason) => {
                    if let Some(id) = next.voice {
                        self.finish_voice_delivery(id, Err(reason.clone()));
                    } else if let Some(draft) = next.draft {
                        self.recover_failed_send(hermes_key(&next.session), draft, reason.clone());
                    }
                    self.last_error = Some(reason);
                }
            }
        }
    }

    pub(super) fn interrupt_hermes(&self) -> Result<(), String> {
        let id = self
            .hermes
            .selected
            .clone()
            .filter(|_| self.hermes.caps.interrupt)
            .ok_or("この Hermes では中断できません")?;
        self.hermes.action(Action::Interrupt(id))
    }

    pub(super) fn respond_hermes(&mut self, answer: String) -> Result<(), String> {
        if self.hermes.approval_answer_pending {
            return Ok(());
        }
        let session = self
            .hermes
            .selected
            .clone()
            .ok_or("Hermes のセッションを選んでください")?;
        let request = self.hermes.approval().ok_or("回答の要求がありません")?;
        let id = request.id.clone();
        let clarify = matches!(request.kind, ApprovalKind::UserInput { .. });
        let mut answers = self.hermes.answers.clone();
        answers.push(answer.clone());
        if clarify
            && self
                .hermes
                .detail
                .as_ref()
                .and_then(|detail| detail.prompt.as_ref())
                .is_some_and(|prompt| answers.len() < prompt.question_count())
        {
            self.hermes.answers = answers;
            if !answer.is_empty() {
                self.composer.set_draft("");
            }
            return Ok(());
        }
        self.hermes.action(Action::Respond {
            session,
            id,
            answers,
        })?;
        if clarify && !answer.is_empty() {
            self.composer.set_draft("");
        }
        self.hermes.approval_answer_pending = true;
        Ok(())
    }

    fn render_hermes_input_box(
        &self,
        spec: HermesInputSpec<'_>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let editing = self.input_target() == Some(spec.field);
        let HermesInputSpec {
            field,
            id,
            label,
            value,
            placeholder,
            box_bg,
            focus_target,
        } = spec;
        div()
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .child(
                div()
                    .text_color(rgb(theme.fg[1]))
                    .text_size(crate::theme::TEXT_XS)
                    .child(label),
            )
            .child(
                div()
                    .id(id)
                    .debug_selector(move || id.into())
                    .w_full()
                    .min_w_0()
                    .h(crate::theme::CONTROL_H)
                    .flex()
                    .items_center()
                    .px_2()
                    .bg(rgb(box_bg))
                    .rounded(crate::theme::R_SM)
                    .border_1()
                    .cursor_text()
                    .border_color(rgb(if editing {
                        theme.ring
                    } else {
                        theme.line_strong
                    }))
                    .child(div().flex_1().min_w_0().child(input_field(
                        &self.text_input,
                        field,
                        value,
                        placeholder,
                        cx,
                    )))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |root, _, window, cx| {
                            if focus_target == Focus::Settings {
                                root.focus_plugin_settings_input(field, None);
                            } else {
                                root.settings.search_focused = false;
                                root.settings.focused_filter = None;
                                root.plugins.settings_editing = None;
                                root.hermes.editing = Some(field);
                                root.focus = focus_target;
                            }
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        }),
                    ),
            )
    }

    fn render_hermes_settings(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let input = |key: &'static str,
                     id: &'static str,
                     label: &'static str,
                     value: &str,
                     placeholder: &'static str,
                     cx: &mut Context<Self>| {
            let field = InputField::NativePlugin(ID, key);
            crate::ui::input_shell(id, self.input_target() == Some(field), true, theme)
                .debug_selector(move || id.into())
                .w(crate::theme::MENU_W_MAX)
                .max_w_full()
                .min_w_0()
                .h(crate::theme::CONTROL_H)
                .flex()
                .items_center()
                .px(crate::theme::SP_2)
                .tooltip(crate::theme::tooltip(label))
                .child(div().flex_1().min_w_0().child(input_field(
                    &self.text_input,
                    field,
                    value,
                    placeholder,
                    cx,
                )))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(move |root, _, window, cx| {
                        root.focus_plugin_settings_input(field, None);
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }),
                )
        };
        let enabled = self.hermes.enabled();
        let dirty = self.hermes.host != self.hermes.config.host
            || self.hermes.profile != self.hermes.config.profile;
        let status = self.hermes.status.as_ref();
        let caption = match status {
            Some(Status::Connecting) => "接続中…",
            Some(Status::Connected(_)) => "連携中",
            Some(Status::Failed(_)) => "接続できません",
            None => "",
        };
        let title = div()
            .flex()
            .items_center()
            .gap(crate::theme::SP_1_5)
            .children(logo(self))
            .child("Hermes");
        let details = match status {
            Some(Status::Connected(version) | Status::Failed(version)) => Some(version.clone()),
            _ => None,
        };
        div()
            .id("settings-row-hermes")
            .debug_selector(|| "settings-row-hermes".into())
            .flex()
            .flex_col()
            .child(crate::settings::setting_row(
                title,
                "",
                div()
                    .flex()
                    .items_center()
                    .gap(crate::theme::SP_2)
                    .when(!caption.is_empty(), |row| {
                        row.child(
                            crate::settings::hint(caption, theme)
                                .id("hermes-status")
                                .debug_selector(|| "hermes-status".into())
                                .when_some(details, |status, details| {
                                    status.tooltip(crate::theme::tooltip(details))
                                }),
                        )
                    })
                    .child(
                        crate::settings::control_button(
                            "plugin-mcp-hermes",
                            "外部アプリ連携を開く",
                            false,
                            theme,
                        )
                        .on_click(cx.listener(
                            |root, _: &ClickEvent, _, cx| {
                                root.last_error = root.open_plugin_mcp(ID).err();
                                cx.notify();
                            },
                        )),
                    )
                    .child(crate::settings::toggle(
                        cx,
                        "hermes-toggle",
                        "Hermes",
                        enabled,
                        theme,
                        "hermes.toggle",
                    )),
                theme,
            ))
            .when(enabled, |panel| {
                panel
                .child(
                    crate::settings::setting_row(
                        "SSH ホスト",
                        "",
                        input(
                            "host",
                            "hermes-host",
                            "SSH ホスト",
                            &self.hermes.host,
                            "SSH ホスト",
                            cx,
                        ),
                        theme,
                    )
                    .pl(crate::theme::SP_6),
                )
                .child(
                    crate::settings::setting_row(
                        "プロファイル",
                        "",
                        input(
                            "profile",
                            "hermes-profile",
                            "プロファイル",
                            &self.hermes.profile,
                            "接続先の既定",
                            cx,
                        ),
                        theme,
                    )
                    .pl(crate::theme::SP_6),
                )
                .when(dirty, |panel| {
                    panel.child(
                        div().pl(crate::theme::SP_6).flex().justify_end().child(
                            crate::ui::compact_button(
                                "hermes-save",
                                "保存",
                                crate::ui::ButtonVariant::Primary,
                                false,
                                true,
                                theme,
                            )
                            .debug_selector(|| "hermes-save".into())
                            .on_click(cx.listener(
                                |root, _: &ClickEvent, window, cx| {
                                    root.activate_from_button("hermes.save", window, cx);
                                },
                            )),
                        ),
                    )
                })
            })
            .when(enabled, |panel| {
                panel.child(
                    crate::settings::setting_row(
                        "サイドバーに表示",
                        "",
                        crate::settings::toggle_switch(
                            "plugin-hide-hermes",
                            "サイドバーに表示",
                            !self.is_plugin_hidden(ID),
                            theme,
                        )
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.toggle_plugin_hidden(ID).err();
                            cx.notify();
                        })),
                        theme,
                    )
                    .pl(crate::theme::SP_6),
                )
            })
            .into_any_element()
    }

    fn toggle_hermes_collapsed(&mut self) -> Result<(), String> {
        let state = self.plugins.config.state_mut(ID);
        state.collapsed = !state.collapsed;
        self.save_plugins_config()
    }

    fn render_hermes_group(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let filtered = hermes::filter_rows(&self.hermes.rows, &self.hermes.config.source_filter);
        let (visible, collapsed) = hermes::sidebar_rows_slice(&filtered);
        let (outside_unread, more_unread) = match self.hermes.unread_badges.get() {
            Some((revision, counts)) if revision == self.unread.revision => counts,
            _ => {
                let count = |rows: &[&SessionRow]| {
                    rows.iter().filter(|row| self.unread.thread(&hermes_key(&row.id))).count() as u64
                };
                let counts = (
                    self.unread.hermes_total.saturating_sub(count(&filtered)),
                    count(&collapsed),
                );
                self.hermes.unread_badges.set(Some((self.unread.revision, counts)));
                counts
            }
        };
        let other_count = self.hermes.rows.len().saturating_sub(filtered.len());
        let open = !self.plugins.config.state(ID).is_some_and(|state| state.collapsed);
        let expanded = self.plugins.native_state.get::<HermesSidebar>().is_some_and(|state| state.expanded);
        let panel_open = self.panel_tab() == Some(super::PanelTab::Hermes);
        let item = SidebarItem::Block(SidebarBlock::Hermes);
        div()
            .id("hermes-group")
            .debug_selector(|| "hermes-group".into())
            .flex().flex_col().w_full().flex_shrink_0()
            .child(reorder_target(div().id("hermes-group-header").group("hermes-header")
                .debug_selector(|| "hermes-group-header".into())
                .flex().items_center().gap_1().min_w_0().px_1()
                .child(drag_handle(div().id("hermes-group-name")
                    .debug_selector(|| "hermes-group-name".into())
                    .flex().flex_1().min_w_0()
                    .items_center().gap_1().px_1().py_1().cursor_pointer()
                    .rounded(crate::theme::R_SM).hover(|style| style.bg(rgb(theme.bg[2])))
                    .child(disclosure_icon(open, theme))
                    .child("Hermes")
                    .children(crate::ui::unread_badge(if open { outside_unread } else { self.unread.hermes_total }, theme))
                    .on_mouse_down(gpui::MouseButton::Right, cx.listener(|root, event: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        root.open_mark_all_menu(root.hermes.keys().collect(), Vec::new(), event.position);
                        cx.notify();
                    }))
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.toggle_hermes_collapsed().err();
                        cx.notify();
                    })), item.clone(), "Hermes", theme))
                .when(self.hermes.caps.create && self.hermes.create_selection.is_none(), |row| {
                    row.child(icon_button("hermes-new", Icon::Plus, "Hermes で新規スレッド",
                            ButtonVariant::Ghost, false, true, theme)
                        .debug_selector(|| "hermes-new".into()).size(px(22.))
                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                            root.last_error = root.dispatch("hermes.create").err();
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })))
                })
                .child(
                    icon_button(
                        "hermes-open-panel",
                        Icon::PanelRight,
                        "Hermes メニューを開く",
                        ButtonVariant::Ghost,
                        panel_open,
                        true,
                        theme,
                    )
                    .debug_selector(|| "hermes-open-panel".into())
                    .size(px(22.))
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch("hermes.panel").err();
                        cx.notify();
                    })),
                )
                .when(!filtered.is_empty(), |header| header.child(
                    super::workspaces::sidebar_count(filtered.len(), theme)
                        .debug_selector(|| "hermes-count".into()))),
                item, theme, cx,
            ))
            .when(open, |group| group
            .when(
                !matches!(self.hermes.status, Some(Status::Connected(_))),
                |group| {
                    group.child(
                        div()
                            .px_2()
                            .pb_1()
                            .text_size(crate::theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .child(crate::theme::single_line(self.hermes.label())),
                    )
                },
            )
            .when(
                visible.is_empty() && matches!(self.hermes.status, Some(Status::Connected(_))),
                |group| {
                    if other_count > 0 && self.hermes.config.source_filter == "desktop" {
                        group.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .px_2()
                                .py_1()
                                .text_size(crate::theme::TEXT_XS)
                                .text_color(rgb(theme.fg[1]))
                                .child(
                                    div()
                                        .id("hermes-show-all-sources")
                                        .debug_selector(|| "hermes-show-all-sources".into())
                                        .cursor_pointer()
                                        .text_color(rgb(theme.accent))
                                        .child(format!("他経路の会話（{other_count} 件）を見る"))
                                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                            root.last_error = root.set_hermes_source_filter("all").err();
                                            root.open_hermes_panel();
                                            cx.notify();
                                        })),
                                ),
                        )
                    } else {
                        group
                    }
                },
            )
            .children(
                visible
                    .into_iter()
                    .map(|row| self.render_hermes_row(row, "hermes-row", false, theme, cx)),
            )
            .when(!collapsed.is_empty(), |group| {
                group
                    .child(
                        div()
                            .id("hermes-more")
                            .debug_selector(|| "hermes-more".into())
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .text_size(crate::theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .hover(|style| {
                                style.text_color(rgb(theme.fg[0])).text_size(crate::theme::TEXT_XS)
                            })
                            .flex().items_center().gap_1()
                            .children(crate::ui::unread_badge(if expanded { 0 } else { more_unread }, theme))
                            .child(crate::ui::animated_disclosure_icon(expanded, px(14.), theme.fg[1]))
                            .child(format!("ほか {} 件", collapsed.len()))
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                let state = root.plugins.native_state.get_mut::<HermesSidebar>();
                                state.expanded = !state.expanded;
                                cx.notify();
                            })),
                    )
                    .when(expanded, |group| {
                        group.children(
                            collapsed
                                .into_iter()
                                .map(|row| self.render_hermes_row(row, "hermes-row", false, theme, cx)),
                        )
                    })
            })
            )
            .into_any_element()
    }

    fn render_hermes_row(
        &self,
        row: &SessionRow,
        id_prefix: &'static str,
        show_model: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = row.id.clone();
        let selected = self.hermes.selected.as_ref() == Some(&id);
        let key = hermes_key(&id);
        let unread = self.unread.thread(&key);
        let tone = if row.waiting {
            crate::session_list::RowStatus::pending(1, 0)
                .unwrap_or(crate::session_list::RowStatus::Completed)
        } else if row.running {
            crate::session_list::RowStatus::Running
        } else {
            crate::session_list::RowStatus::Completed
        };
        let transcript = self.hermes.transcript().filter(|session| session.id.0 == id);
        let activity = transcript
            .and_then(active_turn)
            .and_then(|turn| hisyocode_core::tool_view::current_activity(turn, 0..turn.items.len()))
            .map(|activity| activity.text)
            .or_else(|| row.tool_activity.clone());
        let active_started_at = transcript.and_then(active_turn).and_then(|turn| turn.started_at);
        let subtitle = activity.unwrap_or_else(|| {
            if show_model {
                if let Some(model) = row.model.as_deref().filter(|m| !m.is_empty()) {
                    return format!(
                        "{} · {} · {} · {}",
                        row.source_label(),
                        row.status_label(),
                        model,
                        activity_label(row.activity)
                    );
                }
            }
            format!(
                "{} · {} · {}",
                row.source_label(),
                row.status_label(),
                activity_label(row.activity)
            )
        });
        let row_id = format!("{id_prefix}-{id}");
        let selector = row_id.clone();
        div()
            .id(SharedString::from(row_id))
            .debug_selector(move || selector.clone())
            .flex()
            .flex_col()
            .gap_1()
            .min_w_0()
            .when(!show_model, |row| row.ml(crate::theme::SP_3))
            .px(crate::theme::SP_2)
            .py_1()
            .rounded(crate::theme::R_SM)
            .cursor_pointer()
            .when(selected, |row| row.bg(rgb(theme.bg[2])))
            .hover(|style| style.bg(rgb(theme.bg[2])))
            .child(div().flex().items_center().gap_1().min_w_0()
                .child(div().size(crate::theme::SP_1_5).flex_shrink_0()
                    .when(unread, |slot| slot.child(crate::theme::dot(theme.accent))))
                .child(crate::theme::single_line(RootView::one_line(&row.title, 120))
                    .when(unread, |title| title.font_weight(gpui::FontWeight::SEMIBOLD))))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(crate::theme::dot(theme.status_bar(tone.tone())))
                    .children(logo(self))
                    .child(crate::theme::single_line(subtitle))
                    .children(active_started_at.filter(|_| row.running)
                        .map(|at| self.elapsed_label(at, super::live_duration::Format::Clock))),
            )
            .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |root, event: &gpui::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                root.show_thread_context(key.clone(), event.position);
                cx.notify();
            }))
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.select_hermes(id.clone(), None).err();
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn render_hermes_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = &self.hermes.selected else {
            return div().into_any_element();
        };
        let row = self.hermes.row(id);
        div()
            .id("hermes-thread-header")
            .h(crate::theme::TOPBAR_H)
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap_2()
            .px(crate::theme::SP_4)
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(crate::theme::single_line(self.hermes.title(id).to_owned())),
            )
            .child(
                div()
                    .flex_shrink()
                    .min_w_0()
                    .max_w(px(280.))
                    .text_color(rgb(theme.fg[1]))
                    .text_size(crate::theme::TEXT_XS)
                    .child(crate::theme::single_line(match (&self.hermes.status, row) {
                        (Some(Status::Connected(_)), Some(row)) => {
                            format!("Hermes · {} · {}", row.source_label(), row.status_label())
                        }
                        _ => self.hermes.label(),
                    })),
            )
            .when(self.hermes.caps.create && self.hermes.create_selection.is_none(), |bar| {
                bar.child(dispatch_icon_button(
                    cx,
                    "hermes-header-new",
                    Icon::Plus,
                    "新しい会話",
                    "hermes.create",
                    theme,
                ))
            })
            .child(dispatch_icon_button(
                cx,
                "hermes-header-refresh",
                Icon::RefreshCw,
                "更新",
                "hermes.refresh",
                theme,
            ))
            .child(dispatch_icon_button(cx, "hermes-voice-conversation", Icon::MessageCircle,
                self.label("音声会話"), "voice.conversation", theme))
            .when(self.hermes.transcript().is_some(), |bar| {
                bar.child(self.render_find_button(cx)).child(self.render_transcript_detail_button(theme, cx))
            })
            .when(
                self.hermes.can_interrupt()
                    && (self.progress_turn().is_some() || row.is_some_and(|row| row.running || row.waiting)),
                |bar| {
                    bar.child(dispatch_icon_button(
                        cx,
                        "hermes-interrupt",
                        Icon::Square,
                        "中断",
                        "thread.interrupt",
                        theme,
                    ))
                },
            )
            .child(self.render_right_panel_toggle(cx))
            .into_any_element()
    }

    pub(super) fn render_hermes_right_panel(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let enabled = self.hermes.enabled();
        let status_dot_color = match &self.hermes.status {
            Some(Status::Connected(_)) => theme.success,
            Some(Status::Connecting) => theme.warn,
            Some(Status::Failed(_)) => theme.danger,
            None => theme.fg[2],
        };
        let dirty = self.hermes.host.trim() != self.hermes.config.host
            || self.hermes.profile.trim() != self.hermes.config.profile;

        let card = |theme: Theme| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded(crate::theme::R_MD)
                .border_1()
                .border_color(rgb(theme.line))
                .bg(rgb(theme.card))
        };

        let connection_card = card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .children(logo(self))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("接続"),
                            )
                            .child(crate::theme::dot(status_dot_color))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(crate::theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[1]))
                                    .child(crate::theme::single_line(self.hermes.label())),
                            ),
                    )
                    .child(
                        crate::settings::control_button(
                            "hermes-panel-toggle",
                            if enabled { "切断" } else { "接続" },
                            false,
                            theme,
                        )
                        .flex_shrink_0()
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.dispatch("hermes.toggle").err();
                            cx.notify();
                        })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .w_full()
                    .child(div().flex_1().min_w_0().child(self.render_hermes_input_box(
                        HermesInputSpec {
                            field: InputField::HermesHost,
                            id: "hermes-panel-host",
                            label: "SSH ホスト",
                            value: &self.hermes.host,
                            placeholder: "hermes",
                            box_bg: theme.bg[1],
                            focus_target: Focus::HermesPanel,
                        },
                        theme,
                        cx,
                    )))
                    .child(div().flex_1().min_w_0().child(self.render_hermes_input_box(
                        HermesInputSpec {
                            field: InputField::HermesProfile,
                            id: "hermes-panel-profile",
                            label: "プロファイル",
                            value: &self.hermes.profile,
                            placeholder: "既定",
                            box_bg: theme.bg[1],
                            focus_target: Focus::HermesPanel,
                        },
                        theme,
                        cx,
                    ))),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .when(dirty, |row| {
                        row.child(
                            crate::settings::control_button(
                                "hermes-panel-save",
                                "保存して再接続",
                                true,
                                theme,
                            )
                            .debug_selector(|| "hermes-panel-save".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.reconnect_hermes().err();
                                cx.notify();
                            })),
                        )
                    })
                    .when(self.hermes.caps.create && self.hermes.create_selection.is_none(), |row| {
                        row.child(
                            crate::settings::control_button(
                                "hermes-panel-create",
                                "新しい会話",
                                !dirty,
                                theme,
                            )
                            .debug_selector(|| "hermes-panel-create".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.dispatch("hermes.create").err();
                                cx.notify();
                            })),
                        )
                    })
                    .child(
                        crate::settings::control_button(
                            "hermes-panel-reconnect",
                            "再接続",
                            false,
                            theme,
                        )
                        .debug_selector(|| "hermes-panel-reconnect".into())
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.dispatch("hermes.reconnect").err();
                            cx.notify();
                        })),
                    )
                    .child(
                        crate::settings::control_button(
                            "hermes-panel-refresh",
                            "更新",
                            false,
                            theme,
                        )
                        .debug_selector(|| "hermes-panel-refresh".into())
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.dispatch("hermes.refresh").err();
                            cx.notify();
                        })),
                    ),
            );

        let counts = hermes::source_counts(&self.hermes.rows);
        let desktop_count = counts
            .iter()
            .find(|(key, _, _)| key == "desktop")
            .map_or(0, |(_, _, count)| *count);
        let total_count = self.hermes.rows.len();
        let active_filter = if self.hermes.config.source_filter.is_empty() {
            "all"
        } else {
            self.hermes.config.source_filter.as_str()
        };
        let mut filter_chips: Vec<(String, String)> = vec![
            ("desktop".into(), format!("Desktop ({desktop_count})")),
            ("all".into(), format!("すべて ({total_count})")),
        ];
        for (key, label, count) in &counts {
            if key != "desktop" {
                filter_chips.push((key.clone(), format!("{label} ({count})")));
            }
        }

        let source_card = card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("経路フィルタ"),
                    )
                    .child(
                        div()
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(theme.fg[1]))
                            .child(format!("全 {total_count} 件")),
                    ),
            )
            .child(div().flex().flex_wrap().gap_1().children(
                filter_chips.into_iter().map(|(key, label)| {
                    let selected = active_filter == key;
                    let btn_id = format!("hermes-source-{key}");
                    let selector = btn_id.clone();
                    crate::settings::control_button(btn_id, label, selected, theme)
                        .debug_selector(move || selector.clone())
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.set_hermes_source_filter(&key).err();
                            cx.notify();
                        }))
                }),
            ));

        let filtered = hermes::filter_rows(&self.hermes.rows, &self.hermes.config.source_filter);
        let sessions_body = if filtered.is_empty() {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .when(!self.hermes.rows.is_empty() && active_filter != "all", |row| {
                            row.child(
                                crate::settings::control_button(
                                    "hermes-panel-show-all",
                                    "すべて表示",
                                    false,
                                    theme,
                                )
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.set_hermes_source_filter("all").err();
                                    cx.notify();
                                })),
                            )
                        })
                        .when(self.hermes.caps.create && self.hermes.create_selection.is_none(), |row| {
                            row.child(
                                crate::settings::control_button(
                                    "hermes-panel-empty-create",
                                    "新しい会話",
                                    true,
                                    theme,
                                )
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.dispatch("hermes.create").err();
                                    cx.notify();
                                })),
                            )
                        }),
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(
                    filtered
                        .iter()
                        .map(|row| self.render_hermes_row(row, "hermes-panel-row", true, theme, cx)),
                )
                .into_any_element()
        };

        let sessions_card = card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("セッション"),
                    )
                    .child(
                        div()
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(theme.fg[1]))
                            .child(format!("{} 件", filtered.len())),
                    ),
            )
            .child(sessions_body);

        let selected_card = self.hermes.selected.as_ref().map(|id| {
            let row = self.hermes.row(id);
            let copy_id = id.clone();
            let older_id = id.clone();
            let has_older = self
                .hermes
                .detail
                .as_ref()
                .is_some_and(|detail| detail.has_older)
                && self.hermes.caps.transcript;
            let can_stop = self.progress_turn().is_none()
                && self.hermes.can_interrupt()
                && row.is_some_and(|row| row.running || row.waiting);
            let meta = match row {
                Some(r) => format!(
                    "{} · {} · {}",
                    r.source_label(),
                    r.status_label(),
                    r.model.as_deref().filter(|m| !m.is_empty()).unwrap_or("既定モデル")
                ),
                None => "選択中".into(),
            };
            card(theme)
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("開いている会話"),
                )
                .child(crate::theme::single_line(self.hermes.title(id).to_owned()))
                .child(
                    div()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(crate::theme::single_line(meta)),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            crate::settings::control_button(
                                "hermes-panel-copy-id",
                                "ID をコピー",
                                false,
                                theme,
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_id.clone()));
                                root.fill.note("ID をコピーしました");
                                cx.notify();
                            })),
                        )
                        .when(has_older, |row| {
                            row.child(
                                crate::settings::control_button(
                                    "hermes-panel-older",
                                    "前の発言",
                                    false,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.last_error =
                                        root.hermes.action(Action::Older(older_id.clone())).err();
                                    cx.notify();
                                })),
                            )
                        })
                        .when(can_stop, |row| {
                            row.child(
                                crate::settings::control_button(
                                    "hermes-panel-interrupt",
                                    "中断",
                                    false,
                                    theme,
                                )
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.dispatch("thread.interrupt").err();
                                    cx.notify();
                                })),
                            )
                        }),
                )
        });

        let caps = &self.hermes.caps;
        let cap_text = format!(
            "作成: {} · 送信: {} · 履歴: {} · 中断: {}",
            if caps.create { "可" } else { "不可" },
            if caps.submit { "可" } else { "不可" },
            if caps.transcript { "可" } else { "不可" },
            if caps.interrupt { "可" } else { "不可" },
        );
        let footer_card = card(theme)
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("ゲートウェイ機能・設定"),
            )
            .child(
                div()
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(cap_text),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        crate::settings::control_button(
                            "hermes-panel-settings",
                            "プラグイン設定",
                            false,
                            theme,
                        )
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.dispatch("plugins.openSettings").err();
                            cx.notify();
                        })),
                    )
                    .child(
                        crate::settings::control_button(
                            "hermes-panel-mcp",
                            "MCP 共有",
                            false,
                            theme,
                        )
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_plugin_mcp(ID).err();
                            cx.notify();
                        })),
                    ),
            );

        div()
            .id("hermes-right-panel")
            .debug_selector(|| "hermes-right-panel".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .track_scroll(&self.hermes.panel_scroll)
            .p_3()
            .gap_3()
            .child(connection_card)
            .child(source_card)
            .child(sessions_card)
            .children(selected_card)
            .child(footer_card)
            .into_any_element()
    }

    pub(super) fn render_hermes_transcript(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = &self.hermes.selected else {
            return div().into_any_element();
        };
        let Some(session) = self.hermes.transcript() else {
            let label = match &self.hermes.status {
                Some(Status::Connected(_)) if !self.hermes.caps.transcript => "この Hermes では履歴を表示できません".into(),
                Some(Status::Connected(_)) if self.hermes.loading_transcript => "読み込み中…".into(),
                Some(Status::Connected(_)) => return div().into_any_element(),
                _ => self.hermes.label(),
            };
            return div()
                .text_color(rgb(theme.fg[1]))
                .child(label)
                .into_any_element();
        };
        let id = id.clone();
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap_3()
            .when(
                self.hermes
                    .detail
                    .as_ref()
                    .is_some_and(|detail| detail.has_older)
                    && self.hermes.caps.transcript,
                |body| {
                    body.child(
                        div()
                            .id("hermes-older")
                            .cursor_pointer()
                            .text_color(rgb(theme.accent))
                            .child("前の発言を読む")
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.detail_follow.keep_offset();
                                root.last_error =
                                    root.hermes.action(Action::Older(id.clone())).err();
                                cx.notify();
                            })),
                    )
                },
            )
            .when(session.turns.is_empty() && !self.hermes.caps.transcript, |body| {
                body.child(div().text_color(rgb(theme.fg[1])).child(
                    "この Hermes では履歴を表示できません",
                ))
            })
            .child(crate::session_list::session_detail_header(session, &[], cx))
            .into_any_element()
    }

    pub(super) fn render_hermes_composer_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let answering = matches!(
            self.hermes.approval().map(|request| &request.kind),
            Some(ApprovalKind::UserInput { .. })
        );
        let has_text = !self.composer.prompt_text().trim().is_empty();
        let running = self.progress_turn().is_some() || self.hermes.selected.as_deref()
            .and_then(|id| self.hermes.row(id)).is_some_and(|row| row.running || row.waiting);
        let pending = self.hermes.sending;
        let ready = if answering { has_text && !self.hermes.approval_answer_pending }
            else { self.hermes.caps.submit && has_text };
        let interrupt = !answering && !ready && self.hermes.can_interrupt() && running;
        let showing_pending = pending && !ready && !interrupt;
        let (glyph, tooltip, command) = if interrupt {
            (Icon::Square, "止める", "thread.interrupt")
        } else if showing_pending {
            (Icon::LoaderCircle, "送信中", "composer.send")
        } else {
            (Icon::ArrowUp, "送信", "composer.send")
        };
        let enabled = ready || interrupt;
        let variant = if ready { ButtonVariant::Primary } else { ButtonVariant::Ghost };
        let color = if ready { theme.on_accent } else if interrupt { theme.fg[0] } else { theme.fg[2] };
        let send = crate::ui::button_shell("hermes-send", variant, false, enabled, theme)
            .size(crate::theme::CONTROL_SM_H + crate::theme::text_units(f32::from(crate::theme::SP_HALF)))
            .flex_shrink_0().px_0().rounded(crate::theme::R_FULL)
            .when(!enabled, |button| button.bg(rgb(theme.bg[2])).opacity(1.))
            .tooltip(crate::theme::command_tooltip(tooltip.into(), command))
            .child(div().flex()
                .debug_selector(|| if interrupt { "hermes-send-stop" } else if ready { "hermes-send-ready" }
                    else { "hermes-send-idle" }.into())
                .child(crate::ui::surface_motion((if interrupt { "hermes-stop" } else if showing_pending { "hermes-sending" }
                    else { "hermes-send" }, usize::from(ready)), crate::ui::icon(glyph, crate::theme::SP_4, color),
                    crate::theme::MOTION_FAST, px(0.))))
            .debug_selector(|| "hermes-send".into())
            .when(showing_pending, |button| button.debug_selector(|| "hermes-send-pending".into()))
            .when(enabled, |button| button.on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                root.focus_composer();
                let _ = root.dispatch(command);
                root.ensure_focus(cx).focus(window);
                cx.notify();
            })));
        div().id("hermes-composer-bar").flex().items_center().justify_end().gap(crate::theme::SP_1)
            .h(crate::theme::CONTROL_H).px(crate::theme::SP_2).w_full().min_w_0()
            .when(!self.composer_secret(), |bar| bar.child(self.window_capture_button(cx)))
            .child(send)
            .into_any_element()
    }

    pub(super) fn create_hermes(&mut self) -> Result<(), String> {
        if !self.hermes.caps.create || self.hermes.create_selection.is_some() {
            return Ok(());
        }
        let generation = self.hermes.next_generation();
        self.hermes.action(Action::Create { generation })?;
        self.hermes.create_selection = Some((self.displayed_key(), self.selection_revision));
        Ok(())
    }

    fn finish_hermes_create(&mut self, id: String, generation: u64) {
        if self.hermes.create_selection.take() == Some((self.displayed_key(), self.selection_revision)) {
            self.last_error = self.select_hermes(id, Some(generation)).err();
        }
    }
}

#[cfg(test)]
mod completion_dedup_tests {
    use super::*;

    fn row(running: bool) -> SessionRow {
        SessionRow { id: "s".into(), title: "s".into(), source: "gui".into(), activity: 1,
            running, waiting: false, tool_activity: None, model: None }
    }

    #[test]
    fn push_and_listing_deduplicate_per_turn_and_reset_for_next_turn() {
        let mut completed_pushed = BTreeSet::from(["s".to_owned()]);
        let pushed_terminal = BTreeSet::from(["s".to_owned()]);
        assert!(pushed_terminal.contains("s"));
        assert!(!completed_pushed.is_empty());
        let empty = BTreeSet::new();
        assert!(!listing_completion(&row(false), Some(&row(true)), &mut completed_pushed, &empty));
        assert!(completed_pushed.is_empty());

        listing_completion(&row(true), Some(&row(false)), &mut completed_pushed, &empty);
        assert!(completed_pushed.is_empty());
        assert!(listing_completion(&row(false), Some(&row(true)), &mut completed_pushed, &empty));
    }
}

fn activity_label(at: u64) -> String {
    if at == 0 {
        return String::new();
    }
    hisyocode_core::session::relative_time(at, crate::sidebar::now_ms())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;
    use hisyocode_core::hermes::{Config, SessionRow, Status};
    use hisyocode_core::ui_prefs::PanelTab;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct HermesTempHome {
        path: PathBuf,
    }

    impl HermesTempHome {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "hisyocode-{tag}-{}-{n}",
                std::process::id(),
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for HermesTempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn hermes_row(id: &str, title: &str, source: &str, activity: u64) -> SessionRow {
        SessionRow {
            id: id.into(),
            title: title.into(),
            source: source.into(),
            model: Some("gpt-5".into()),
            waiting: false,
            running: false,
            activity,
            tool_activity: None,
        }
    }

    fn hermes_composer() -> RootView {
        let mut root = RootView::with_sessions(Vec::new());
        root.focus = Focus::List;
        root.hermes.status = Some(Status::Connected("test".into()));
        root.hermes.caps.submit = true;
        root.hermes.caps.interrupt = true;
        root.hermes.selected = Some("active".into());
        root.hermes.rows = vec![hermes_row("active", "Hermes", "gui", 1)];
        root
    }

    #[gpui::test]
    fn hermes_slash_popup_uses_gateway_commands_and_accepts_tab_and_enter(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = hermes_composer();
            root.focus_composer();
            root.hermes.commands = [
                SlashCommand { name: "model".into(), description: "モデル".into() },
                SlashCommand { name: "review-skill".into(), description: "レビュー".into() },
            ].into();
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_input("/");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        for selector in ["slash-completions-popup", "slash-command-/model", "slash-command-/review-skill"] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }
        assert!(cx.debug_bounds("slash-command-/hooks").is_none());
        assert!(cx.debug_bounds("slash-item-2").is_none());

        cx.simulate_keystrokes("tab");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "/model "));
        view.update(cx, |root, cx| {
            root.composer.set_draft("");
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_input("/rev");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("slash-command-/review-skill").is_some());
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "/review-skill "));
    }

    #[gpui::test]
    fn hermes_question_answer_does_not_show_slash_commands(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = hermes_composer();
            root.focus_composer();
            root.hermes.commands = [SlashCommand { name: "model".into(), description: "モデル".into() }].into();
            root.hermes.status = Some(Status::Connected("test".into()));
            let generation = root.hermes.next_generation();
            root.hermes.selection_generation = generation;
            let prompt = hermes::Prompt::read("clarify", &serde_json::json!({
                "prompt_id":"question","question":"どの形式ですか？"
            }), None).unwrap();
            assert!(root.hermes.apply_detail(HermesTranscript::prepare(DetailDisplay {
                generation,
                session: hisyocode_core::event_replay::session_from_events("active", None, &[]),
                has_older: false,
                prompt_count: 1,
                prompt: Some((&prompt).into()),
            })));
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_input("/");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(view.read_with(cx, |root, _| root.composer_answers_question()));
        assert!(cx.debug_bounds("slash-completions-popup").is_none());
    }

    #[gpui::test]
    fn hermes_send_is_inset_and_tracks_idle_running_and_pending(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| hermes_composer());
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let composer = cx.debug_bounds("composer").unwrap();
        let send = cx.debug_bounds("hermes-send").unwrap();
        assert!(composer.right() - send.right() >= px(6.), "{composer:?} {send:?}");
        assert!(cx.debug_bounds("hermes-send-idle").is_some());
        cx.simulate_click(send.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert_ne!(root.focus, Focus::Composer));

        view.update(cx, |root, cx| {
            root.hermes.rows[0].running = true;
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("hermes-send-stop").is_some());
        let send = cx.debug_bounds("hermes-send").unwrap();
        cx.simulate_click(send.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert_eq!(root.focus, Focus::Composer));

        view.update(cx, |root, cx| {
            root.focus = Focus::List;
            root.composer.set_draft("入力");
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("hermes-send-ready").is_some());
        let send = cx.debug_bounds("hermes-send").unwrap();
        cx.simulate_click(send.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert_eq!(root.focus, Focus::Composer));

        view.update(cx, |root, cx| {
            root.focus = Focus::List;
            root.hermes.sending = true;
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("hermes-send-ready").is_some());
        let send = cx.debug_bounds("hermes-send").unwrap();
        cx.simulate_click(send.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert_eq!(root.focus, Focus::Composer));

        view.update(cx, |root, cx| {
            root.focus = Focus::List;
            root.composer.set_draft("");
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("hermes-send-stop").is_some());
        let send = cx.debug_bounds("hermes-send").unwrap();
        cx.simulate_click(send.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert_eq!(root.focus, Focus::Composer));

        view.update(cx, |root, cx| {
            root.focus = Focus::List;
            root.hermes.rows[0].running = false;
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let send = cx.debug_bounds("hermes-send-pending").unwrap();
        assert!(composer.right() - send.right() >= px(6.));
        cx.simulate_click(send.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert_ne!(root.focus, Focus::Composer));
    }

    #[gpui::test]
    fn hermes_voice_submission_is_restored_on_rejection_or_disconnect(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        view.update(cx, |root, cx| {
            let session = "hermes-test".to_owned();
            let key = hermes_key(&session);
            let text = "Continue testing";
            root.hermes.rows = vec![hermes_row(&session, "Hermes", "desktop", 1)];
            root.select_hermes(session.clone(), Some(1)).unwrap();
            root.toggle_voice_conversation();
            root.composer.set_draft(text);

            let accepted = root.start_voice_delivery(root.voice_selection(), text.into());
            root.hermes.voice_submission = Some(accepted);
            root.hermes.sending = true;
            root.apply_hermes_updates(vec![
                Update::Error("An unrelated action failed".into()),
                Update::SubmitFailed { voice: Some(accepted + 1), reason: "Another submission failed".into() },
            ], cx);
            assert_eq!(root.hermes.voice_submission, Some(accepted));
            assert!(root.hermes.sending);

            root.apply_hermes_updates(vec![
                Update::Accepted { session: session.clone(), text: text.into(), voice: Some(accepted) },
            ], cx);
            assert!(!root.voice_delivery_exists(accepted));
            assert!(!root.hermes.sending);
            assert_eq!(root.composer.draft, text);

            for disconnect in [false, true] {
                let delivery = root.start_voice_delivery(root.voice_selection(), text.into());
                root.hermes.voice_submission = Some(delivery);
                root.hermes.sending = true;
                let reason = if disconnect { "Hermes との接続が切れました" } else { "Hermes が操作を受け付けませんでした" };
                let update = if disconnect {
                    root.toggle_voice_conversation();
                    Update::Status(Status::Failed(reason.into()))
                } else {
                    Update::SubmitFailed { voice: Some(delivery), reason: reason.into() }
                };
                root.apply_hermes_updates(vec![update], cx);
                if disconnect {
                    root.toggle_voice_conversation();
                }
                root.assert_voice_delivery_failed(delivery, &key, text, reason);
                assert_eq!(root.composer.draft, text);
                assert!(!root.hermes.sending);
            }
        });
    }

    #[gpui::test]
    fn announce_and_window_title_follow_hermes_turns(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.hermes.rows = vec![hermes_row("hermes-test", "Hermes の作業", "desktop", 1)];
            root.hermes.has_listing = true;
            root.select_hermes("hermes-test".into(), Some(1)).unwrap();
            root.fill.prefs.screen_reader_announce = true;
            root.sync_announce();
            root
        });
        use hisyocode_core::announce::{TurnNotice, TurnNoticeKind};
        for (at, (running, waiting, notice, status)) in [
            (true, false, None, "作業中"),
            (true, true, Some(TurnNoticeKind::NeedsInput), "確認が必要"),
            (false, false, Some(TurnNoticeKind::Completed), "完了"),
            (true, false, None, "作業中"),
            (false, false, Some(TurnNoticeKind::Failed), "失敗"),
        ].into_iter().enumerate() {
            view.update(cx, |root, _| {
                root.hermes.rows[0].running = running;
                root.hermes.rows[0].waiting = waiting;
                if notice == Some(TurnNoticeKind::Failed) {
                    root.hermes.failed_turns.insert("hermes-test".into(), 2);
                }
                assert!(root.sync_turn_announcements(notice.map(|notice| (
                    hermes_key("hermes-test"), (at as u64, 0), TurnNotice::new(notice, None),
                )).into_iter().collect()));
                assert!(!root.sync_announce());
            });
            cx.update(|window, cx| window.draw(cx).clear());
            assert_eq!(cx.window_title().unwrap(), format!("hisyocode — {status} · Hermes の作業"));
        }
        view.read_with(cx, |root, _| {
            assert_eq!(root.fill.screen_reader.sent, [
                "Hermes の作業、作業を始めました", "Hermes の作業、確認が必要です",
                "Hermes の作業、終わりました", "Hermes の作業、作業を始めました", "Hermes の作業、失敗しました",
            ]);
        });
    }

    #[gpui::test]
    fn announce_hermes_establishes_a_new_baseline_after_configure(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.fill.prefs.screen_reader_announce = true;
            root
        });
        view.update(cx, |root, cx| {
            let running = |id| SessionRow {
                running: true,
                ..hermes_row(id, id, "desktop", 1)
            };
            root.apply_hermes_updates(vec![Update::Sessions(vec![])], cx);
            root.apply_hermes_updates(vec![Update::Sessions(vec![running("first")])], cx);
            assert_eq!(root.fill.screen_reader.sent, ["first、作業を始めました"]);
            root.fill.screen_reader.sent.clear();

            // Feed the listing through the same update handler without a gateway process.
            root.configure_hermes(Config { enabled: false, ..root.hermes.config.clone() });
            root.sync_announce();
            root.apply_hermes_updates(vec![Update::Sessions(vec![running("existing")])], cx);
            assert!(root.fill.screen_reader.sent.is_empty());
            root.apply_hermes_updates(vec![Update::Sessions(vec![running("existing"), running("new")])], cx);
            assert_eq!(root.fill.screen_reader.sent, ["new、作業を始めました"]);
        });
    }

    #[test]
    fn hermes_creation_preserves_selection_changes_while_waiting() {
        let mut root = RootView::new();
        root.select_hermes("original".into(), Some(1)).unwrap();
        root.hermes.create_selection = Some((root.displayed_key(), root.selection_revision));
        root.select_hermes("other".into(), Some(2)).unwrap();
        root.select_hermes("original".into(), Some(3)).unwrap();
        root.finish_hermes_create("first".into(), 4);
        assert_eq!(root.hermes.selected.as_deref(), Some("original"));
        assert!(root.hermes.create_selection.is_none());

        root.hermes.create_selection = Some((root.displayed_key(), root.selection_revision));
        root.finish_hermes_create("second".into(), 5);
        assert_eq!(root.hermes.selected.as_deref(), Some("second"));
    }

    #[test]
    fn hermes_detail_rejects_old_generations_and_other_targets() {
        let mut panel = HermesPanel::new();
        let first = panel.next_generation();
        panel.selected = Some("a".into());
        panel.selection_generation = first;
        let detail = |id, generation| {
            HermesTranscript::prepare(DetailDisplay {
                generation,
                session: hisyocode_core::event_replay::session_from_events(id, None, &[]),
                has_older: generation == first,
                prompt_count: 0,
                prompt: None,
            })
        };
        assert!(panel.apply_detail(detail("a", first)));

        panel.selected = Some("b".into());
        panel.selection_generation = panel.next_generation();
        panel.clear_detail();
        assert!(!panel.apply_detail(detail("a", first)));

        panel.selected = Some("a".into());
        panel.selection_generation = panel.next_generation();
        panel.loading_transcript = true;
        assert!(!panel.apply_detail(detail("a", first)));
        assert!(!panel.apply_detail(detail("b", panel.selection_generation)));
        assert!(panel.loading_transcript);
        assert!(panel.transcript().is_none());

        assert!(panel.apply_detail(detail("a", panel.selection_generation)));
        assert!(!panel.loading_transcript);
        assert!(!panel.detail.as_ref().unwrap().has_older);
        panel.rows = vec![hermes_row("a", "新しい題名", "gui", 3_000)];
        panel.apply_transcript_metadata();
        let transcript = panel.transcript().unwrap();
        assert_eq!(transcript.title.as_deref(), Some("新しい題名"));
        assert_eq!(transcript.model.model.as_deref(), Some("gpt-5"));
        assert_eq!(transcript.updated_at, Some(3_000));

        panel.selected = None;
        panel.clear_detail();
        assert!(!panel.apply_detail(detail("a", panel.selection_generation)));
    }

    #[gpui::test]
    fn hermes_commands_follow_the_current_selection_and_generation(cx: &mut gpui::TestAppContext) {
        let view = cx.new(|_| RootView::new());
        view.update(cx, |root, cx| {
            let catalog = |selection, name| Update::Commands {
                selection,
                commands: vec![SlashCommand { name: String::from(name), description: String::new() }],
            };
            let scoped = |id: &str, generation, name| catalog(Some((id.to_owned(), generation)), name);
            root.apply_hermes_updates(vec![catalog(None, "global")], cx);
            assert_eq!(root.hermes.commands[0].name, "global");

            root.select_hermes("a".into(), Some(1)).unwrap();
            root.apply_hermes_updates(vec![scoped("a", 1, "help")], cx);
            assert_eq!(root.hermes.commands[0].name, "help");
            root.select_hermes("b".into(), Some(2)).unwrap();
            assert!(root.hermes.commands.is_empty());
            root.apply_hermes_updates(vec![scoped("a", 1, "old"), catalog(None, "global")], cx);
            assert!(root.hermes.commands.is_empty());

            root.select_hermes("a".into(), Some(3)).unwrap();
            root.apply_hermes_updates(vec![scoped("a", 3, "current"), scoped("a", 1, "old")], cx);
            assert_eq!(root.hermes.commands[0].name, "current");
            root.apply_hermes_updates(vec![Update::Commands {
                selection: Some(("a".into(), 3)), commands: Vec::new(),
            }], cx);
            assert!(root.hermes.commands.is_empty());
        });
    }

    #[test]
    fn hermes_progress_survives_a_completed_slash_turn() {
        use hisyocode_core::session::{CommandContext, TurnItem, TurnStatus};
        let mut root = hermes_composer();
        let mut session = super::super::test_session("hermes-active", "Hermes", TurnStatus::Running);
        session.turns[0].started_at = Some(1_700_000_000_000);
        session.turns[0].items = vec![TurnItem::Command {
            command: "cargo check".into(),
            context: CommandContext { started_at: Some(1_700_000_000_001), cwd: None },
            exit_code: None,
            output: None,
            end: Default::default(),
        }];
        let mut slash_turn = session.turns[0].clone();
        slash_turn.index += 1;
        slash_turn.status = TurnStatus::Completed;
        slash_turn.started_at = Some(1_700_000_000_002);
        slash_turn.items = vec![TurnItem::UserMessage { text: "/model".into() }];
        session.turns.push(slash_turn);

        root.hermes.selected = Some(session.id.0.clone());
        let generation = root.hermes.next_generation();
        root.hermes.selection_generation = generation;
        assert!(root.hermes.apply_detail(HermesTranscript::prepare(DetailDisplay {
            generation, session, has_older: false, prompt_count: 0, prompt: None,
        })));

        assert!(root.hermes.progress().is_some());
        assert!(root.progress_turn().is_some());
    }

    #[gpui::test]
    fn hermes_transcript_find_navigates_and_highlights(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::session::{AgentKind, TurnItem, TurnStatus};
        let mut root = RootView::with_sessions(Vec::new());
        let mut session = super::super::test_session("hermes-find", "Hermes", TurnStatus::Completed);
        session.agent = AgentKind::Other("Hermes".into());
        session.turns[0].items = (0..12).map(|index| match index {
            0 => TurnItem::Reasoning { text: "最初の検索対象".into() },
            10 => TurnItem::AssistantMessage { text: "次の検索対象".into() },
            _ => TurnItem::AssistantMessage { text: "別の発言\n\n".repeat(8) },
        }).collect();
        root.hermes.selected = Some(session.id.0.clone());
        root.hermes.caps.transcript = true;
        let generation = root.hermes.next_generation();
        root.hermes.selection_generation = generation;
        assert!(root.hermes.apply_detail(HermesTranscript::prepare(DetailDisplay {
            generation, session, has_older: false, prompt_count: 0, prompt: None,
        })));
        crate::root::assert_displayed_transcript_find(cx, root, (0, 0), (0, 10));
    }

    #[gpui::test]
    fn hermes_sidebar_filtering_and_right_panel_controls(cx: &mut gpui::TestAppContext) {
        let home = HermesTempHome::new("hermes-panel-ui");
        let dir = home.path.clone();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.term_base = Some(dir);
            root.hermes.config.enabled = true;
            root.hermes.status = Some(Status::Connected("v0.23.2".into()));
            root.hermes.caps.create = true;
            root.hermes.rows = vec![
                hermes_row("s-tg", "Telegram 会話", "telegram", 3_000),
                hermes_row("s-gui", "GUI 会話", "gui", 2_000),
            ];
            root
        });
        cx.simulate_resize(size(px(1200.), px(760.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        view.read_with(cx, |root, _| {
            assert_eq!(root.hermes.config.source_filter, "desktop");
        });
        assert!(cx.debug_bounds("hermes-group").is_some());
        assert!(cx.debug_bounds("hermes-new").is_some());
        assert!(cx.debug_bounds("hermes-open-panel").is_some());
        assert!(cx.debug_bounds("hermes-row-s-gui").is_some());
        assert!(cx.debug_bounds("hermes-row-s-tg").is_none());

        let open_btn = cx.debug_bounds("hermes-open-panel").unwrap().center();
        cx.simulate_click(open_btn, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        view.read_with(cx, |root, _| {
            assert_eq!(root.panel_tab(), Some(PanelTab::Hermes));
        });
        for selector in [
            "right-panel-tab-hermes",
            "hermes-right-panel",
            "hermes-source-desktop",
            "hermes-source-all",
            "hermes-source-telegram",
            "hermes-panel-row-s-gui",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }
        assert!(cx.debug_bounds("hermes-panel-row-s-tg").is_none());

        let all_btn = cx.debug_bounds("hermes-source-all").unwrap().center();
        cx.simulate_click(all_btn, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        view.read_with(cx, |root, _| {
            assert_eq!(root.hermes.config.source_filter, "all");
        });
        assert!(cx.debug_bounds("hermes-row-s-tg").is_some());
        assert!(cx.debug_bounds("hermes-more").is_some());
        assert!(cx.debug_bounds("hermes-panel-row-s-tg").is_some());
        assert!(cx.debug_bounds("hermes-panel-row-s-gui").is_some());

        let more_btn = cx.debug_bounds("hermes-more").unwrap().center();
        cx.simulate_click(more_btn, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("hermes-row-s-gui").is_some());

        let saved_all: Config = serde_json::from_str(
            &std::fs::read_to_string(home.path.join(".hisyocode/hermes.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved_all.source_filter, "all");

        let tg_btn = cx.debug_bounds("hermes-source-telegram").unwrap().center();
        cx.simulate_click(tg_btn, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        view.read_with(cx, |root, _| {
            assert_eq!(root.hermes.config.source_filter, "telegram");
        });
        assert!(cx.debug_bounds("hermes-panel-row-s-tg").is_some());

        let saved_tg: Config = serde_json::from_str(
            &std::fs::read_to_string(home.path.join(".hisyocode/hermes.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved_tg.source_filter, "telegram");
    }

    #[gpui::test]
    fn hermes_consecutive_sends_queue_dispatch_on_accept_and_restore_on_failure(cx: &mut gpui::TestAppContext) {
        let (tx, rx) = std::sync::mpsc::channel();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = hermes_composer();
            root.hermes.test_actions = Some(tx);
            root
        });
        view.update(cx, |root, cx| {
            root.composer.set_draft("first");
            root.send_hermes(None).unwrap();
            assert!(root.composer.draft.is_empty());
            assert!(root.hermes.sending);
            assert!(matches!(rx.try_recv(), Ok(Action::Submit { text, voice: None, .. }) if text == "first"));

            root.composer.set_draft("second");
            root.send_hermes(None).unwrap();
            assert!(root.composer.draft.is_empty());
            assert_eq!(root.hermes.pending_sends.len(), 1);
            assert!(rx.try_recv().is_err());

            root.composer.set_draft("third draft");
            root.apply_hermes_updates(vec![
                Update::Accepted { session: "active".into(), text: "first".into(), voice: None },
            ], cx);
            assert_eq!(root.composer.draft, "third draft");
            assert!(root.hermes.sending);
            assert!(root.hermes.pending_sends.is_empty());
            assert!(matches!(rx.try_recv(), Ok(Action::Submit { text, voice: None, .. }) if text == "second"));

            root.composer.set_draft("");
            root.apply_hermes_updates(vec![
                Update::SubmitFailed { voice: None, reason: "gateway error".into() },
            ], cx);
            assert!(!root.hermes.sending);
            assert_eq!(root.last_error.as_deref(), Some("gateway error"));
            assert_eq!(root.composer.draft, "second");
        });
    }
}
