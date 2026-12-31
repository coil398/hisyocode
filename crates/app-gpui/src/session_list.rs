use hisyocode_core::ui_prefs::TranscriptDetail;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{ClickEvent, Context, SharedString, Styled, Window, div, px, rgb};
use hisyocode_core::event_replay;
use hisyocode_core::queue::AutoResume;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::session::tool_view::{self, CommandStatus};
use hisyocode_core::session::{
    AgentKind, ApprovalKind, ErrorClass, PlanStep, Session,
    Turn, TurnItem, TurnStatus,
};
use crate::root::live_duration::{self, LiveDurations};
use crate::transcript::cache::PreparedRows;
use crate::transcript::image::ImageSizes;
use hisyocode_core::session::conversation_image::ConversationImage;

mod render;
mod rows;
mod status;
mod work_log;

use render::{
    adjacent_attachments, attachment_paths, disclosure, is_work, mark_hit,
    timeline_segments, tool_images, tool_output, work_images_id, wrapped_line, TimelineSegment,
};
#[cfg(test)]
use render::{usage_limit_message, UsageLimitMessageKind};
pub use render::{item_text, shows_in_detail};
pub(crate) use render::{
    AttachmentContext, PreparedAttachment, append_text_attachments, display_math, is_short_message,
    markdown_visible_text, prose_line, render_recent_message_preview, render_rows, stacked_text, text_highlights,
    user_message_attachments,
};
pub(super) use render::{file_change_text, joined_assistant_text, usage_limit_completed_at};
#[cfg(test)]
pub(super) use render::interrupted_message_index;
use rows::{TranscriptPart, turn_parts};
pub(crate) use rows::{TranscriptAppearance, TranscriptPlan, TranscriptRow, transcript_rows};
pub(super) use rows::{first_assistant_message, windowed_rows};
pub use status::{
    AttentionReason, RowStatus, agent_label, approval_lines, context_text, display_title,
    last_turn_status, model_text, pending_count, repo_label, row_status, usage_text,
};
pub(crate) use status::{
    join_meta, rollup_status, runtime_name, status_badge, status_badge_label, thread_tree,
    token_usage_text,
};
pub(super) use status::sidebar_attention;
use work_log::{
    reasoning_block, work_item_keys, work_log_header, RECENT_WORK_ENTRIES, ToolPresentation,
    WorkLogPresentation, WorkPresentation,
};
#[cfg(test)]
use work_log::{command_status_in_turn, reasoning_block_heading};
pub(crate) use work_log::{
    active_turn_start, session_activity, sidebar_completed_at, sleeping_since, WorkLogKey, WorkLogs,
};
pub(super) use work_log::{tool_status_in_turn, unobserved_work_logs};

pub fn load_sessions() -> Vec<Session> {
    load_list().sessions
}

pub fn load_list() -> SessionList {
    load_owned(&hisyocode_core::sys::home_dir(), None)
}

pub(crate) fn load_owned(home: &Path, supervisor: Option<&hisyocode_core::agent::Supervisor>) -> SessionList {
    let mut list = SessionList::new(Vec::new());
    for id in event_replay::list_thread_ids(home) {
        if let Some((session, reconnectable)) = load_owned_thread(home, &id, supervisor) {
            if reconnectable {
                list.reconnectable.insert(ThreadKey::of(&session));
            }
            if let Some(input) = hisyocode_core::session::titles::Input::from_session(&session) {
                list.title_inputs.insert(ThreadKey::of(&session), input);
            }
            list.push(session);
        }
    }
    list
}

pub(crate) fn load_thread(home: &Path, id: &str, supervisor: Option<&hisyocode_core::agent::Supervisor>) -> Option<Session> {
    load_owned_thread(home, id, supervisor).map(|(session, _)| session)
}

pub(super) fn session_metadata(session: &Session) -> Session {
    Session {
        id: session.id.clone(), agent: session.agent.clone(), cwd: session.cwd.clone(),
        location: session.location.clone(), model: session.model.clone(), title: None, title_from_provider: false, git: None,
        parent: None, turns: Vec::new(), pending_approvals: Vec::new(), usage: Default::default(),
        goal: None, context: None, context_updated_at: None, compacting_since: None, started_at: None, updated_at: None,
    }
}

pub(crate) fn load_owned_thread(home: &Path, id: &str, supervisor: Option<&hisyocode_core::agent::Supervisor>) -> Option<(Session, bool)> {
    let session = event_replay::replay_with_supervisor(home, id, supervisor).ok()?;
    Some(finish_owned_thread(home, id, session))
}

