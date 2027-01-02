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
use hisyocode_core::settings::sidebar_plugins::SidebarBlock;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::desktop::notify::Kind;

mod view;

const ID: &str = "hermes";
const LOGO: ProviderAsset = ProviderAsset {
    id: ID,
    path: "providers/nousresearch.svg",
    bytes: include_bytes!("../../../assets/providers/nousresearch.svg"),
    color: false,
};

pub(in crate::root) struct HermesPlugin;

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
    pub(in crate::root) transcript_plan: Option<TranscriptPlan>,
    pub(in crate::root) transcript_revision: u64,
    next_generation: u64,
    selection_generation: u64,
    loading_transcript: bool,
    pub(in crate::root) selected: Option<String>,
    pub(crate) editing: Option<InputField>,
    pub(in crate::root) host: String,
    pub(in crate::root) profile: String,
    pub(in crate::root) panel_dismissed: bool,
    pub(in crate::root) panel_scroll: gpui::ScrollHandle,
    sending: bool,
    voice_submission: Option<u64>,
    in_flight_draft: Option<(String, PromptStash)>,
    pending_sends: VecDeque<PendingHermesSend>,
    create_selection: Option<(Option<ThreadKey>, u64)>,
    pub(in crate::root) approval_answer_pending: bool,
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