pub(super) fn finish_owned_thread(home: &Path, id: &str, session: Session) -> (Session, bool) {
    finish_owned_summary_impl(home, id, session, true)
}

pub(super) fn finish_owned_summary_thread(home: &Path, id: &str, session: Session) -> (Session, bool) {
    finish_owned_summary_impl(home, id, session, false)
}

fn finish_owned_summary_impl(home: &Path, id: &str, mut session: Session, complete_usage: bool) -> (Session, bool) {
    if session.title.is_none() {
        session.title = hisyocode_core::session::titles::suggest(&session);
    }
    if complete_usage && session.agent == AgentKind::OpenCode && session.id.0 != id
        && session.turns.iter().any(|turn| turn.usage.is_none())
    {
        if let Err(error) = hisyocode_core::scan::complete_opencode_usage(home, &mut session) {
            hisyocode_core::dlog::err("app.owned.opencode-usage", &format!("thread={id} {error}"));
        }
    }
    let reconnectable = session.id.0 != id && session.cwd.is_some()
        && matches!(runtime_name(&session.agent), "agy" | "opencode" | "grok" | "cursor" | "devin");
    session.id.0 = id.to_owned();
    (session, reconnectable)
}

pub struct SessionList {
    pub sessions: Vec<Session>,
    pub selected: Option<usize>,
    indices: HashMap<ThreadKey, usize>,
    pub(crate) reconnectable: BTreeSet<ThreadKey>,
    pub(crate) external_writers: BTreeSet<ThreadKey>,
    opened_external: BTreeSet<ThreadKey>,
    pub(super) title_inputs: BTreeMap<ThreadKey, hisyocode_core::session::titles::Input>,
    detail: Option<(usize, Arc<Session>)>,
    pub(crate) detail_revision: u64,
    pub(super) sidebar_revision: u64,
    pub(crate) turn_notices: Vec<crate::fill::TurnEvent>,
    pub(crate) unread_activity: Vec<(ThreadKey, Option<hisyocode_core::desktop::notify::Activity>, String)>,
}

impl SessionList {
    pub fn new(sessions: Vec<Session>) -> Self {
        let mut indices = HashMap::with_capacity(sessions.len());
        let mut title_inputs = BTreeMap::new();
        for (index, session) in sessions.iter().enumerate() {
            let key = ThreadKey::of(session);
            if let Some(input) = hisyocode_core::session::titles::Input::from_session(session) {
                title_inputs.insert(key.clone(), input);
            }
            indices.entry(key).or_insert(index);
        }
        Self { sessions, selected: None, indices, reconnectable: BTreeSet::new(), external_writers: BTreeSet::new(), opened_external: BTreeSet::new(), title_inputs, detail: None, detail_revision: 0, sidebar_revision: 0, turn_notices: Vec::new(), unread_activity: Vec::new() }
    }

    pub fn select(&mut self, index: usize) {
        if index < self.sessions.len() {
            if self.selected != Some(index) {
                self.detail = None;
            }
            self.selected = Some(index);
        }
    }

    pub(crate) fn take_detail(&mut self) -> Option<std::sync::Arc<Session>> {
        self.detail_revision += 1;
        self.detail.take().map(|(_, detail)| detail)
    }

    pub(crate) fn set_detail(&mut self, detail: impl Into<std::sync::Arc<Session>>) {
        self.detail_revision += 1;
        self.detail = self.selected.map(|index| (index, detail.into()));
    }

    pub fn selected_session(&self) -> Option<&Session> {
        let index = self.selected?;
        match &self.detail {
            Some((loaded, detail)) if *loaded == index => Some(detail),
            _ => self.sessions.get(index),
        }
    }

    pub fn selected_session_mut(&mut self) -> Option<&mut Session> {
        self.detail_revision += 1;
        let index = self.selected?;
        match &mut self.detail {
            Some((loaded, detail)) if *loaded == index => Some(Arc::make_mut(detail)),
            _ => {
                self.sidebar_revision += 1;
                self.sessions.get_mut(index)
            }
        }
    }

    pub(crate) fn selected_snapshot(&self) -> Option<Arc<Session>> {
        self.selected_detail().cloned()
            .or_else(|| self.sessions.get(self.selected?).map(|session| Arc::new(session.clone())))
    }

    pub(super) fn selected_detail(&self) -> Option<&Arc<Session>> {
        let (index, detail) = self.detail.as_ref()?;
        (self.selected == Some(*index)).then_some(detail)
    }

    pub fn index_of(&self, key: &ThreadKey) -> Option<usize> {
        self.indices.get(key).copied()
            .filter(|&index| self.sessions.get(index).is_some_and(|session| ThreadKey::of(session) == *key))
            .or_else(|| self.sessions.iter().position(|session| ThreadKey::of(session) == *key))
    }

    pub(crate) fn push(&mut self, session: Session) {
        self.sidebar_revision += 1;
        self.indices.entry(ThreadKey::of(&session)).or_insert(self.sessions.len());
        self.sessions.push(session);
    }

    pub(super) fn open_external(&mut self, session: Session) -> ThreadKey {
        let key = ThreadKey::of(&session);
        if self.index_of(&key).is_none() || self.opened_external.contains(&key) {
            if let Some(input) = hisyocode_core::session::titles::Input::from_session(&session) {
                self.title_inputs.insert(key.clone(), input);
            }
            self.upsert_provisional(&key, session);
            self.opened_external.insert(key.clone());
        }
        key
    }

    pub(super) fn is_opened_external(&self, key: &ThreadKey) -> bool {
        self.opened_external.contains(key)
    }

    pub(super) fn carry_opened_external(&mut self, old: &mut Self) {
        for key in std::mem::take(&mut old.opened_external) {
            if self.index_of(&key).is_none() {
                if let Some(index) = old.index_of(&key) {
                    self.push(old.sessions[index].clone());
                    if let Some(input) = old.title_inputs.remove(&key) {
                        self.title_inputs.insert(key.clone(), input);
                    }
                    self.opened_external.insert(key);
                }
            }
        }
    }

    pub(super) fn upsert_provisional(&mut self, key: &ThreadKey, session: Session) -> bool {
        if let Some(index) = self.index_of(key) {
            if self.sessions[index] == session {
                return false;
            }
            self.sessions[index] = session;
            self.sidebar_revision += 1;
            if self.selected == Some(index) {
                self.take_detail();
            }
        } else {
            self.push(session);
        }
        true
    }
}

pub(crate) fn session_detail_header(
    session: &Session,
    sessions: &[Session],
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Stateful<gpui::Div> {
    let theme = crate::theme::Theme::current();
    let mut body = div()
        .id("session-detail")
        .flex()
        .flex_col()
        .w_full()
        .min_w(px(0.))
        .gap(crate::theme::SP_4);
    let children: Vec<_> = sessions.iter()
        .filter(|child| child.id != session.id && child.parent.as_ref() == Some(&session.id))
        .collect();
    if !children.is_empty() {
        body = body.child(wrapped_line(format!("サブ {}", children.len())));
    }
    for child in children {
        let key = ThreadKey::of(child);
        body = body.child(
            div().id(SharedString::from(format!("sub-{}", key.0))).cursor_pointer()
                .flex().items_center().justify_between().gap_2()
                .child(crate::theme::single_line(display_title(child).to_owned()).flex_1())
                .child(status_badge(row_status(child), theme))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.select_key(&key);
                    cx.notify();
                })),
        );
    }
    body
}

impl Render for SessionList {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::theme::Theme::current();
        let sessions: BTreeMap<_, _> = self.sessions.iter().map(|session| (ThreadKey::of(session), session)).collect();
        let (_, children) = thread_tree(&self.sessions, &sessions.keys().cloned().collect(), &BTreeMap::new());
        let own_status = |key: &ThreadKey| row_status(sessions[key]);
        let mut rows: Vec<_> = sessions.iter()
            .map(|(key, session)| (rollup_status(key, &children, &own_status), *session)).collect();
        rows.sort_by_key(|(status, _)| status.priority());
        div().flex().flex_col().children(rows.into_iter().map(|(status, session)| {
            div().flex().items_center().justify_between().gap_2().px_4().py_2()
                .child(div().min_w(px(0.)).flex().flex_col()
                    .child(div().truncate().child(display_title(session).to_owned()))
                    .child(div().truncate().text_size(crate::theme::TEXT_MICRO)
                        .text_color(rgb(theme.fg[1]))
                        .child(join_meta([repo_label(session), agent_label(&session.agent)]))))
                .child(status_badge(status, theme))
        }))
    }
}

#[cfg(test)]
mod tool_filter_tests;