pub(in crate::root) fn active_turn(session: &Session) -> Option<&hisyocode_core::session::Turn> {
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
    pub(in crate::root) fn new() -> Self {
        Self {
            host: Config::default().host,
            ..Self::default()
        }
    }

    pub(in crate::root) fn enabled(&self) -> bool {
        self.config.enabled
    }

    #[cfg(test)]
    pub(in crate::root) fn enable_for_sidebar_test(&mut self) {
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

    pub(in crate::root) fn stop(&mut self) {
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

    pub(in crate::root) fn keys(&self) -> impl Iterator<Item = hisyocode_core::threads::ThreadKey> + '_ {
        self.rows.iter().map(|row| hermes_key(&row.id))
    }

    pub(in crate::root) fn waiting_keys(&self) -> Vec<hisyocode_core::threads::ThreadKey> {
        let visible = hermes::filter_rows(&self.rows, &self.config.source_filter);
        let mut ids: Vec<_> = visible.iter().filter(|row| row.waiting).map(|row| row.id.clone()).collect();
        ids.sort();
        ids.into_iter().map(|id| hermes_key(&id)).collect()
    }

    pub(in crate::root) fn title(&self, id: &str) -> &str {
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

    pub(in crate::root) fn turn_status(&self, id: &str) -> Option<crate::session_list::RowStatus> {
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

    pub(in crate::root) fn transcript(&self) -> Option<&Session> {
        self.detail.as_ref().map(|detail| &detail.session)
    }

    pub(in crate::root) fn progress(&self) -> Option<&TurnProgress> {
        self.progress.as_ref()
    }

    pub(in crate::root) fn connected(&self) -> bool {
        matches!(self.status, Some(Status::Connected(_)))
    }

    pub(in crate::root) fn can_interrupt(&self) -> bool {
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

    pub(in crate::root) fn approval(&self) -> Option<&ApprovalRequest> {
        self.detail.as_ref()?.prompt.as_ref()
            .filter(|_| matches!(self.status, Some(Status::Connected(_))))
            .map(|prompt| prompt.request(self.answers.len()))
    }

    pub(in crate::root) fn prompt_choices(&self) -> Option<&[String]> {
        self.detail
            .as_ref()?
            .prompt
            .as_ref()
            .map(|prompt| prompt.choices.as_slice())
    }

    pub(in crate::root) fn prompt_count(&self) -> usize {
        self.detail
            .as_ref()
            .map_or(0, |detail| detail.prompt_count)
    }

    pub(in crate::root) fn can_compose(&self) -> bool {
        self.caps.submit
            || matches!(
                self.approval().map(|request| &request.kind),
                Some(ApprovalKind::UserInput { .. })
            )
    }

    pub(in crate::root) fn slash_commands(&self) -> &[SlashCommand] {
        &self.commands
    }
}

fn terminal_activity(kind: hisyocode_core::desktop::notify::Kind) -> bool {
    matches!(kind, hisyocode_core::desktop::notify::Kind::Completed | hisyocode_core::desktop::notify::Kind::Approval
        | hisyocode_core::desktop::notify::Kind::Question | hisyocode_core::desktop::notify::Kind::Failed)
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

pub(in crate::root) fn hermes_key(id: &str) -> hisyocode_core::threads::ThreadKey {
    hisyocode_core::threads::ThreadKey(format!("hermes:{id}"))
}

impl RootView {
    #[cfg(test)]
    pub(in crate::root) fn connect_collapsed_hermes_for_sidebar_test(&mut self) {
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

    pub(in crate::root) fn start_hermes(&mut self, config: Config, cx: &mut Context<Self>) {
        self.configure_hermes(config);
        cx.on_app_quit(|root, cx| {
            let client = root.hermes.client.take();
            cx.background_executor().spawn(async move { drop(client); })
        })
        .detach();
    }

    pub(in crate::root) fn reload_hermes(&mut self, config: Config) -> bool {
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

    pub(in crate::root) fn toggle_hermes(&mut self) -> Result<(), String> {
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

    pub(in crate::root) fn save_hermes(&mut self, enabled: bool) -> Result<(), String> {
        let next = Config {
            enabled,
            host: self.hermes.host.trim().to_owned(),
            profile: self.hermes.profile.trim().to_owned(),
            source_filter: self.hermes.config.source_filter.clone(),
        };
        self.apply_hermes_config(next)
    }

    pub(in crate::root) fn reconnect_hermes(&mut self) -> Result<(), String> {
        self.save_hermes(true)
    }

    pub(in crate::root) fn refresh_hermes(&mut self) -> Result<(), String> {
        self.hermes.action(Action::Refresh)
    }

    pub(in crate::root) fn open_hermes_panel(&mut self) {
        self.hermes.panel_dismissed = false;
        self.show_panel_tab(super::PanelTab::Hermes);
    }

    pub(in crate::root) fn toggle_hermes_panel(&mut self) -> Result<(), String> {
        self.toggle_panel_tab(super::PanelTab::Hermes)
    }

    pub(in crate::root) fn set_hermes_source_filter(&mut self, filter: &str) -> Result<(), String> {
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

    pub(in crate::root) fn leave_hermes(&mut self) {
        if self.hermes.selected.take().is_none() {
            return;
        }
        self.hermes.clear_detail();
        if let Some(client) = &self.hermes.client {
            let _ = client.send(Action::Close);
        }
    }

    pub(in crate::root) fn select_hermes(&mut self, id: String, created: Option<u64>) -> Result<(), String> {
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
        if self.session_grid.open {
            self.session_grid
                .requests
                .push(super::session_grid::GridRequest::Close);
        }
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

    pub(in crate::root) fn drive_hermes(&mut self, cx: &mut Context<Self>) {
        let updates: Vec<_> = self
            .hermes
            .client
            .as_ref()
            .map_or_else(Vec::new, |client| client.updates().collect());
        self.apply_hermes_updates(updates, cx);
    }

    fn apply_hermes_updates(&mut self, updates: Vec<Update<HermesTranscript>>, cx: &mut Context<Self>) {
        use hisyocode_core::desktop::announce::{TurnNotice, TurnNoticeKind};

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
                    use hisyocode_core::desktop::notify::{Activity, Kind};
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
                        let at = if transition { hisyocode_core::sys::now_ms() } else { row.activity };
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
                            self.fill.announce(hisyocode_core::desktop::announce::sent());
                        } else if self.hermes.selected.as_ref() == Some(&session) {
                            if !had_stashed && self.composer.prompt_text() == text {
                                self.composer.set_draft("");
                            }
                            self.fill.announce(hisyocode_core::desktop::announce::sent());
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

    pub(in crate::root) fn send_hermes(&mut self, voice: Option<u64>) -> Result<(), String> {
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

    pub(in crate::root) fn interrupt_hermes(&self) -> Result<(), String> {
        let id = self
            .hermes
            .selected
            .clone()
            .filter(|_| self.hermes.caps.interrupt)
            .ok_or("この Hermes では中断できません")?;
        self.hermes.action(Action::Interrupt(id))
    }

    pub(in crate::root) fn respond_hermes(&mut self, answer: String) -> Result<(), String> {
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

    pub(in crate::root) fn create_hermes(&mut self) -> Result<(), String> {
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
mod completion_dedup_tests;

fn activity_label(at: u64) -> String {
    if at == 0 {
        return String::new();
    }
    hisyocode_core::session::relative_time(at, hisyocode_core::sys::now_ms())
}

#[cfg(test)]
mod tests;
