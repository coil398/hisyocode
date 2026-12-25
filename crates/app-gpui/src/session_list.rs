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
use hisyocode_core::tool_view::{self, CommandStatus};
use hisyocode_core::session::{
    AgentKind, ApprovalKind, ErrorClass, PlanStep, Session,
    Turn, TurnItem, TurnStatus,
};
use crate::root::live_duration::{self, LiveDurations};
use crate::transcript_cache::PreparedRows;
use crate::transcript_image::ImageSizes;
use hisyocode_core::conversation_image::ConversationImage;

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
            if let Some(input) = hisyocode_core::titles::Input::from_session(&session) {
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

pub(super) fn finish_owned_thread(home: &Path, id: &str, mut session: Session) -> (Session, bool) {
    if session.title.is_none() {
        session.title = hisyocode_core::titles::suggest(&session);
    }
    if session.agent == AgentKind::OpenCode && session.id.0 != id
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
    opened_external: BTreeSet<ThreadKey>,
    pub(super) title_inputs: BTreeMap<ThreadKey, hisyocode_core::titles::Input>,
    detail: Option<(usize, Arc<Session>)>,
    pub(crate) detail_revision: u64,
    pub(super) sidebar_revision: u64,
    pub(crate) turn_notices: Vec<crate::fill::TurnEvent>,
    pub(crate) unread_activity: Vec<(ThreadKey, Option<hisyocode_core::notify::Activity>, String)>,
}

impl SessionList {
    pub fn new(sessions: Vec<Session>) -> Self {
        let mut indices = HashMap::with_capacity(sessions.len());
        let mut title_inputs = BTreeMap::new();
        for (index, session) in sessions.iter().enumerate() {
            let key = ThreadKey::of(session);
            if let Some(input) = hisyocode_core::titles::Input::from_session(session) {
                title_inputs.insert(key.clone(), input);
            }
            indices.entry(key).or_insert(index);
        }
        Self { sessions, selected: None, indices, reconnectable: BTreeSet::new(), opened_external: BTreeSet::new(), title_inputs, detail: None, detail_revision: 0, sidebar_revision: 0, turn_notices: Vec::new(), unread_activity: Vec::new() }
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
            if let Some(input) = hisyocode_core::titles::Input::from_session(&session) {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptRow {
    Item(usize, usize),
    JoinedAssistant { turn: usize, first: usize, last: usize },
    Pending(usize),
    Attachments { turn: usize, range: Range<usize> },
    WorkLog { key: WorkLogKey, turn: usize, range: Range<usize>, open: bool },
    WorkMore { key: WorkLogKey, turn: usize, hidden: usize },
    WorkImages { key: WorkLogKey, turn: usize, range: Range<usize> },
    WorkItem(usize, usize, WorkLogKey),
    History(usize),
}

pub(crate) type TranscriptAppearance = (usize, usize, bool);

impl TranscriptRow {
    pub(crate) fn same_slot(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::JoinedAssistant { turn, first, .. }, Self::Item(other_turn, other_first))
            | (Self::Item(other_turn, other_first), Self::JoinedAssistant { turn, first, .. })
            | (Self::JoinedAssistant { turn, first, .. },
                Self::JoinedAssistant { turn: other_turn, first: other_first, .. }) =>
                turn == other_turn && first == other_first,
            (Self::Attachments { turn, range }, Self::Attachments { turn: other_turn, range: other_range }) =>
                turn == other_turn && range.start == other_range.start,
            (Self::WorkLog { key, .. }, Self::WorkLog { key: other_key, .. })
            | (Self::WorkMore { key, .. }, Self::WorkMore { key: other_key, .. })
            | (Self::WorkImages { key, .. }, Self::WorkImages { key: other_key, .. })
            | (Self::WorkItem(_, _, key), Self::WorkItem(_, _, other_key)) => key == other_key,
            _ => self == other,
        }
    }

    pub(crate) fn turn_pos(&self) -> usize {
        match self {
            Self::Item(turn, _) | Self::WorkItem(turn, _, _) | Self::History(turn)
            | Self::JoinedAssistant { turn, .. }
            | Self::Attachments { turn, .. } | Self::WorkLog { turn, .. }
            | Self::WorkMore { turn, .. } | Self::WorkImages { turn, .. } => *turn,
            Self::Pending(_) => usize::MAX,
        }
    }

    pub(crate) fn matches(&self, session: &Session, hit: (u32, usize)) -> bool {
        match self {
            Self::Item(turn, item) | Self::WorkItem(turn, item, _) =>
                (session.turns[*turn].index, *item) == hit,
            Self::JoinedAssistant { turn, first, last } =>
                session.turns[*turn].index == hit.0 && (*first..=*last).contains(&hit.1)
                    && matches!(session.turns[*turn].items.get(hit.1), Some(TurnItem::AssistantMessage { .. })),
            _ => false,
        }
    }

    pub(super) fn is_navigation_anchor(&self, session: &Session) -> bool {
        match *self {
            Self::History(_) | Self::Pending(_) | Self::JoinedAssistant { .. } => true,
            Self::Item(turn, item) => matches!(
                session.turns.get(turn).and_then(|turn| turn.items.get(item)),
                Some(TurnItem::UserMessage { .. } | TurnItem::AssistantMessage { .. })
            ),
            _ => false,
        }
    }

    pub(crate) fn gap_before(&self, previous: Option<&Self>) -> gpui::Pixels {
        match self {
            Self::WorkMore { .. } | Self::WorkImages { .. } | Self::WorkItem(..) => crate::theme::SP_1,
            Self::Pending(_) => crate::theme::SP_6,
            _ if previous.is_some_and(|previous| previous.turn_pos() != self.turn_pos()) => crate::theme::SP_6,
            _ => crate::theme::SP_3,
        }
    }

    pub(crate) fn appearance_key(&self) -> Option<TranscriptAppearance> {
        match self {
            Self::Item(turn, item) | Self::JoinedAssistant { turn, first: item, .. } =>
                Some((*turn, *item, false)),
            Self::WorkItem(turn, item, _) => Some((*turn, *item, true)),
            Self::Pending(item) => Some((usize::MAX, *item, false)),
            Self::Attachments { turn, range } => Some((*turn, range.start, false)),
            _ => None,
        }
    }
}

pub(crate) fn transcript_rows(
    session: &Session,
    mode: TranscriptDetail,
    find_hit: Option<(u32, usize)>,
    work_logs: Option<&WorkLogs>,
) -> Vec<TranscriptRow> {
    windowed_rows(session, mode, find_hit, work_logs, None, None)
}

pub(crate) struct TranscriptPlan {
    parts: Vec<TranscriptPart>,
    work_logs: BTreeMap<WorkLogKey, WorkLogPresentation>,
    work_items: HashMap<(usize, usize), WorkPresentation>,
    default_rows: [std::sync::OnceLock<Arc<Vec<TranscriptRow>>>; 3],
    active_work_logs: BTreeSet<WorkLogKey>,
}

enum TranscriptPart {
    Row(TranscriptRow),
    Work { turn: usize, key: WorkLogKey, range: Range<usize>, entries: Vec<(usize, WorkLogKey)> },
}

impl TranscriptPlan {
    pub(super) fn prepare(session: &Session, stubs: Option<&BTreeMap<usize, event_replay::TurnStub>>) -> Self {
        let _span = hisyocode_core::dlog::slow("transcript.rows.prepare");
        let mut parts = Vec::new();
        let mut work_logs = BTreeMap::new();
        let mut work_items = HashMap::new();
        let mut active_work_logs = BTreeSet::new();
        transcript_parts(session, stubs, |part| {
            if let TranscriptPart::Work { key, turn, range, entries } = &part {
                let turn_data = &session.turns[*turn];
                work_logs.insert(*key, WorkLogPresentation::from_turn(turn_data, range.clone(), entries.iter().map(|&(item, _)| item)));
                work_items.extend(entries.iter().map(|&(item, _)| ((*turn, item), WorkPresentation::new(turn_data, item, session.cwd.as_deref()))));
                if turn_data.status.is_active() {
                    active_work_logs.insert(*key);
                }
            }
            parts.push(part);
        });
        let plan = Self { parts, work_logs, work_items, default_rows: Default::default(), active_work_logs };
        plan.default_rows[TranscriptDetail::Replies as usize].get_or_init(||
            Arc::new(windowed_rows(session, TranscriptDetail::Replies, None, None, stubs, Some(&plan)))
        );
        plan
    }

    /// Parse the messages of these rows and resolve their attachments, reusing unchanged ones.
    pub(super) fn prepare_rows(&self, session: &Session, previous: Option<&PreparedRows>) -> PreparedRows {
        let mut rows = PreparedRows::default();
        let context = AttachmentContext::of(session, true);
        for part in &self.parts {
            match part {
                TranscriptPart::Row(TranscriptRow::JoinedAssistant { turn, first, last }) => {
                    let turn = &session.turns[*turn];
                    rows.message(previous, (turn.index, *first), &joined_assistant_text(turn, *first, *last), false);
                }
                TranscriptPart::Row(TranscriptRow::Item(turn, item)) => {
                    let turn = &session.turns[*turn];
                    let key = (turn.index, *item);
                    match &turn.items[*item] {
                        TurnItem::AssistantMessage { text } => { rows.message(previous, key, text, false); }
                        TurnItem::UserMessage { text } => {
                            let text = rows.message(previous, key, text, session.agent == AgentKind::Claude);
                            rows.attachments(previous, key, context.clone(), adjacent_attachments(turn, *item), Some(text));
                        }
                        _ => {}
                    }
                }
                TranscriptPart::Row(TranscriptRow::Attachments { turn, range }) => {
                    let turn = &session.turns[*turn];
                    rows.attachments(previous, (turn.index, range.start), context.clone(), attachment_paths(turn, range.clone()), None);
                }
                _ => {}
            }
        }
        rows
    }

    /// Read the size of every image in these rows, so each one reserves its final height.
    pub(super) fn measure_images(&self, session: &Session, rows: &PreparedRows, previous: Option<&ImageSizes>) -> ImageSizes {
        let mut sizes = ImageSizes::new(session, previous);
        for part in &self.parts {
            match part {
                TranscriptPart::Row(TranscriptRow::Item(turn, item)) => {
                    let turn = &session.turns[*turn];
                    if let TurnItem::OutputImages { images, .. } = &turn.items[*item] {
                        sizes.measure(&format!("output-{}-{item}", turn.index), images);
                    }
                }
                TranscriptPart::Work { key, turn, range, .. } =>
                    sizes.measure(&work_images_id(*key), &tool_images(&session.turns[*turn], range.clone())),
                _ => {}
            }
        }
        for (key, message) in rows.messages() {
            crate::transcript_view::image_groups(&message.document.blocks, key, &mut 0, &mut |id, images| sizes.measure(id, images));
        }
        sizes
    }

    pub(super) fn default_rows(&self, session: &Session, mode: TranscriptDetail, hit: Option<(u32, usize)>, logs: Option<&WorkLogs>) -> Option<Arc<Vec<TranscriptRow>>> {
        (hit.is_none() && logs.is_none_or(|logs| {
            logs.choices.is_empty() && logs.auto_open.is_subset(&self.active_work_logs)
        })).then(|| self.default_rows[mode as usize].get_or_init(||
            Arc::new(windowed_rows(session, mode, None, None, None, Some(self)))
        ).clone())
    }
}

pub(super) fn windowed_rows(
    session: &Session,
    mode: TranscriptDetail,
    find_hit: Option<(u32, usize)>,
    work_logs: Option<&WorkLogs>,
    stubs: Option<&BTreeMap<usize, event_replay::TurnStub>>,
    plan: Option<&TranscriptPlan>,
) -> Vec<TranscriptRow> {
    let mut rows = Vec::new();
    let mut append = |part: &TranscriptPart| match part {
        TranscriptPart::Row(row) => rows.push(row.clone()),
        TranscriptPart::Work { turn, key, range, entries } => {
            let turn_data = &session.turns[*turn];
            let thinking = mode == TranscriptDetail::Thinking;
            let reasoning = |item: usize| matches!(turn_data.items[item], TurnItem::Reasoning { .. });
            let auto_open = turn_data.status.is_active()
                || work_logs.is_some_and(|logs| logs.auto_open.contains(key));
            let state = work_logs.and_then(|logs| logs.choices.get(key)).copied().unwrap_or_default();
            let hit = find_hit.is_some_and(|(t, i)| {
                t == turn_data.index && entries.binary_search_by_key(&i, |&(item, _)| item).is_ok()
                    && !(thinking && reasoning(i))
            });
            let open = hit || state.open.unwrap_or(mode == TranscriptDetail::Tools || (auto_open && !thinking));
            let hidden = if open && auto_open && !hit && mode == TranscriptDetail::Replies && !state.show_all {
                entries.len().saturating_sub(RECENT_WORK_ENTRIES)
            } else { 0 };
            let mut has_header = false;
            for (position, &(item, item_key)) in entries.iter().enumerate() {
                if thinking && reasoning(item) {
                    rows.push(TranscriptRow::WorkItem(*turn, item, item_key));
                    continue;
                }
                if !has_header {
                    rows.push(TranscriptRow::WorkLog { key: *key, turn: *turn, range: range.clone(), open });
                    if hidden > 0 {
                        rows.push(TranscriptRow::WorkMore { key: *key, turn: *turn, hidden });
                    }
                    has_header = true;
                }
                if !open && !thinking {
                    break;
                }
                if open && position >= hidden {
                    rows.push(TranscriptRow::WorkItem(*turn, item, item_key));
                }
            }
            if session.turns[*turn].items[range.clone()].iter().any(is_tool_image) {
                rows.push(TranscriptRow::WorkImages { key: *key, turn: *turn, range: range.clone() });
            }
        }
    };
    if let Some(plan) = plan {
        plan.parts.iter().for_each(append);
    } else {
        transcript_parts(session, stubs, |part| append(&part));
    }
    rows
}

fn transcript_parts(
    session: &Session,
    stubs: Option<&BTreeMap<usize, event_replay::TurnStub>>,
    mut append: impl FnMut(TranscriptPart),
) {
    for (turn_index, turn) in session.turns.iter().enumerate() {
        if let Some(stub) = stubs.and_then(|stubs| stubs.get(&turn_index)) {
            if stub.items > stub.hook_count {
                append(TranscriptPart::Row(TranscriptRow::History(turn_index)));
            }
            continue;
        }
        turn_parts(turn_index, turn).for_each(&mut append);
    }
}

fn turn_parts(turn_index: usize, turn: &Turn) -> impl Iterator<Item = TranscriptPart> + '_ {
    let mut work = work_item_keys(turn).peekable();
    timeline_segments(&turn.items).map(move |segment| match segment {
        TimelineSegment::Item(index) => TranscriptPart::Row(TranscriptRow::Item(turn_index, index)),
        TimelineSegment::JoinedAssistant { first, last } =>
            TranscriptPart::Row(TranscriptRow::JoinedAssistant { turn: turn_index, first, last }),
        TimelineSegment::Attachments(range) =>
            TranscriptPart::Row(TranscriptRow::Attachments { turn: turn_index, range }),
        TimelineSegment::Work(range) => {
            let (first, key) = work.by_ref().find(|&(item, _)| item == range.start).unwrap();
            let entries = std::iter::once((first, key))
                .chain(std::iter::from_fn(|| work.next_if(|&(item, _)| item < range.end)))
                .filter(|&(item, _)| shows_in_detail(&turn.items[item]))
                .collect();
            TranscriptPart::Work { key, turn: turn_index, range, entries }
        }
    })
}

pub(super) fn first_assistant_message(turn: &Turn, index: usize) -> bool {
    matches!(turn.items[index], TurnItem::AssistantMessage { .. })
        && !turn.items[..index].iter().any(|item| matches!(item, TurnItem::AssistantMessage { .. }))
}

pub(crate) fn render_rows(
    session: &Session,
    lang: hisyocode_core::ui_prefs::UiLanguage,
    rows: &[TranscriptRow],
    local: bool,
    mode: TranscriptDetail,
    find_hit: Option<(u32, usize)>,
    find_query: Option<&str>,
    expanded: &BTreeSet<(u32, usize)>,
    expanded_reasoning: &BTreeSet<(u32, usize, bool)>,
    markdown_cache: &std::cell::RefCell<crate::transcript_cache::MarkdownCache>,
    pending: &[crate::root::PendingPrompt],
    live_durations: Option<&LiveDurations>,
    plan: Option<&TranscriptPlan>,
    entrances: Option<(&BTreeMap<TranscriptAppearance, std::time::Instant>, bool)>,
    find_scroll: Option<gpui::ScrollHandle>,
    auto_resume: Option<(&AutoResume, u64)>,
    turn_attributions: Option<&[hisyocode_core::provider_switch::TurnAttribution]>,
    message_focus: Option<&TranscriptRow>,
    message_scroll: Option<gpui::ScrollHandle>,
    approval_review_thread: Option<&str>,
    previews: &crate::root::conversation_preview_view::Surface<'_>,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    let theme = crate::theme::Theme::current();
    let mono = crate::theme::conversation_code_font(cx).unwrap_or_else(|| markdown_cache.borrow().monospace(cx));
    let copied = markdown_cache.borrow().copied_code.as_ref().map(|(region, id, _)| (region.clone(), *id));
    let markdown = crate::transcript_view::MarkdownView::new(session, theme, find_query, mono, local, copied, cx);
    markdown_cache.borrow_mut().begin(ThreadKey::of(session));
    let mut body = div().debug_selector(|| "transcript-rows".into()).flex().flex_col().flex_shrink_0().w_full().min_w_0();
    if let Some(font) = crate::theme::conversation_body_font(cx) {
        body = body.font_family(font);
    }
    for (position, row) in rows.iter().enumerate() {
        let content = match row {
            TranscriptRow::Item(turn_index, first) | TranscriptRow::JoinedAssistant { turn: turn_index, first, .. } => {
                let turn = &session.turns[*turn_index];
                // The last fragment owns completion metadata. The first identifies the
                // visual row so streaming continuations keep its scroll slot, parsed
                // text, selection, and open preview.
                let joined;
                let (index, item) = match row {
                    TranscriptRow::JoinedAssistant { last, .. } => {
                        joined = TurnItem::AssistantMessage { text: joined_assistant_text(turn, *first, *last) };
                        (*last, &joined)
                    }
                    _ => (*first, &turn.items[*first]),
                };
                let key = (turn.index, *first);
                let (document, attachments) = match item {
                    TurnItem::AssistantMessage { text } => (
                        markdown_cache.borrow_mut().document(key, text, false), None,
                    ),
                    TurnItem::UserMessage { text } => {
                        let mut cache = markdown_cache.borrow_mut();
                        let document = cache.document(key, text, session.agent == AgentKind::Claude);
                        let attachments = cache.attachments(
                            key, AttachmentContext::of(session, local), adjacent_attachments(turn, *first),
                            true,
                        );
                        (document, attachments)
                    }
                    _ => (None, None),
                };
                let attribution = turn_attributions.and_then(|attributions| attributions.get(*turn_index))
                    .filter(|_| first_assistant_message(turn, *first));
                let container = div().when_some(attribution, |row, attribution| row.child(
                    crate::root::provider_switch_ui::provider_badge(&attribution.provider, attribution.model.as_deref(), theme)
                        .debug_selector(|| "turn-provider-badge".into()),
                ));
                append_turn_item(container, turn.index, index, key, item, attachments.as_deref().unwrap_or_default(),
                    theme, find_hit.is_some_and(|hit| row.matches(session, hit)), find_query, expanded, interrupted_message_index(turn) == Some(index),
                    session, &markdown, document.as_deref(), false, tool_view::compaction_running(session.compacting_since, turn, index),
                    auto_resume.filter(|_| *turn_index + 1 == session.turns.len()), lang, approval_review_thread, previews, cx)
            }
            TranscriptRow::Pending(id) => {
                let prompt = pending.iter().find(|prompt| prompt.id == *id).expect("pending transcript row");
                let TurnItem::UserMessage { text } = &prompt.item else { unreachable!("pending prompt item") };
                let key = (u32::MAX, *id);
                let mut cache = markdown_cache.borrow_mut();
                let document = cache.document(key, text, false);
                let attachments = cache.attachments(key, AttachmentContext::of(session, local), prompt.images.clone(), false)
                    .unwrap_or_else(|| prompt.images.iter().map(|path| {
                        PreparedAttachment::from_path(path, local.then(|| path.clone()))
                    }).collect());
                div().debug_selector(|| "pending-user-message".into())
                    .child(append_turn_item(
                        div(), u32::MAX, *id, key, &prompt.item, &attachments, theme, false, None,
                        expanded, false, session, &markdown, document.as_deref(), true, false, None, lang, None, previews, cx,
                    ))
                    .when(prompt.receipt_unconfirmed, |row| row.child(
                        div().debug_selector(|| "unconfirmed-user-message".into())
                            .w_full().text_right()
                            .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                            .child(hisyocode_core::i18n::ui_label(lang, "受け取りを確認できません")),
                    ))
            }
            TranscriptRow::Attachments { turn, range } => {
                let turn_obj = &session.turns[*turn];
                let paths = attachment_paths(turn_obj, range.clone());
                let attachments = markdown_cache.borrow_mut().attachments(
                    (turn_obj.index, range.start), AttachmentContext::of(session, local), paths, false,
                );
                let attachments = attachments.as_deref().unwrap_or_default();
                div().child(message_bubble(
                    true,
                    attachments.len() <= 1,
                    format!("transcript-message-{}-{}", turn_obj.index, range.start),
                    message_footer(None, None, turn_obj.index, range.start, false, false, None, theme, cx),
                    render_attachments(turn_obj.index, range.start, attachments, theme, cx),
                    theme,
                    false,
                ))
            }
            TranscriptRow::WorkLog { key, turn, range, open } => {
                let on_demand;
                let presentation = if let Some(header) = plan.and_then(|plan| plan.work_logs.get(key)) {
                    header
                } else {
                    let turn = &session.turns[*turn];
                    let entries = range.clone().filter(|&index| shows_in_detail(&turn.items[index]));
                    on_demand = WorkLogPresentation::from_turn(turn, range.clone(), entries);
                    &on_demand
                };
                div().child(work_log_header(*key, presentation, mode == TranscriptDetail::Thinking, *open, theme, live_durations, cx))
            }
            TranscriptRow::WorkImages { key, turn, range } => {
                markdown.images(&tool_images(&session.turns[*turn], range.clone()), &work_images_id(*key))
            }
            TranscriptRow::WorkMore { key, hidden, .. } => {
                let key = *key;
                div().pl(crate::theme::SP_4).child(disclosure(
                    format!("work-log-more-{}", key.element_id()), false, None,
                    format!("さらに {hidden} 件"), String::new(), theme.fg[1], theme, cx,
                    move |root| root.show_all_work_log_entries(key),
                ))
            }
            TranscriptRow::History(_) => unreachable!("history placeholders are rendered by the virtual list"),
            TranscriptRow::WorkItem(turn_index, index, _) => {
                let turn = &session.turns[*turn_index];
                let on_demand;
                let presentation = if let Some(presentation) = plan.and_then(|plan| plan.work_items.get(&(*turn_index, *index))) {
                    presentation
                } else {
                    on_demand = WorkPresentation::new(turn, *index, session.cwd.as_deref());
                    &on_demand
                };
                let index = *index;
                let key = (turn.index, index);
                let hit = find_hit == Some(key);
                div().pl(crate::theme::SP_4).child(match presentation {
                    WorkPresentation::Reasoning { closed_title } => reasoning_block(turn, index, closed_title, hit,
                        find_query, mode != TranscriptDetail::Replies, expanded_reasoning, theme, cx),
                    WorkPresentation::Tool(tool) => {
                        let open = hit || ((mode == TranscriptDetail::Tools) ^ expanded.contains(&key));
                        tool_row(turn, index, tool, (open, hit), find_query, theme, cx)
                    }
                })
            }
        };
        let scroll = find_scroll.as_ref().filter(|_| find_hit.is_some_and(|hit| row.matches(session, hit)));
        let focused = message_focus == Some(row);
        let content = content.w_full().min_w_0()
            .when(focused, |content| {
                content.relative().child(div().absolute().inset_0()
                    .debug_selector(|| "transcript-message-focus".into())
                    .rounded(crate::theme::R_SM).border_1().border_color(rgb(theme.ring)))
            })
            .when_some(message_scroll.clone().filter(|_| focused), |content, scroll| {
                let view = cx.entity_id();
                content.relative().child(gpui::canvas(|_, _, _| (), move |bounds, (), _, cx| {
                    let viewport = scroll.bounds();
                    let offset = scroll.offset();
                    let dy = if bounds.top() < viewport.top() || bounds.size.height > viewport.size.height {
                        viewport.top() - bounds.top()
                    } else {
                        (viewport.bottom() - bounds.bottom()).min(px(0.))
                    };
                    if dy != px(0.) {
                        scroll.set_offset(gpui::point(offset.x,
                            (offset.y + dy).clamp(-scroll.max_offset().height, px(0.))));
                        cx.defer(move |cx| cx.notify(view));
                    }
                }).absolute().inset_0())
            })
            .when_some(scroll.cloned(), |content, scroll| {
                let view = cx.entity_id();
                content.relative().child(gpui::canvas(|_, _, _| (), move |bounds, (), _, cx| {
                    let offset = scroll.offset();
                    let y = (scroll.bounds().top() - bounds.top() + offset.y)
                        .clamp(-scroll.max_offset().height, px(0.));
                    if y != offset.y {
                        scroll.set_offset(gpui::point(offset.x, y));
                        cx.defer(move |cx| cx.notify(view));
                    }
                }).absolute().inset_0())
            });
        if let Some((started, virtualized)) = entrances.and_then(|(entrances, virtualized)|
            entrances.get(&row.appearance_key()?).map(|started| (*started, virtualized)))
        {
            let shift = if virtualized { px(0.) } else { crate::theme::MOTION_SHIFT };
            body = body.child(div().when(position > 0, |outer| outer.pt(row.gap_before(rows.get(position - 1))))
                .child(crate::ui::timed_appearance(content, started, crate::theme::MOTION_BASE, shift)));
        } else {
            body = body.child(div().when(position > 0, |outer| outer.pt(row.gap_before(rows.get(position - 1))))
                .child(content));
        }
    }
    crate::transcript_cache::MarkdownCache::finish(markdown_cache, cx);
    body
}

pub(super) fn interrupted_message_index(turn: &hisyocode_core::session::Turn) -> Option<usize> {
    if turn.status != TurnStatus::Interrupted {
        return None;
    }
    turn.items.iter().rposition(|item| matches!(item,
        TurnItem::UserMessage { .. } | TurnItem::AssistantMessage { .. }))
}

pub(super) fn usage_limit_completed_at(session: &Session) -> Option<u64> {
    let turn = session.turns.last()?;
    (turn.status == TurnStatus::Failed(ErrorClass::UsageLimit)).then_some(turn.completed_at).flatten()
}

fn usage_reset_time(reset_at_ms: u64, now_ms: u64) -> String {
    use hisyocode_core::sys::{local_clock, local_date};

    let clock = local_clock(reset_at_ms);
    let clock = &clock[..5];
    let clock = clock.strip_prefix('0').unwrap_or(clock);
    let date = local_date(reset_at_ms);
    if date == local_date(now_ms) {
        clock.to_owned()
    } else {
        let month = date[5..7].trim_start_matches('0');
        let day = date[8..10].trim_start_matches('0');
        format!("{month}/{day} {clock}")
    }
}

#[derive(Clone, Copy)]
enum UsageLimitMessageKind { Retry, AutoResume, Cancelled }

fn usage_limit_message(reset_at_ms: u64, now_ms: u64, lang: hisyocode_core::ui_prefs::UiLanguage,
    kind: UsageLimitMessageKind) -> String {
    let reset = usage_reset_time(reset_at_ms, now_ms);
    if lang == hisyocode_core::ui_prefs::UiLanguage::En {
        let until = hisyocode_core::session::remaining_time_en(reset_at_ms, now_ms);
        return match kind {
            UsageLimitMessageKind::Retry => format!("Usage limit reached. Will try again at {reset} ({until})"),
            UsageLimitMessageKind::AutoResume => format!("Usage limit reached. Will resume automatically at {reset} ({until})"),
            UsageLimitMessageKind::Cancelled => format!("Usage limit reached. Resets at {reset} ({until})"),
        };
    }
    let until = hisyocode_core::session::remaining_time(reset_at_ms, now_ms);
    match kind {
        UsageLimitMessageKind::Retry => format!("利用上限に達しました。{reset}（{until}）に再開を試します"),
        UsageLimitMessageKind::AutoResume => format!("利用上限に達しました。{reset}（{until}）に自動で再開します"),
        UsageLimitMessageKind::Cancelled => format!("利用上限に達しました。{reset}（{until}）にリセットされます"),
    }
}

fn append_turn_item<E: ParentElement>(
    body: E,
    turn: u32,
    item_index: usize,
    row: (u32, usize),
    item: &TurnItem,
    attachments: &[PreparedAttachment],
    theme: crate::theme::Theme,
    hit: bool,
    find_query: Option<&str>,
    expanded: &BTreeSet<(u32, usize)>,
    interrupted: bool,
    session: &Session,
    markdown: &crate::transcript_view::MarkdownView<'_>,
    message: Option<&crate::transcript_cache::Message>,
    pending: bool,
    compacting: bool,
    auto_resume: Option<(&AutoResume, u64)>,
    lang: hisyocode_core::ui_prefs::UiLanguage,
    approval_review_thread: Option<&str>,
    previews: &crate::root::conversation_preview_view::Surface<'_>,
    cx: &mut Context<crate::root::RootView>,
) -> E {
    match item {
        TurnItem::UserMessage { text } | TurnItem::AssistantMessage { text } => {
            let mine = matches!(item, TurnItem::UserMessage { .. });
            let key = (turn, item_index);
            if let Some((summary, decoded)) = message.and_then(|model| model.system_note.as_ref()) {
                let expanded = hit || expanded.contains(&key);
                return body.child(div().w_full().min_w_0()
                    .child(disclosure(format!("system-note-{turn}-{item_index}"), expanded, None, summary.clone(),
                        String::new(), theme.fg[2], theme, cx, move |root| root.toggle_tool(turn, item_index)))
                    .when(expanded, |note| note.child(div().pl_4().text_color(rgb(theme.fg[1]))
                        .child(stacked_text(decoded, theme, find_query)))));
            }
            if mine && !pending && text.trim().is_empty() && attachments.is_empty() {
                return body;
            }
            let preview = message.is_none().then(|| crate::transcript_cache::plain_preview(text)).flatten();
            let message = message.or(preview.as_ref());
            let short = attachments.len() <= 1 && (message.is_some_and(|message| message.short)
                || (mine && text.trim().is_empty()));
            // 会話を巻き戻す公式の手順があるプロバイダーだけ「ここから編集」を出す。
            let editable = mine && !pending && !session.id.0.starts_with('@')
                && hisyocode_core::rollback::official_method(runtime_name(&session.agent)).is_some();
            let source = message.filter(|m| m.source.as_ref() == text)
                .map_or_else(|| Arc::<str>::from(text.as_str()), |m| m.source.clone());
            let plain = message.map_or_else(|| source.clone(), |m| m.document.plain.clone());
            let selection = markdown.selection(row, plain, source, cx);
            let rendered = message.map_or_else(div, |m| markdown.render(&m.document, row, short, &selection, cx));
            let rendered = rendered.when_some(message.filter(|m| !mine && !m.previews.is_empty()), |body, m| {
                div().w_full().min_w_0().flex().flex_col().gap(crate::theme::SP_2)
                    .child(previews.cards(row, &m.previews, lang, theme, cx))
                    .child(body)
            });
            let content = if attachments.is_empty() {
                rendered
            } else {
                let thumbs = render_attachments(turn, item_index, attachments, theme, cx);
                if text.trim().is_empty() {
                    thumbs
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .gap(crate::theme::SP_2)
                        .min_w_0()
                        .child(thumbs)
                        .child(rendered)
                }
            };
            let bubble = message_bubble(
                mine,
                short,
                format!("transcript-message-{turn}-{item_index}"),
                message_footer(Some(Arc::<str>::from(text.as_str())), message.map(|m| m.source.clone()), turn, item_index, editable, interrupted,
                    (!pending).then(|| message_meta(session, turn, item_index, mine)).flatten(), theme, cx),
                mark_hit(content, hit, theme),
                theme,
                pending,
            );
            body.child(selection.with_context_menu(bubble, None))
        }
        TurnItem::ApprovalReview(review) => {
            use hisyocode_core::i18n::ui_label;
            let heading = ui_label(lang, review.decision.label());
            let open = expanded.contains(&(turn, item_index));
            let button = |id, label, variant| crate::ui::compact_button(
                SharedString::from(format!("{id}-{turn}-{item_index}")), ui_label(lang, label), variant, false, true, theme,
            );
            let toggle = move |root: &mut crate::root::RootView, _: &ClickEvent, _: &mut Window, cx: &mut Context<crate::root::RootView>| {
                root.toggle_tool(turn, item_index);
                cx.notify();
            };
            let eligible = review.can_retry() && approval_review_thread == Some(review.thread_id.as_str());
            let detail = div().flex().flex_col().gap(crate::theme::SP_2)
                .child(stacked_text(&review.action_text(), theme, find_query).debug_selector(|| "approval-review-action".into()))
                .when_some(review.reason.as_deref(), |row, reason| row.child(
                    stacked_text(reason, theme, find_query).debug_selector(|| "approval-review-reason".into())));
            let content = if eligible && open {
                let review = review.clone();
                crate::ui::popover_surface(theme).flex().flex_col().gap(crate::theme::SP_2).p_3()
                    .debug_selector(|| "approval-review-confirmation".into())
                    .child(detail)
                    .child(ui_label(lang, "この操作を確認したことを Codex に伝え、同じ会話で再試行を頼みます。"))
                    .child(div().flex().gap(crate::theme::SP_2)
                        .child(button("cancel-review", "キャンセル", crate::ui::ButtonVariant::Ghost).on_click(cx.listener(toggle)))
                        .child(button("retry-review", "再審査を頼む", crate::ui::ButtonVariant::Primary)
                            .debug_selector(|| "approval-review-retry".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.toggle_tool(turn, item_index);
                                root.last_error = root.retry_approval_review(review.clone()).err();
                                cx.notify();
                            }))))
            } else {
                detail.when(eligible, |row| row.child(
                    button("review-denial", "確認して再審査", crate::ui::ButtonVariant::Ghost)
                        .debug_selector(|| "approval-review-open".into())
                        .on_click(cx.listener(toggle))))
            };
            body.child(div().w_full().min_w_0().flex().flex_col().gap(crate::theme::SP_2)
                .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                .debug_selector(|| "approval-review".into())
                .child(div().debug_selector(|| "approval-review-result".into()).child(heading))
                .child(content))
        }
        TurnItem::Notice { text } if text == "送信前に圧縮" => {
            if compacting {
                body
            } else {
                body.child(div().w_full().min_w(px(0.))
                    .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                    .debug_selector(|| "cache-compaction-done".into())
                    .child("圧縮しました"))
            }
        }
        TurnItem::Error { class, message } => {
            let key = (turn, item_index);
            let open = hit || expanded.contains(&key);
            let auto_resume = auto_resume.filter(|_| *class == ErrorClass::UsageLimit);
            let title: SharedString = match (class, auto_resume) {
                (ErrorClass::UsageLimit, Some((entry, _))) if entry.estimated && entry.cancelled =>
                    "利用上限に達しました。リセットされたら送り直してください".into(),
                (ErrorClass::UsageLimit, Some((entry, now_ms))) if entry.estimated => {
                    let resume_at_ms = entry.resume_at_ms();
                    usage_limit_message(resume_at_ms, now_ms, lang, UsageLimitMessageKind::Retry).into()
                }
                (ErrorClass::UsageLimit, Some((entry, now_ms))) => {
                    usage_limit_message(entry.reset_at_ms, now_ms, lang,
                        if entry.cancelled { UsageLimitMessageKind::Cancelled } else { UsageLimitMessageKind::AutoResume }).into()
                }
                (ErrorClass::UsageLimit, None) => "利用上限に達しました。リセットされたら送り直してください".into(),
                (ErrorClass::Transport, _) => "接続が切れました。接続先を確認してください".into(),
                (ErrorClass::Permission, _) => "操作を許可できません。権限を確認してください".into(),
                _ => "応答が止まりました。詳細を確認して再試行してください".into(),
            };
            let title = hisyocode_core::i18n::format_error(lang, &title);
            let banner = crate::ui::error_banner_shell(theme)
                .id(("transcript-error", item_index))
                .debug_selector(|| "transcript-error".into())
                .child(div().flex_1().min_w_0().child(title))
                .when_some(auto_resume.filter(|(entry, _)| !entry.cancelled), |banner, (entry, _)| {
                    let thread = ThreadKey::of(session);
                    let completed_at_ms = entry.completed_at_ms;
                    banner.child(crate::ui::compact_button(("cancel-auto-resume", item_index), hisyocode_core::i18n::ui_label(lang, "自動再開を止める"),
                        crate::ui::ButtonVariant::Ghost, false, true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            if root.cancel_auto_resume(&thread, completed_at_ms) {
                                cx.notify();
                            }
                        })))
                })
                .when(!message.is_empty(), |banner| banner.child(
                    crate::ui::compact_button(("transcript-error-details", item_index), hisyocode_core::i18n::ui_label(lang, "詳細"),
                        crate::ui::ButtonVariant::Ghost, open, true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.toggle_tool(turn, item_index);
                            cx.notify();
                        }))));
            body.child(div().when(hit, |row| row.debug_selector(|| "error-search-hit".into()))
                .child(banner)
                .when(open && !message.is_empty(), |row| row.child(
                    crate::ui::error_banner_details(message.clone(), theme))))
        }
        TurnItem::OutputPreviews { previews: tool } => body.child(previews.cards((turn, item_index), tool, lang, theme, cx)),
        TurnItem::OutputImages { images, .. } => body.child(markdown.images(images, &format!("output-{turn}-{item_index}"))),
        other => match item_text(other) {
            Some(text) => body.child(mark_hit(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(stacked_text(&text, theme, find_query)),
                hit,
                theme,
            )),
            None => body,
        },
    }
}

/// 横幅に余裕があれば一行で収まる短い発言。
pub(crate) fn is_short_message(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty()
        && text.len() <= 160
        && !text.contains('\n')
        && !text.contains('$')
        && !text.contains('`')
        && !text.starts_with('#')
        && !text.starts_with("- ")
        && text.chars().count() <= 40
}

/// 自分の発言は右寄せの吹き出し、相手の発言は左寄せの本文。
fn message_bubble(
    mine: bool,
    short: bool,
    group: String,
    footer: gpui::Div,
    content: gpui::Div,
    theme: crate::theme::Theme,
    pending: bool,
) -> gpui::Div {
    let bubble = div()
        .flex()
        .flex_col()
        .gap(crate::theme::SP_1)
        .max_w(gpui::relative(if mine { 0.8 } else { 1. }))
        .min_w(px(0.))
        // 長い発言は幅を決めてから折り返す（縮む箱のままだと高さを狭い幅で測ってしまう）。
        .when(!short || !mine, |bubble| bubble.w(gpui::relative(if mine { 0.8 } else { 1. })))
        .px(crate::theme::SP_3)
        .py(crate::theme::SP_2)
        .rounded(crate::theme::R_LG)
        .text_size(crate::theme::TEXT_BASE)
        .line_height(gpui::relative(1.6))
        .child(content);
    // 相手の発言は囲まずに本文として置く（カードを重ねない）。自分の発言だけ控えめな面に載せる。
    let bubble = if mine {
        bubble
            .px(crate::theme::SP_4)
            .py(crate::theme::SP_2_5)
            .bg(rgb(if pending { theme.bg[1] } else { theme.card }))
            .border_1()
            .border_color(rgb(theme.line))
            .debug_selector(|| "user-message-bubble".into())
    } else {
        bubble.px(px(0.)).py_0().debug_selector(|| "assistant-message".into())
    };
    // 操作は吹き出しの下に確保した行へ出す（吹き出しの中に重ねると最後の行を隠す）。
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w(px(0.))
        .group(group)
        .child(div()
            .flex()
            .w_full()
            .min_w(px(0.))
            .when(mine, |row| row.justify_end())
            .child(bubble))
        .child(footer)
}

#[derive(Debug, PartialEq, Eq)]
enum TimelineSegment {
    Item(usize),
    JoinedAssistant { first: usize, last: usize },
    Attachments(Range<usize>),
    Work(Range<usize>),
}

fn is_tool_image(item: &TurnItem) -> bool {
    matches!(item, TurnItem::OutputImages { tool: true, .. })
}

fn tool_images(turn: &Turn, range: Range<usize>) -> Vec<ConversationImage> {
    turn.items[range].iter().flat_map(|item| match item {
        TurnItem::OutputImages { images, tool: true } => images.as_slice(),
        _ => &[],
    }).cloned().collect()
}

fn work_images_id(key: WorkLogKey) -> String {
    format!("work-{}", key.element_id())
}

fn is_work(item: &TurnItem) -> bool {
    tool_view::is_tool(item) || matches!(item, TurnItem::Reasoning { .. }) || is_tool_image(item)
}

fn is_attachment(item: &TurnItem) -> bool {
    matches!(item, TurnItem::Attachment { .. })
}

pub(super) fn joined_assistant_text(turn: &Turn, first: usize, last: usize) -> String {
    turn.items[first..=last].iter().filter_map(|item| match item {
        TurnItem::AssistantMessage { text } => Some(text.as_str()),
        _ => None,
    }).collect()
}

// Require a literal run of blank reasoning items between two reply fragments.
// Other hidden items still end the run, as do visible reasoning and tools.
fn last_joined_assistant(items: &[TurnItem], first: usize) -> usize {
    let mut last = first;
    loop {
        let mut next = last + 1;
        while matches!(items.get(next), Some(TurnItem::Reasoning { text }) if text.trim().is_empty()) {
            next += 1;
        }
        if next == last + 1 || !matches!(items.get(next), Some(TurnItem::AssistantMessage { .. })) {
            return last;
        }
        last = next;
    }
}

// A tool can arrive between streamed fragments of one Japanese sentence.
fn tool_continuation(items: &[TurnItem], previous: usize) -> Option<(usize, Range<usize>)> {
    let TurnItem::AssistantMessage { text } = &items[previous] else { return None };
    let end = text.chars().next_back()?;
    if !matches!(end, '\u{3041}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}') {
        return None;
    }
    let mut work_first = None;
    let mut work_last = 0;
    let mut has_tool = false;
    for (i, item) in items.iter().enumerate().skip(previous + 1) {
        if is_work(item) && !is_tool_image(item)
            && !matches!(item, TurnItem::Reasoning { text } if !text.trim().is_empty())
        {
            work_first.get_or_insert(i);
            work_last = i;
            has_tool |= tool_view::is_tool(item);
        } else if let TurnItem::AssistantMessage { text } = item {
            return (has_tool && text.starts_with(|c: char| matches!(c, '\u{3041}'..='\u{3096}')))
                .then(|| (i, work_first.unwrap()..work_last + 1));
        } else if is_work(item) || shows_in_detail(item) || is_attachment(item) {
            return None;
        }
    }
    None
}

fn timeline_segments(all_items: &[TurnItem]) -> impl Iterator<Item = TimelineSegment> + '_ {
    let mut items = all_items.iter().enumerate()
        .filter(|(_, item)| is_work(item) || shows_in_detail(item) || is_attachment(item))
        .peekable();
    let mut prev_user = false;
    let mut pending_work = std::collections::VecDeque::new();
    std::iter::from_fn(move || loop {
        if let Some(range) = pending_work.pop_front() {
            return Some(TimelineSegment::Work(range));
        }
        let (first, item) = items.next()?;
        if is_attachment(item) {
            let mut last = first;
            while let Some((index, _)) = items.next_if(|(_, item)| is_attachment(item)) {
                last = index;
            }
            let next_is_user = items
                .peek()
                .is_some_and(|(_, next)| matches!(next, TurnItem::UserMessage { .. }));
            let absorbed = next_is_user || prev_user;
            prev_user = false;
            if absorbed {
                continue;
            }
            return Some(TimelineSegment::Attachments(first..last + 1));
        }
        if !is_work(item) {
            prev_user = matches!(item, TurnItem::UserMessage { .. });
            if matches!(item, TurnItem::AssistantMessage { .. }) {
                let mut last = last_joined_assistant(all_items, first);
                while let Some((next, work)) = tool_continuation(all_items, last) {
                    pending_work.push_back(work);
                    last = last_joined_assistant(all_items, next);
                }
                if last > first {
                    while items.next_if(|&(index, _)| index <= last).is_some() {}
                    return Some(TimelineSegment::JoinedAssistant { first, last });
                }
            }
            return Some(TimelineSegment::Item(first));
        }
        prev_user = false;
        let mut last = first;
        let mut visible = shows_in_detail(item) || is_tool_image(item);
        while let Some((index, item)) = items.next_if(|(_, item)| is_work(item)) {
            last = index;
            visible |= shows_in_detail(item) || is_tool_image(item);
        }
        if visible {
            return Some(TimelineSegment::Work(first..last + 1));
        }
    })
}

fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

/// ユーザー発言の直前・直後の添付と、本文内 `添付画像:` 行を重複なく集める。
pub(crate) fn user_message_attachments(turn: &Turn, item_index: usize) -> Vec<PathBuf> {
    let mut out = adjacent_attachments(turn, item_index);
    if let TurnItem::UserMessage { text } = &turn.items[item_index] {
        append_text_attachments(&mut out, text);
    }
    out
}

fn attachment_paths(turn: &Turn, range: Range<usize>) -> Vec<PathBuf> {
    turn.items[range].iter().filter_map(|item| match item {
        TurnItem::Attachment { path } => Some(path.clone()),
        _ => None,
    }).collect()
}

fn adjacent_attachments(turn: &Turn, item_index: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut before = Vec::new();
    for item in turn.items[..item_index].iter().rev() {
        if let TurnItem::Attachment { path } = item {
            before.push(path.clone());
        } else if is_work(item) || shows_in_detail(item) {
            break;
        }
    }
    for path in before.into_iter().rev() {
        push_unique_path(&mut out, path);
    }
    let mut after = Vec::new();
    let mut followed_by_user = false;
    for item in &turn.items[item_index + 1..] {
        if let TurnItem::Attachment { path } = item {
            after.push(path.clone());
        } else if is_work(item) || shows_in_detail(item) {
            followed_by_user = matches!(item, TurnItem::UserMessage { .. });
            break;
        }
    }
    if !followed_by_user {
        for path in after {
            push_unique_path(&mut out, path);
        }
    }
    out
}

pub(crate) fn append_text_attachments(out: &mut Vec<PathBuf>, text: &str) {
    let mut in_images = false;
    for line in text.lines() {
        if line == "添付画像:" {
            in_images = true;
        } else if in_images {
            let path = Path::new(line);
            in_images = path.has_root() || line.as_bytes().get(1) == Some(&b':');
            if in_images {
                push_unique_path(out, path.to_path_buf());
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AttachmentContext {
    local: bool,
    cwd: Option<PathBuf>,
    location: Option<hisyocode_core::agent::location::Location>,
}

pub(crate) struct PreparedAttachment {
    name: String,
    resolved: Option<PathBuf>,
    is_image: bool,
}

impl PreparedAttachment {
    fn from_path(path: &Path, resolved: Option<PathBuf>) -> Self {
        let name = path.file_name()
            .map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned());
        let is_image = hisyocode_core::file_view::is_image(resolved.as_deref().unwrap_or(path));
        Self { name, resolved, is_image }
    }
}

impl AttachmentContext {
    fn of(session: &Session, local: bool) -> Self {
        Self { local, cwd: session.cwd.clone(), location: session.location.clone() }
    }

    pub(crate) fn prepare(&self, paths: &[PathBuf]) -> Arc<[PreparedAttachment]> {
        let _span = hisyocode_core::dlog::slow("transcript.attachments");
        paths.iter().map(|path| PreparedAttachment::from_path(path, self.resolve(path))).collect()
    }

    fn resolve(&self, path: &Path) -> Option<PathBuf> {
        if !self.local {
            return None;
        }
        if path.is_file() {
            return Some(path.to_path_buf());
        }
        let location = self.location.clone().or_else(|| {
            let (distro, _) = hisyocode_core::agent::location::unc_linux(
                &self.cwd.as_ref()?.to_string_lossy(),
            )?;
            Some(hisyocode_core::agent::location::Location::Wsl { distro })
        }).unwrap_or_default();
        crate::transcript_link::resolve_file(
            &path.to_string_lossy(),
            self.cwd.as_deref(),
            &location,
            hisyocode_core::agent::location::HostOs::current(),
            Some(&hisyocode_core::sys::home_dir()),
            std::env::var("WSL_DISTRO_NAME").ok().as_deref(),
        ).ok().filter(|resolved| resolved.is_file())
    }
}

fn render_attachments(
    turn: u32,
    item_index: usize,
    paths: &[PreparedAttachment],
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    let mut row = div()
        .flex()
        .flex_wrap()
        .gap(crate::theme::SP_2)
        .pt(crate::theme::SP_1)
        .min_w_0();
    for (index, attachment) in paths.iter().enumerate() {
        let PreparedAttachment { name, resolved, is_image } = attachment;
        if *is_image {
            if let Some(file_path) = resolved.clone() {
                let thumb = div()
                    .id(SharedString::from(format!("transcript-attachment-{turn}-{item_index}-{index}")))
                    .debug_selector(|| "transcript-attachment-thumb".into())
                    .flex_shrink_0()
                    .w(px(180.))
                    .h(px(112.))
                    .overflow_hidden()
                    .rounded(crate::theme::R_SM)
                    .border_1()
                    .border_color(rgb(theme.line))
                    .bg(rgb(theme.bg[1]))
                    .cursor_pointer()
                    .hover(move |style| style.border_color(rgb(theme.line_strong)))
                    .tooltip(crate::theme::tooltip(format!("画像を開く · {name}")))
                    .child(crate::transcript_image::attachment_thumbnail(&file_path, cx.weak_entity()).size_full())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.load_file_view(&file_path).err();
                        cx.notify();
                    }));
                row = row.child(thumb);
                continue;
            }
        }
        let kind = if *is_image { "画像" } else { "添付" };
        let mut chip = div()
            .id(SharedString::from(format!("transcript-attachment-{turn}-{item_index}-{index}")))
            .debug_selector(|| "transcript-attachment-chip".into())
            .flex()
            .items_center()
            .gap_1()
            .max_w(px(240.))
            .px(crate::theme::SP_2)
            .py(crate::theme::SP_1)
            .rounded(crate::theme::R_SM)
            .border_1()
            .border_color(rgb(theme.line))
            .bg(rgb(theme.bg[1]))
            .text_size(crate::theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[1]))
            .child(crate::theme::single_line(format!("{kind} · {name}")));
        if let Some(file_path) = resolved.clone() {
            chip = chip
                .cursor_pointer()
                .hover(move |style| style.border_color(rgb(theme.line_strong)))
                .tooltip(crate::theme::tooltip(format!("開く · {name}")))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = root.load_file_view(&file_path).err();
                    cx.notify();
                }));
        }
        row = row.child(chip);
    }
    row
}

#[derive(Clone, Copy, Default)]
pub(crate) struct WorkLogExpansion {
    pub(crate) open: Option<bool>,
    pub(crate) show_all: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum WorkLogTurn {
    Event(u64),
    Imported(u32, Option<hisyocode_core::session::Timestamp>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum WorkItemId {
    Event(u64, usize),
    Imported(u64, usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct WorkLogKey {
    turn: WorkLogTurn,
    start: WorkItemId,
}

impl WorkLogKey {
    fn element_id(self) -> String {
        format!("{:?}-{:?}", self.turn, self.start)
    }

    #[cfg(test)]
    pub(crate) fn at_item(turn: &Turn, index: usize) -> Self {
        work_item_keys(turn).find(|&(item, _)| item == index).unwrap().1
    }
}

fn work_item_keys(turn: &Turn) -> impl Iterator<Item = (usize, WorkLogKey)> + '_ {
    let turn_id = turn.event_ids.turn.map_or(
        WorkLogTurn::Imported(turn.index, turn.started_at),
        WorkLogTurn::Event,
    );
    let mut occurrences = HashMap::<u64, usize>::new();
    turn.items.iter().enumerate().filter(|(_, item)| is_work(item)).map(move |(index, item)| {
        let start = if let Some(&(seq, part)) = turn.event_ids.work_items.get(&index) {
            WorkItemId::Event(seq, part)
        } else {
            // Imported transcripts lack event IDs. Keep output and streaming text out of the key.
            let mut hash = DefaultHasher::new();
            std::mem::discriminant(item).hash(&mut hash);
            match item {
                TurnItem::Command { command, .. } => command.hash(&mut hash),
                TurnItem::FileChange { path, .. } => path.hash(&mut hash),
                TurnItem::OtherTool { name } => name.hash(&mut hash),
                TurnItem::McpCall { server, tool } => (server, tool).hash(&mut hash),
                _ => {}
            }
            let hash = hash.finish();
            let count = occurrences.entry(hash).or_default();
            let id = WorkItemId::Imported(hash, *count);
            *count += 1;
            id
        };
        (index, WorkLogKey { turn: turn_id, start })
    })
}

#[derive(Default)]
pub(crate) struct WorkLogs {
    pub(super) auto_open: BTreeSet<WorkLogKey>,
    pub(crate) choices: BTreeMap<WorkLogKey, WorkLogExpansion>,
}

pub(super) fn unobserved_work_logs(
    session: &Session, plan: Option<&TranscriptPlan>, logs: Option<&WorkLogs>,
) -> Vec<WorkLogKey> {
    let unobserved = |key: &WorkLogKey| logs.is_none_or(|logs| !logs.auto_open.contains(key));
    if let Some(plan) = plan {
        return plan.active_work_logs.iter().copied().filter(unobserved).collect();
    }
    session.turns.iter().enumerate()
        .filter(|(_, turn)| turn.status.is_active())
        .flat_map(|(index, turn)| turn_parts(index, turn))
        .filter_map(|part| match part {
            TranscriptPart::Work { key, .. } if unobserved(&key) => Some(key),
            _ => None,
        })
        .collect()
}

const RECENT_WORK_ENTRIES: usize = 4;

struct WorkLogPresentation {
    title: String,
    tools_title: Option<String>,
    elapsed: String,
    running_since: Option<u64>,
}

impl WorkLogPresentation {
    fn from_turn(turn: &Turn, range: Range<usize>, entries: impl IntoIterator<Item = usize>) -> Self {
        let (mut tools, mut thoughts) = (0, 0);
        for index in entries {
            if tool_view::is_tool(&turn.items[index]) {
                tools += 1;
            } else {
                thoughts += 1;
            }
        }
        let title = tool_view::work_log_label(tools, thoughts);
        let (elapsed, running_since) = match tool_view::work_log_timing(turn, range) {
            tool_view::WorkLogTiming::None => (String::new(), None),
            tool_view::WorkLogTiming::Elapsed(text) => (text, None),
            tool_view::WorkLogTiming::RunningSince(at) => (String::new(), Some(at)),
        };
        let tools_title = (thoughts > 0 && tools > 0).then(|| tool_view::work_log_label(tools, 0));
        Self { title, tools_title, elapsed, running_since }
    }
}

fn work_log_header(
    key: WorkLogKey,
    presentation: &WorkLogPresentation,
    tools_only: bool,
    open: bool,
    theme: crate::theme::Theme,
    live_durations: Option<&LiveDurations>,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Stateful<gpui::Div> {
    let title = if tools_only {
        presentation.tools_title.as_ref().unwrap_or(&presentation.title)
    } else {
        &presentation.title
    };
    disclosure(
        format!("work-log-{}", key.element_id()), open, None, title.clone(),
        presentation.elapsed.clone(), theme.fg[1], theme, cx, move |root| root.toggle_work_log(key, open),
    )
    .when_some(presentation.running_since, |row, start| {
        row.child(div().flex_shrink_0().font_family(crate::theme::font_mono())
            .child(live_duration::label(live_durations, start, live_duration::Format::Clock)))
    })
}


fn reasoning_block_heading(active: bool) -> &'static str {
    if active { "考え中" } else { "思考" }
}

fn reasoning_block(
    turn: &Turn,
    index: usize,
    closed_title: &str,
    hit: bool,
    find_query: Option<&str>,
    expand_all: bool,
    expanded: &BTreeSet<(u32, usize, bool)>,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    let active = turn.status.is_active();
    let key = (turn.index, index, active);
    let open = hit || (expand_all ^ expanded.contains(&key));
    let TurnItem::Reasoning { text } = &turn.items[index] else { unreachable!("reasoning row") };
    let title = if open { reasoning_block_heading(active) } else { closed_title }.to_owned();
    div().w_full().min_w_0()
        .child(disclosure(
            format!("reasoning-{}-{index}", turn.index), open, None, title, String::new(),
            theme.fg[1], theme, cx, move |root| root.toggle_reasoning(key),
        ))
        .when(open, |block| block.child(
            div().id(SharedString::from(format!("reasoning-text-{}-{index}", turn.index)))
                .debug_selector(|| "reasoning-text".into())
                .w_full().min_w_0().pl_4()
                .child(mark_hit(
                    div().w_full().min_w_0()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(stacked_text(text, theme, find_query)),
                    hit, theme,
                )),
        ))
}

pub(crate) fn session_activity(session: &Session) -> Option<tool_view::Activity> {
    let turn = session.turns.last().filter(|turn| turn.status.is_active())?;
    tool_view::current_activity(turn, 0..turn.items.len())
}

pub(crate) fn active_turn_start(session: &Session) -> Option<u64> {
    session.turns.last().filter(|turn| turn.status.is_active())?.started_at
}

pub(crate) fn sleeping_since(session: &Session) -> Option<u64> {
    session.turns.last().and_then(hisyocode_core::tool_view::sleeping_since)
}

pub(crate) fn sidebar_completed_at(session: &Session) -> Option<u64> {
    session.turns.last().and_then(|turn| turn.completed_at).or(session.updated_at)
}

fn tool_icon(item: &TurnItem) -> Option<crate::ui::Icon> {
    use crate::ui::Icon;
    match item {
        TurnItem::Command { .. } => Some(Icon::Terminal),
        TurnItem::FileChange { .. } => Some(Icon::FileDiff),
        TurnItem::McpCall { .. } => Some(Icon::Settings),
        TurnItem::OtherTool { .. } => Some(Icon::Activity),
        _ => None,
    }
}

fn command_status_in_turn(item: &TurnItem, turn_status: &TurnStatus) -> Option<CommandStatus> {
    let TurnItem::Command { exit_code, end, .. } = item else { return None };
    let status = hisyocode_core::tool_view::command_status(*exit_code, *end);
    Some(match status {
        CommandStatus::Running if !turn_status.is_active() => CommandStatus::Unknown,
        status => status,
    })
}

pub(super) fn tool_status_in_turn(turn: &Turn, index: usize) -> Option<CommandStatus> {
    use hisyocode_core::agent::ItemOutcome;
    command_status_in_turn(&turn.items[index], &turn.status).or_else(|| {
        match turn.tool_updates.get(&index)?.outcome? {
            ItemOutcome::Failed => Some(CommandStatus::Failed(None)),
            ItemOutcome::Rejected => Some(CommandStatus::Rejected),
        }
    })
}

enum WorkPresentation {
    Reasoning { closed_title: String },
    Tool(ToolPresentation),
}

impl WorkPresentation {
    fn new(turn: &Turn, index: usize, cwd: Option<&Path>) -> Self {
        if let TurnItem::Reasoning { text } = &turn.items[index] {
            let heading = reasoning_block_heading(turn.status.is_active());
            Self::Reasoning { closed_title: format!("{heading} · {}", tool_view::reasoning_preview(text)) }
        } else {
            Self::Tool(ToolPresentation::new(turn, index, cwd))
        }
    }
}

struct ToolPresentation {
    icon: crate::ui::Icon,
    activity: tool_view::Activity,
    summary: String,
    tone: crate::theme::StatusTone,
}

impl ToolPresentation {
    fn new(turn: &Turn, index: usize, cwd: Option<&Path>) -> Self {
        use crate::theme::StatusTone;
        let item = &turn.items[index];
        let status = tool_status_in_turn(turn, index);
        let icon = tool_icon(item).expect("tool row");
        let activity = tool_view::work_log_activity(turn, index, cwd).expect("tool activity");
        let (label, tone) = match status.as_ref() {
            Some(CommandStatus::Running) => (String::new(), StatusTone::Running),
            Some(CommandStatus::Exited(_) | CommandStatus::Succeeded) => ("成功".into(), StatusTone::Idle),
            Some(CommandStatus::Failed(Some(code))) => (format!("失敗（{code}）"), StatusTone::Error),
            Some(CommandStatus::Failed(None)) => ("失敗".into(), StatusTone::Error),
            Some(CommandStatus::Rejected) => ("拒否".into(), StatusTone::Error),
            Some(CommandStatus::Unknown) | None => (String::new(), StatusTone::Idle),
        };
        let summary = match tool_output(item) {
            Some(text) if label.is_empty() => format!("{} 行", text.lines().count()),
            Some(text) => format!("{label} · {} 行", text.lines().count()),
            None => label,
        };
        Self { icon, activity, summary, tone }
    }
}

fn tool_output(item: &TurnItem) -> Option<&str> {
    match item {
        TurnItem::Command { output, .. } => output.as_deref(),
        _ => None,
    }
}

fn tool_row(
    turn: &Turn,
    index: usize,
    tool: &ToolPresentation,
    (open, hit): (bool, bool),
    find_query: Option<&str>,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    use crate::theme::StatusTone;
    let item = &turn.items[index];
    let turn_index = turn.index;
    let color = match tool.tone {
        StatusTone::Running => theme.info,
        StatusTone::Error => theme.danger,
        _ => theme.fg[1],
    };
    let mut row = div().flex().flex_col().gap(crate::theme::SP_1).w_full().min_w_0()
        .child(disclosure(
            format!("tool-toggle-{turn_index}-{index}"), open, Some(tool.icon), tool.activity.text.clone(),
            tool.summary.clone(), color, theme, cx, move |root| root.toggle_tool(turn_index, index),
        ).when(tool.activity.monospace, |label| label.font_family(crate::theme::font_mono())));
    if open {
        if let Some(arguments) = tool_view::tool_arguments(turn, index) {
            row = row.child(code_block(format!("tool-command-{turn_index}-{index}"), None, &arguments, theme, find_query));
        }
        if let Some(output) = tool_output(item).filter(|output| !output.is_empty()) {
            row = row.child(code_block(format!("tool-output-{turn_index}-{index}"), None, output, theme, find_query));
        }
    }
    mark_hit(row, hit, theme)
}

fn disclosure(
    id: String,
    open: bool,
    icon: Option<crate::ui::Icon>,
    title: String,
    summary: String,
    color: u32,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
    toggle: impl Fn(&mut crate::root::RootView) + Copy + 'static,
) -> gpui::Stateful<gpui::Div> {
    let selector = if id.starts_with("work-log-more-") { "work-log-more" }
        else if id.starts_with("work-log-") { "work-log" }
        else if id.starts_with("reasoning-") { "reasoning-block" }
        else if icon.is_none() { "system-note" } else { "tool-row" };
    div().id(SharedString::from(id))
        .debug_selector(move || selector.into())
        .key_context("tool-disclosure")
        .tab_index(0)
        .cursor_pointer()
        .flex().items_center().gap_2().w_full().min_w_0()
        .px(crate::theme::SP_2_5).py(crate::theme::SP_1).h(crate::theme::CONTROL_SM_H)
        .rounded(crate::theme::R_SM)
        .text_size(crate::theme::TEXT_XS)
        .text_color(rgb(theme.fg[1]))
        .border_1().border_color(gpui::transparent_black())
        .hover(move |style| style.bg(rgb(theme.bg[2])))
        .focus_visible(move |style| style.border_color(rgb(theme.ring)))
        .transition_colors(crate::theme::MOTION_FAST, crate::theme::ease_out,
            |cx| !crate::theme::reduce_motion(cx))
        .child(crate::ui::animated_disclosure_icon(open, px(14.), theme.fg[1]))
        .children(icon.map(|icon| crate::ui::icon(icon, px(14.), theme.fg[1])))
        .child(crate::theme::single_line(title).flex_1())
        .when(!summary.is_empty(), |row| row.child(div().flex_shrink_0().whitespace_nowrap()
            .when(selector == "work-log", |value| value.font_family(crate::theme::font_mono()))
            .text_color(rgb(color)).child(SharedString::from(summary))))
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            toggle(root);
            cx.notify();
        }))
        .on_key_down(cx.listener(move |root, event: &gpui::KeyDownEvent, _, cx| {
            if event.keystroke.key == "enter" && !event.keystroke.modifiers.modified() {
                toggle(root);
                cx.stop_propagation();
                cx.notify();
            }
        }))
}

/// 発言の下に出す時刻と、ターンの使用量。
struct MessageMeta {
    label: String,
    detail: Option<String>,
}

/// ユーザーの発言はターンの開始時刻、ターン最後の返答は完了時刻とトークン・費用を出す。
fn message_meta(session: &Session, turn: u32, item_index: usize, mine: bool) -> Option<MessageMeta> {
    use hisyocode_core::usage::{format_tokens, format_usage_usd};
    let turn = session.turns.iter().find(|candidate| candidate.index == turn)?;
    let last_reply = !mine && turn.items.iter()
        .rposition(|item| matches!(item, TurnItem::AssistantMessage { .. })) == Some(item_index);
    if !mine && !last_reply {
        return None;
    }
    let at = if mine { turn.started_at } else { turn.completed_at };
    let mut parts = Vec::new();
    if let Some(at) = at {
        let day = hisyocode_core::sys::local_date(at);
        let clock = &hisyocode_core::sys::local_clock(at)[..5];
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        parts.push(if day == hisyocode_core::sys::local_date(now) {
            clock.to_owned()
        } else {
            format!("{}/{} {clock}", &day[5..7], &day[8..10])
        });
    }
    let mut detail = None;
    if last_reply {
        if let Some(usage) = turn.usage.as_ref().filter(|usage| usage.input != 0 || usage.output != 0) {
            parts.push(format!("入力 {}", format_tokens(usage.input)));
            parts.push(format!("出力 {}", format_tokens(usage.output)));
            let mut lines = vec![token_usage_text(usage)];
            if let Some(cost) = crate::usage_pricing::turn_cost(session, turn) {
                parts.push(format_usage_usd(cost));
                lines.push(format!("費用 {}", format_usage_usd(cost)));
            }
            if let Some((start, end)) = turn.started_at.zip(turn.completed_at) {
                lines.push(format!("所要時間 {}", tool_view::elapsed_text(start, end)));
            }
            detail = Some(lines.join("\n"));
        }
    }
    (!parts.is_empty()).then(|| MessageMeta { label: parts.join(" · "), detail })
}

fn message_footer(
    message_text: Option<std::sync::Arc<str>>,
    cited: Option<std::sync::Arc<str>>,
    turn: u32,
    item_index: usize,
    editable: bool,
    interrupted: bool,
    meta: Option<MessageMeta>,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    let group = format!("transcript-message-{turn}-{item_index}");
    let has_actions = editable || cited.is_some() || message_text.is_some();
    let spawn_id = SharedString::from(format!("new-thread-from-{turn}-{item_index}"));
    let button = |label, id: SharedString, glyph| crate::ui::reveal_on_hover(
        crate::ui::icon_button(id, glyph, label, crate::ui::ButtonVariant::Ghost, false, true, theme),
        group.clone(), theme,
    );
    let actions = div().flex().items_center().justify_end().gap(crate::theme::SP_1)
        .when(editable, |row| row.child(button("ここから編集", format!("edit-from-{turn}-{item_index}").into(), crate::ui::Icon::Pencil)
            .debug_selector(|| "transcript-edit-from".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.edit_from_turn(turn).err();
                cx.notify();
            }))))
        .when_some(cited.clone(), |row, cited| row.child(button("返信", format!("reply-{turn}-{item_index}").into(), crate::ui::Icon::Reply)
            .debug_selector(|| "transcript-reply".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.composer.set_reply(&hisyocode_core::scan::decode_message_entities(&cited));
                root.focus = crate::root::Focus::Composer;
                cx.notify();
            }))))
        .when_some(cited, |row, cited| row.child(button("引用", format!("cite-{turn}-{item_index}").into(), crate::ui::Icon::Quote)
            .debug_selector(|| "transcript-cite".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.composer.cite(&hisyocode_core::scan::decode_message_entities(&cited));
                root.focus = crate::root::Focus::Composer;
                cx.notify();
            }))))
        .when_some(message_text, |row, text| {
            let copied = text.clone();
            row.child(button("コピー", format!("copy-message-{turn}-{item_index}").into(), crate::ui::Icon::Copy)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                        hisyocode_core::scan::decode_message_entities(&copied).into_owned(),
                    ));
                    root.fill.note("コピーしました");
                    cx.notify();
                })))
                .child(button("サイドセッションに渡す", format!("side-from-{turn}-{item_index}").into(), crate::ui::Icon::MessageCircle)
                    .debug_selector(|| "transcript-pass-to-side".into())
                    .on_click({
                        let text = text.clone();
                        cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.pass_to_side_session(&text);
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })
                    }))
                .child(button("新しいスレッド", spawn_id, crate::ui::Icon::Plus)
                    .debug_selector(|| "transcript-new-thread".into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.new_thread_from_transcript(&text, cx).err();
                        cx.notify();
                    })))
        });
    div().flex().w_full().min_w(px(0.)).items_center().justify_end().gap_2()
        .when(has_actions, |row| row.h(crate::theme::CONTROL_SM_H))
        .when_some(meta, |row, meta| row.child(div().flex_shrink_0().invisible()
            .group_hover(group.clone(), |style| style.visible())
            .child(div().id(SharedString::from(format!("message-meta-{turn}-{item_index}")))
                .whitespace_nowrap()
                .text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[2]))
                .debug_selector(|| "transcript-message-meta".into())
                .when_some(meta.detail, |label, detail| label.tooltip(crate::theme::tooltip(detail)))
                .child(meta.label))))
        .when(interrupted, |row| row.child(div().text_size(crate::theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[2])).child("中断")
            .debug_selector(|| "transcript-message-interrupted".into())))
        .when(has_actions, |row| row.child(
            div()
                .child(crate::ui::surface_motion(
                    SharedString::from(group), actions,
                    crate::theme::MOTION_FAST, px(0.),
                )),
        ))
}

fn mark_hit(block: gpui::Div, hit: bool, theme: crate::theme::Theme) -> gpui::Div {
    if hit {
        div()
            .debug_selector(|| "find-current-hit".into())
            .border_1()
            .border_color(rgb(theme.ring))
            .rounded(crate::theme::R_MD)
            .p(crate::theme::SP_1)
            .w_full()
            .min_w(px(0.))
            .child(block)
    } else {
        block
    }
}


fn wrapped_line(text: String) -> gpui::Div {
    stacked_text(&text, crate::theme::Theme::current(), None)
}

fn highlight_line(
    line: &str,
    theme: crate::theme::Theme,
    find_query: Option<&str>,
) -> gpui::Div {
    div().w_full().min_w_0().whitespace_normal().child(
        gpui::StyledText::new(if line.is_empty() { " ".to_owned() } else { line.to_owned() })
            .with_highlights(text_highlights(line, theme, find_query)),
    )
}

pub(crate) fn prose_line(line: &str, theme: crate::theme::Theme, find_query: Option<&str>) -> gpui::Div {
    div().w_full().min_w_0().whitespace_normal()
        .child(crate::prose::Prose::new(line, text_highlights(line, theme, find_query)))
}

pub(crate) fn text_highlights(
    line: &str, theme: crate::theme::Theme, query: Option<&str>,
) -> Vec<(std::ops::Range<usize>, gpui::HighlightStyle)> {
    use hisyocode_core::search::{match_spans, Query};

    let Some(query) = query.map(str::trim).filter(|query| !query.is_empty()) else {
        return Vec::new();
    };
    let highlight = gpui::HighlightStyle {
        background_color: Some(crate::theme::Theme::tint(theme.warn).into()),
        ..Default::default()
    };
    match_spans(line, &Query::parse(query)).into_iter()
        .map(|(start, end)| (start..end, highlight)).collect()
}

pub(crate) fn stacked_text(text: &str, theme: crate::theme::Theme, find_query: Option<&str>) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w(px(0.))
        .children(text.split('\n').map(|line| prose_line(line, theme, find_query)))
}

fn code_block(
    id: String,
    lang: Option<String>,
    text: &str,
    theme: crate::theme::Theme,
    find_query: Option<&str>,
) -> gpui::Div {
    let mut block = div()
        .flex().flex_col().w_full().min_w_0()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.log))
        .text_size(crate::theme::TEXT_XS)
        .font_family(crate::theme::font_mono());
    if let Some(lang) = lang.filter(|name| !name.is_empty()) {
        block = block.child(div().px_3().pt_2().text_color(rgb(theme.fg[2])).child(lang));
    }
    block.child(div().w_full().min_w_0().debug_selector(|| "transcript-code".into()).child(
        crate::ui::HorizontalScroll::new(SharedString::from(id), theme).content(
            div().debug_selector(|| "transcript-code-text".into()).flex().flex_col().px_3().py_2()
                .children(text.split('\n').map(|line| {
                    highlight_line(line, theme, find_query).whitespace_nowrap().w_auto()
                })),
        ),
    ))
}

/// 会話の本文に出すか。計画は計画カード側だけに出す（本文と二重にしない）。
pub fn shows_in_detail(item: &TurnItem) -> bool {
    match item {
        TurnItem::Reasoning { text } => !text.trim().is_empty(),
        TurnItem::OutputImages { tool, .. } => !tool,
        TurnItem::Plan { .. } | TurnItem::Subagent { .. } | TurnItem::ProviderSubagent(_)
        | TurnItem::Attachment { .. } | TurnItem::HookContext(_) => false,
        TurnItem::Hook(run) => run.continuation().is_some(),
        _ => true,
    }
}

pub fn item_text(item: &TurnItem) -> Option<String> {

    match item {
        TurnItem::UserMessage { text }
        | TurnItem::AssistantMessage { text }
        | TurnItem::Notice { text }
        | TurnItem::Reasoning { text } => Some(text.clone()),
        TurnItem::Command {
            command,
            exit_code,
            output,
            end,
            ..
        } => Some(command_text(command, *exit_code, output, *end)),
        TurnItem::FileChange {
            path,
            additions,
            deletions,
        } => Some(file_change_text(path, *additions, *deletions)),
        TurnItem::Plan { steps } => Some(plan_text(steps)),
        TurnItem::Error { class, message } => Some(error_text(class, message)),
        TurnItem::ApprovalReview(review) => Some(format!("{}\n{}", review.action_text(), review.reason.as_deref().unwrap_or(""))),
        TurnItem::McpCall { server, tool } => Some(format!("{server} / {tool}")),
        TurnItem::OtherTool { name } => Some(name.clone()),
        TurnItem::Subagent { .. } | TurnItem::ProviderSubagent(_) | TurnItem::Attachment { .. }
        | TurnItem::HookContext(_) | TurnItem::OutputImages { .. } | TurnItem::OutputPreviews { .. } => None,
        TurnItem::Hook(run) => run.continuation().map(|reason| {
            if reason.is_empty() {
                "Stop フックの指示で続けました".to_owned()
            } else {
                format!("Stop フックの指示で続けました\n{reason}")
            }
        }),
    }
}

fn command_text(command: &str, exit_code: Option<i32>, output: &Option<String>, end: hisyocode_core::session::CommandEnd) -> String {
    let status = hisyocode_core::tool_view::command_status(exit_code, end);
    hisyocode_core::tool_view::full_text(command, &status, output)
}


pub(super) fn file_change_text(path: &Path, additions: Option<u32>, deletions: Option<u32>) -> String {
    let mut text = path.display().to_string();
    if let Some(additions) = additions {
        text.push_str(&format!(" +{additions}"));
    }
    if let Some(deletions) = deletions {
        text.push_str(&format!(" -{deletions}"));
    }
    text
}


pub(crate) fn display_math(text: &str, theme: crate::theme::Theme) -> gpui::Div {
    if text.is_empty() {
        return div();
    }
    div()
        .flex()
        .justify_center()
        .w_full()
        .child(math_view(&hisyocode_core::math::parse_tex(text), theme))
}

fn math_view(expr: &hisyocode_core::math::MathExpr, theme: crate::theme::Theme) -> gpui::Div {
    math_nodes(expr, theme)
        .font_family(crate::theme::font_mono())
        .text_color(rgb(theme.fg[0]))
}

fn math_nodes(expr: &hisyocode_core::math::MathExpr, theme: crate::theme::Theme) -> gpui::Div {
    use hisyocode_core::math::MathExpr;
    let color = rgb(theme.fg[0]);
    let leaf = |s: &str, italic: bool| {
        let mut el = div().text_color(color).child(SharedString::from(s.to_string()));
        if italic {
            el = el.italic();
        }
        el
    };
    match expr {
        MathExpr::Row(items) => {
            let mut children = Vec::new();
            for (i, item) in items.iter().enumerate() {
                if i > 0
                    && matches!(items[i - 1], MathExpr::Function(_))
                    && matches!(
                        item,
                        MathExpr::Ident(_)
                            | MathExpr::Number(_)
                            | MathExpr::Frac { .. }
                            | MathExpr::Sqrt { .. }
                            | MathExpr::SubSup { .. }
                    )
                {
                    children.push(leaf(" ", false));
                }
                children.push(math_nodes(item, theme));
            }
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .children(children)
        }
        MathExpr::Ident(s) => leaf(s, true),
        MathExpr::Number(s)
        | MathExpr::Operator(s)
        | MathExpr::Function(s)
        | MathExpr::Roman(s)
        | MathExpr::Space(s) => leaf(s, false),
        MathExpr::SubSup { base, sub, sup } => {
            let mut row = div().flex();
            row = match (sub.is_some(), sup.is_some()) {
                (true, false) => row.items_end(),
                (false, true) => row.items_start(),
                _ => row.items_center(),
            };
            row = row.child(math_nodes(base, theme));
            if sub.is_some() || sup.is_some() {
                let mut scripts = div().flex().flex_col();
                if let Some(sup) = sup {
                    scripts = scripts.child(
                        math_nodes(sup, theme).text_size(crate::theme::TEXT_MICRO),
                    );
                }
                if let Some(sub) = sub {
                    scripts = scripts.child(
                        math_nodes(sub, theme).text_size(crate::theme::TEXT_MICRO),
                    );
                }
                row = row.child(scripts);
            }
            row
        }
        MathExpr::Frac { num, den } => div()
            .flex()
            .flex_col()
            .items_center()
            .child(
                math_nodes(num, theme)
                    .border_b_1()
                    .border_color(rgb(theme.fg[0])),
            )
            .child(math_nodes(den, theme)),
        MathExpr::Sqrt { index, body } => {
            let mut row = div().flex().items_center();
            if let Some(index) = index {
                row = row.child(math_nodes(index, theme).text_size(crate::theme::TEXT_MICRO));
            }
            row.child(SharedString::from("√")).child(
                math_nodes(body, theme)
                    .border_t_1()
                    .border_color(rgb(theme.fg[0])),
            )
        }
    }
}

pub(crate) fn markdown_visible_text(text: &str) -> String {
    use hisyocode_core::markdown::Block;
    let mut out = String::new();
    for block in hisyocode_core::markdown::parse(text) {
        if !out.is_empty() {
            out.push('\n');
        }
        match block {
            Block::Heading { text, .. } | Block::Paragraph(text) => {
                out.push_str(&hisyocode_core::markdown::plain_with_math(&text));
            }
            Block::List(items) => {
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push('・');
                    out.push_str(&hisyocode_core::markdown::plain_with_math(item));
                }
            }
            Block::OrderedList(items) => {
                for (i, (number, item)) in items.into_iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push_str(&number);
                    out.push(' ');
                    out.push_str(&hisyocode_core::markdown::plain_with_math(&item));
                }
            }
            Block::Code { text, .. } => out.push_str(&text),
            Block::Math { text, .. } => out.push_str(&hisyocode_core::math::plain(&text)),
        }
    }
    out
}

fn plan_text(steps: &[PlanStep]) -> String {
    hisyocode_core::plan_card::format(steps)
}

fn error_text(class: &ErrorClass, message: &str) -> String {
    let label = error_class_label(class);
    if message.is_empty() {
        label.to_string()
    } else if label.is_empty() {
        message.to_string()
    } else {
        format!("{label} {message}")
    }
}

fn error_class_label(class: &ErrorClass) -> &'static str {
    match class {
        ErrorClass::UsageLimit => "usage_limit",
        ErrorClass::Provider => "",
        ErrorClass::Transport => "transport",
        ErrorClass::Permission => "permission",
        ErrorClass::Unknown => "unknown",
    }
}

pub(crate) fn runtime_name(agent: &AgentKind) -> &str {
    agent.runtime_name()
}

pub fn agent_label(kind: &AgentKind) -> String {
    match kind {
        AgentKind::Codex => "Codex".into(),
        AgentKind::Claude => "Claude".into(),
        AgentKind::Cursor => "Cursor".into(),
        AgentKind::Grok => "Grok".into(),
        AgentKind::OpenCode => "OpenCode".into(),
        AgentKind::Devin => "Devin".into(),
        AgentKind::DeepSeek => "DeepSeek".into(),
        AgentKind::Sakana => "Sakana Code".into(),
        AgentKind::Other(name) => crate::live::provider_label(name).to_owned(),
    }
}

pub(crate) fn join_meta(parts: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let mut text = String::new();
    for part in parts {
        let part = part.as_ref();
        if part.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push_str(" · ");
        }
        text.push_str(part);
    }
    text
}

pub fn repo_label(session: &Session) -> String {
    session
        .cwd
        .as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .map(|name| name.to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "—".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttentionReason {
    Pending { approvals: usize, questions: usize },
    UsageLimit,
    Failure,
    Disconnected,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    Attention(AttentionReason),
    Running,
    Completed,
}

impl RowStatus {
    pub(crate) fn pending(approvals: usize, questions: usize) -> Option<Self> {
        (approvals > 0 || questions > 0)
            .then_some(Self::Attention(AttentionReason::Pending { approvals, questions }))
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Attention(_) => hisyocode_core::session::thread_status_label("attention"),
            Self::Running => hisyocode_core::session::thread_status_label("running"),
            Self::Completed => hisyocode_core::session::thread_status_label("completed"),
        }
    }

    pub fn reason(self) -> Option<String> {
        match self {
            Self::Attention(AttentionReason::Pending { approvals, questions }) => Some(match (approvals, questions) {
                (0, questions) => format!("質問 {questions}"),
                (approvals, 0) => format!("承認 {approvals}"),
                _ => format!("承認 {approvals} · 質問 {questions}"),
            }),
            Self::Attention(AttentionReason::UsageLimit) => Some("利用上限".into()),
            Self::Attention(AttentionReason::Failure) => Some("失敗".into()),
            Self::Attention(AttentionReason::Disconnected) => Some("切断".into()),
            Self::Attention(AttentionReason::Stopped) => Some("停止".into()),
            _ => None,
        }
    }

    pub fn text(self) -> String {
        match self.reason() {
            Some(reason) => format!("{} · {reason}", self.label()),
            None => self.label().into(),
        }
    }

    pub fn priority(self) -> u8 {
        match self {
            Self::Attention(_) => 0,
            Self::Running => 1,
            Self::Completed => 2,
        }
    }

    pub fn tone(self) -> crate::theme::StatusTone {
        use crate::theme::StatusTone;
        match self {
            Self::Attention(AttentionReason::Failure | AttentionReason::Disconnected) => StatusTone::Error,
            Self::Attention(_) => StatusTone::Watching,
            Self::Running => StatusTone::Running,
            Self::Completed => StatusTone::Idle,
        }
    }
}

fn pending_counts(session: &Session) -> (usize, usize) {
    let questions = session.pending_approvals.iter().filter(|item| item.kind == ApprovalKind::UserInput).count();
    (session.pending_approvals.len() - questions, questions)
}

pub fn row_status(session: &Session) -> RowStatus {
    let (approvals, questions) = pending_counts(session);
    RowStatus::pending(approvals, questions).unwrap_or_else(|| match last_turn_status(session) {
        TurnStatus::WaitingApproval => RowStatus::Attention(AttentionReason::Pending { approvals: 1, questions: 0 }),
        TurnStatus::Failed(ErrorClass::UsageLimit) => RowStatus::Attention(AttentionReason::UsageLimit),
        TurnStatus::Failed(ErrorClass::Transport) => RowStatus::Attention(AttentionReason::Disconnected),
        TurnStatus::Failed(_) => RowStatus::Attention(AttentionReason::Failure),
        TurnStatus::Running => RowStatus::Running,
        _ => RowStatus::Completed,
    })
}

/// `launchers` はエージェントが始めたスレッドと、その始めた側。
/// プロバイダーの親が一覧にないときだけ、始めた側を親にする。
pub(crate) fn thread_tree(
    sessions: &[Session], visible: &BTreeSet<ThreadKey>, launchers: &BTreeMap<ThreadKey, ThreadKey>,
) -> (
    BTreeMap<ThreadKey, ThreadKey>, BTreeMap<ThreadKey, Vec<ThreadKey>>,
) {
    let ids: std::collections::HashMap<_, _> = sessions.iter()
        .map(|session| (&session.id, ThreadKey::of(session)))
        .collect();
    let mut parents = BTreeMap::new();
    let mut children: BTreeMap<_, Vec<_>> = BTreeMap::new();
    let mut ordered: Vec<_> = sessions.iter().map(|session| (ThreadKey::of(session), session))
        .filter(|(key, _)| visible.contains(key)).collect();
    ordered.sort_by_key(|(_, session)| std::cmp::Reverse(session.updated_at));
    for (key, session) in ordered {
        let parent = session.parent.as_ref()
            .filter(|id| *id != &session.id)
            .and_then(|id| ids.get(id))
            .filter(|key| visible.contains(*key))
            .or_else(|| launchers.get(&key).filter(|parent| visible.contains(*parent)));
        let Some(parent) = parent else { continue };
        let mut ancestor = parent;
        while ancestor != &key {
            let Some(next) = parents.get(ancestor) else { break };
            ancestor = next;
        }
        if ancestor != &key {
            parents.insert(key.clone(), parent.clone());
            children.entry(parent.clone()).or_default().push(key);
        }
    }
    (parents, children)
}

pub(crate) fn rollup_status(
    key: &ThreadKey,
    children: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
    own_status: &impl Fn(&ThreadKey) -> RowStatus,
) -> RowStatus {
    let own = own_status(key);
    std::iter::once(own)
        .chain(children.get(key).into_iter().flatten().map(|child| rollup_status(child, children, own_status)))
        .min_by_key(|status| status.priority())
        .unwrap_or(own)
}

pub(crate) fn status_badge(status: RowStatus, theme: crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
    status_badge_label(status, status.label(), theme)
}

pub(crate) fn status_badge_label(status: RowStatus, label: &'static str, theme: crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id("status-badge")
        .debug_selector(|| "status-badge".into())
        .flex()
        .items_center()
        .flex_shrink_0()
        .gap(crate::theme::SP_1_5)
        .text_size(crate::theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .child(crate::theme::dot(theme.status_bar(status.tone())))
        .child(crate::theme::single_line(label).id("status-label")
            .debug_selector(|| "status-label".into()))
        .when_some(status.reason(), |badge, reason| badge.tooltip(crate::theme::tooltip(reason)))
}

pub(super) fn sidebar_attention(status: RowStatus, theme: crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
    let color = theme.status_bar(status.tone());
    div().id("status-badge").flex().items_center().justify_end().flex_shrink_0()
        .debug_selector(|| "status-badge".into())
        .gap(crate::theme::SP_1).text_size(crate::theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .child(crate::theme::dot(color).id("status-dot")
            .transition_colors(crate::theme::MOTION_DELIBERATE, crate::theme::ease_out,
                |cx| !crate::theme::reduce_motion(cx)))
        .child(crate::theme::single_line(status.label()).id("status-label")
            .debug_selector(|| "status-label".into()))
        .tooltip(crate::theme::tooltip(status.text()))
}

pub fn display_title(session: &Session) -> &str {
    match session.title.as_deref() {
        Some(title) if !title.is_empty() => title,
        _ => "無題",
    }
}

pub fn last_turn_status(session: &Session) -> TurnStatus {
    session
        .turns
        .last()
        .map(|turn| turn.status.clone())
        .unwrap_or(TurnStatus::Unknown)
}

pub fn model_text(session: &Session, name: &str) -> String {
    let name = Some(name).filter(|name| !name.is_empty());
    let effort = session
        .model
        .effort
        .as_ref()
        .map(crate::composer::effort_label)
        .filter(|text| !text.is_empty());
    match (name, effort) {
        (Some(name), Some(effort)) => format!("{name} {effort}"),
        (Some(name), None) => name.to_string(),
        (None, Some(effort)) => effort,
        (None, None) => String::new(),
    }
}

pub fn usage_text(session: &Session) -> String {
    token_usage_text(&session.usage)
}

pub(crate) fn token_usage_text(usage: &hisyocode_core::session::TokenUsage) -> String {
    use hisyocode_core::usage::format_context_tokens;
    let any_nonzero = usage.input != 0
        || usage.cached_input != 0
        || usage.cache_write != 0
        || usage.output != 0
        || usage.reasoning != 0;
    if !any_nonzero {
        return String::new();
    }
    let mut parts = Vec::new();
    if usage.input != 0 {
        parts.push(format!("入力 {}", format_context_tokens(Some(usage.input))));
    }
    if usage.cached_input != 0 {
        parts.push(format!("キャッシュ読込 {}", format_context_tokens(Some(usage.cached_input))));
    }
    if usage.cache_write != 0 {
        parts.push(format!("キャッシュ書込 {}", format_context_tokens(Some(usage.cache_write))));
    }
    if usage.output != 0 {
        parts.push(format!("出力 {}", format_context_tokens(Some(usage.output))));
    }
    if usage.reasoning != 0 {
        parts.push(format!("推論 {}", format_context_tokens(Some(usage.reasoning))));
    }
    join_meta(parts)
}

pub fn context_text(session: &Session) -> String {
    let Some(context) = &session.context else {
        return String::new();
    };
    match context.max {
        Some(max) => format!("使用 {} / 上限 {}", context.used, max),
        None => format!("使用 {}", context.used),
    }
}

pub fn pending_count(session: &Session) -> usize {
    session.pending_approvals.len()
}

pub fn approval_lines(session: &Session) -> Vec<String> {
    session
        .pending_approvals
        .iter()
        .map(|approval| {
            format!(
                "{} {}  今回だけ許可 / このセッションで許可 / 拒否",
                approval_kind_label(&approval.kind),
                approval.detail
            )
        })
        .collect()
}

fn approval_kind_label(kind: &ApprovalKind) -> &'static str {
    match kind {
        ApprovalKind::Command => "コマンド",
        ApprovalKind::FilePatch => "ファイル",
        ApprovalKind::Permissions => "権限",
        ApprovalKind::UserInput => "入力",
    }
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
mod tool_filter_tests {
    #[test]
    fn usage_limit_messages_are_fully_english_for_all_timed_paths() {
        use super::{usage_limit_message, UsageLimitMessageKind as Kind};
        use hisyocode_core::ui_prefs::UiLanguage::En;
        let now = 1_700_000_000_000;
        let reset = now + 2 * 60 * 60 * 1000 + 13 * 60 * 1000;
        for kind in [Kind::Retry, Kind::AutoResume, Kind::Cancelled] {
            let message = usage_limit_message(reset, now, En, kind);
            assert!(!message.chars().any(|c| ('\u{3040}'..='\u{30ff}').contains(&c) || ('\u{4e00}'..='\u{9fff}').contains(&c)), "{message}");
            assert!(message.contains("Usage limit reached."), "{message}");
            assert!(message.contains("2h 13m"), "{message}");
        }
    }

    #[test]
    fn transcript_detail_modes_cache_rows_and_respect_overrides_and_search() {
        use super::*;
        use TranscriptDetail::{Replies, Thinking, Tools};
        use TranscriptRow::{Item, WorkItem, WorkLog};

        let mut session = crate::root::test_session("detail", "detail", TurnStatus::Completed);
        let turn = &mut session.turns[0];
        turn.items = vec![
            TurnItem::UserMessage { text: "question".into() },
            TurnItem::Reasoning { text: "first thought".into() },
            TurnItem::OtherTool { name: "first tool".into() },
            TurnItem::Reasoning { text: "second thought".into() },
            TurnItem::OtherTool { name: "second tool".into() },
            TurnItem::AssistantMessage { text: "answer".into() },
        ];
        let turn_id = turn.index;
        let key = WorkLogKey::at_item(turn, 1);
        let plan = TranscriptPlan::prepare(&session, None);
        let rows = |mode, hit, logs: Option<&WorkLogs>| windowed_rows(&session, mode, hit, logs, None, Some(&plan));

        assert!(matches!(rows(Replies, None, None).as_slice(),
            [Item(0, 0), WorkLog { open: false, .. }, Item(0, 5)]));
        assert!(matches!(rows(Thinking, None, None).as_slice(),
            [Item(0, 0), WorkItem(0, 1, _), WorkLog { open: false, .. }, WorkItem(0, 3, _), Item(0, 5)]));
        assert!(matches!(rows(Tools, None, None).as_slice(),
            [Item(0, 0), WorkLog { open: true, .. }, WorkItem(0, 1, _), WorkItem(0, 2, _),
                WorkItem(0, 3, _), WorkItem(0, 4, _), Item(0, 5)]));
        for mode in TranscriptDetail::ALL {
            let cached = plan.default_rows(&session, mode, None, None).unwrap();
            assert_eq!(*cached, rows(mode, None, None));
            assert!(Arc::ptr_eq(&cached, &plan.default_rows(&session, mode, None, None).unwrap()));
        }

        let mut logs = WorkLogs::default();
        logs.choices.entry(key).or_default().open = Some(true);
        for mode in [Replies, Thinking] {
            let open = rows(mode, None, Some(&logs));
            assert!(open.iter().any(|row| matches!(row, WorkItem(0, 2, _))));
            assert!(plan.default_rows(&session, mode, None, Some(&logs)).is_none());
        }
        logs.choices.get_mut(&key).unwrap().open = Some(false);
        assert!(matches!(rows(Tools, None, Some(&logs)).as_slice(),
            [Item(0, 0), WorkLog { open: false, .. }, Item(0, 5)]));
        assert_eq!(rows(Thinking, Some((turn_id, 1)), Some(&logs)), rows(Thinking, None, None));
        assert!(rows(Thinking, Some((turn_id, 2)), Some(&logs)).iter().any(|row|
            matches!(row, WorkItem(0, 2, _))));
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    #[ignore]
    fn measure_long_session_update() {
        use hisyocode_core::{agent::AgentEvent, event_replay, events};
        use std::fs;
        use std::time::Instant;

        fn allocated() -> usize {
            #[repr(C)]
            struct MallInfo {
                arena: usize, ordblks: usize, smblks: usize, hblks: usize,
                hblkhd: usize, usmblks: usize, fsmblks: usize, uordblks: usize,
                fordblks: usize, keepcost: usize,
            }
            extern "C" { fn mallinfo2() -> MallInfo; }
            let info = unsafe { mallinfo2() };
            info.uordblks + info.hblkhd
        }
        fn report(label: &str, mut samples: [Vec<f64>; 4]) {
            for values in &mut samples {
                values.remove(0);
                values.sort_by(f64::total_cmp);
            }
            eprintln!("{label} median_ms={:?} p95_ms={:?}",
                samples.each_ref().map(|s| (s[14] + s[15]) / 2.0),
                samples.each_ref().map(|s| s[28]));
        }
        let source = PathBuf::from(std::env::var_os("HISTORY_BENCH_HOME").unwrap());
        let id = "h-22f4cab700000001";
        let log = events::log_path(&source, id).unwrap();
        let input_len = fs::metadata(&log).unwrap().len();
        let home = tempfile::tempdir().unwrap();
        let destination = events::log_path(home.path(), id).unwrap();
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::copy(log, &destination).unwrap();
        if let Ok(meta) = fs::read(event_replay::meta_path(&source, id).unwrap()) {
            fs::write(event_replay::meta_path(home.path(), id).unwrap(), meta).unwrap();
        }
        let mut samples = std::array::from_fn(|_| Vec::new());
        let mut counts = (0, 0, 0);
        let mut resident = 0;
        for _ in 0..31 {
            let memory = allocated();
            let start = Instant::now();
            let events = events::load(home.path(), id).unwrap();
            let read = start.elapsed();
            let meta = event_replay::load_meta(home.path(), id);
            let session = event_replay::session_from_events(id, meta.as_ref(), &events);
            let replay = start.elapsed();
            let count = transcript_rows(&session, TranscriptDetail::Replies, None, None).len();
            let rows = start.elapsed();
            counts = (events.len(), session.turns.len(), count);
            drop(events);
            resident = allocated().saturating_sub(memory);
            std::hint::black_box(&session);
            for (samples, duration) in samples.iter_mut().zip([read, replay-read, rows-replay, rows]) {
                samples.push(duration.as_secs_f64() * 1000.);
            }
        }
        eprintln!("input_bytes={input_len} counts={counts:?} full_resident={resident}");
        report("full", samples);

        let (next, mut delta) = {
            let records = events::load(home.path(), id).unwrap();
            let mut sample = records.iter().rev().find(|event| {
                matches!(&event.event, AgentEvent::Delta { text, .. } if !text.is_empty() && text.len() < 128)
            }).unwrap().clone();
            let last_turn = records.iter().rev().find_map(|event| match &event.event {
                AgentEvent::TurnStarted { turn_id } => Some(turn_id),
                _ => None,
            }).unwrap();
            if let AgentEvent::Delta { turn_id, .. } = &mut sample.event {
                turn_id.clone_from(last_turn);
            }
            (records.last().unwrap().seq + 1, sample)
        };
        let memory = allocated();
        let mut history = event_replay::History::new(home.path(), id);
        let start = Instant::now();
        history.refresh().unwrap();
        let cold = start.elapsed();
        let sidebar_resident = allocated().saturating_sub(memory);
        history.set_window(0..0).unwrap();
        let mut detail = history.snapshot(None);
        std::hint::black_box(&detail);
        let selected_resident = allocated().saturating_sub(memory);
        let mut samples = std::array::from_fn(|_| Vec::new());
        let mut delta_bytes = 0;
        for seq in next..next + 31 {
            delta.seq = seq;
            let end = fs::metadata(&destination).unwrap().len();
            events::append(home.path(), &delta).unwrap();
            delta_bytes = fs::metadata(&destination).unwrap().len() - end;
            let start = Instant::now();
            assert!(history.refresh().unwrap());
            let tail = start.elapsed();
            detail = history.snapshot(None);
            let snapshot = start.elapsed();
            let rows = windowed_rows(&detail.0, TranscriptDetail::Replies, None, None, Some(&detail.1), None);
            std::hint::black_box(rows);
            let elapsed = start.elapsed();
            for (samples, duration) in samples.iter_mut().zip([tail, snapshot-tail, elapsed-snapshot, elapsed]) {
                samples.push(duration.as_secs_f64() * 1000.);
            }
        }
        eprintln!("delta_bytes={delta_bytes} cold_ms={} sidebar_resident={sidebar_resident} selected_resident={selected_resident} stubs={}",
            cold.as_secs_f64() * 1000., detail.1.len());
        report("tail", samples);
    }

    use super::*;
    use hisyocode_core::session::PlanStepStatus;

    #[test]
    fn short_messages_keep_their_width_and_long_ones_wrap() {
        assert!(is_short_message("ビルドして結果を見せて。"));
        assert!(!is_short_message("式 $a^2$ も確かめて"));
        assert!(!is_short_message("一行目\n二行目"));
        assert!(!is_short_message(&"長".repeat(41)));
        assert!(!is_short_message("   "));
    }

    #[test]
    fn interrupted_label_targets_the_last_message() {
        let mut session = crate::root::test_session("partial", "中断の例", TurnStatus::Interrupted);
        let turn = &mut session.turns[0];
        turn.items = vec![
            TurnItem::AssistantMessage { text: "前の返答".into() },
            TurnItem::UserMessage { text: "次の質問".into() },
            TurnItem::AssistantMessage { text: "`".into() },
        ];
        assert_eq!(interrupted_message_index(turn), Some(2));
        turn.status = TurnStatus::Completed;
        assert_eq!(interrupted_message_index(turn), None);
        turn.status = TurnStatus::Interrupted;
        turn.items.pop();
        assert_eq!(interrupted_message_index(turn), Some(1));
    }

    #[test]
    fn reply_fragments_across_blank_reasoning_render_as_one_message() {
        let mut session = crate::root::test_session("blank-reasoning", "reply", TurnStatus::Completed);
        let answer = |text: &str| TurnItem::AssistantMessage { text: text.into() };
        let reasoning = |text: &str| TurnItem::Reasoning { text: text.into() };
        let prefix = "コードを見";
        let suffix = "て、本当にその動きになっているか確かめてから答えます。";
        let turn = &mut session.turns[0];
        turn.items = vec![
            answer(prefix), reasoning(""), answer(suffix),
            reasoning("確認する。"), answer("次の発言"),
            reasoning(" "), TurnItem::OtherTool { name: "読込".into() }, answer("ツールの結果"),
            reasoning("\t"), answer("\n\nここは元から別の段落。"),
            TurnItem::Plan { steps: Vec::new() }, reasoning(""), answer("計画の後"),
        ];
        let index = turn.index;
        let joined = TranscriptRow::JoinedAssistant { turn: 0, first: 0, last: 2 };
        let after_tool = TranscriptRow::JoinedAssistant { turn: 0, first: 7, last: 9 };
        let plan = TranscriptPlan::prepare(&session, None);

        for mode in [TranscriptDetail::Replies, TranscriptDetail::Thinking, TranscriptDetail::Tools] {
            let rows = windowed_rows(&session, mode, None, None, None, Some(&plan));
            let direct = transcript_rows(&session, mode, None, None);
            assert_eq!(rows, direct);
            assert_eq!(rows.first(), Some(&joined));
            assert!(!rows.contains(&TranscriptRow::Item(0, 2)));
            assert!(rows.contains(&TranscriptRow::Item(0, 4)));
            assert!(rows.contains(&after_tool));
            assert!(rows.contains(&TranscriptRow::Item(0, 12)));
            assert!(rows.iter().any(|row| matches!(row, TranscriptRow::WorkLog { range, .. } if range.contains(&6))));
            assert_eq!(rows.iter().any(|row| matches!(row, TranscriptRow::WorkItem(0, 3, _))),
                mode != TranscriptDetail::Replies);
        }
        let turn = &session.turns[0];
        assert_eq!(joined_assistant_text(turn, 0, 2), format!("{prefix}{suffix}"));
        assert_eq!(joined_assistant_text(turn, 7, 9), "ツールの結果\n\nここは元から別の段落。");
        assert_eq!(turn.items[0], answer(prefix));
        assert_eq!(turn.items[2], answer(suffix));
        assert!(joined.matches(&session, (index, 2)));
        assert!(joined.same_slot(&TranscriptRow::Item(0, 0)));
    }

    #[test]
    fn japanese_continuation_keeps_tool_logs_but_preserves_sentence_boundaries() {
        let answer = |text: &str| TurnItem::AssistantMessage { text: text.into() };
        let tool = || TurnItem::OtherTool { name: "読込".into() };
        let items = [
            answer("- 申し込み: い"), tool(), answer("まは1人だけです。\n- 途中参加: 部屋一覧"),
            tool(), answer("から入れます。"), tool(), answer("ここは別の文です。"),
        ];
        assert_eq!(timeline_segments(&items).collect::<Vec<_>>(), [
            TimelineSegment::JoinedAssistant { first: 0, last: 4 },
            TimelineSegment::Work(1..2), TimelineSegment::Work(3..4),
            TimelineSegment::Work(5..6), TimelineSegment::Item(6),
        ]);
        let mut session = crate::root::test_session("tool-break", "reply", TurnStatus::Completed);
        session.turns[0].items = items.to_vec();
        let row = TranscriptRow::JoinedAssistant { turn: 0, first: 0, last: 4 };
        assert!(row.matches(&session, (session.turns[0].index, 4)));
        assert!(!row.matches(&session, (session.turns[0].index, 3)));
        assert_eq!(joined_assistant_text(&session.turns[0], 0, 4),
            "- 申し込み: いまは1人だけです。\n- 途中参加: 部屋一覧から入れます。");
    }

    #[test]
    fn timeline_groups_work_until_the_next_message_and_ignores_hidden_items() {
        let reasoning = || TurnItem::Reasoning { text: "確認する。".into() };
        let tool = || TurnItem::OtherTool { name: "読込".into() };
        let mut items = [
            TurnItem::UserMessage { text: "始めて".into() },
            TurnItem::Reasoning { text: String::new() },
            tool(), TurnItem::Plan { steps: Vec::new() }, reasoning(), tool(),
            TurnItem::AssistantMessage { text: "報告".into() },
            tool(), reasoning(),
            TurnItem::UserMessage { text: "続けて".into() },
            tool(),
        ];
        let expected = [
            TimelineSegment::Item(0), TimelineSegment::Work(1..6),
            TimelineSegment::Item(6), TimelineSegment::Work(7..9),
            TimelineSegment::Item(9), TimelineSegment::Work(10..11),
        ];
        assert_eq!(timeline_segments(&items).collect::<Vec<_>>(), expected);
        items[1] = reasoning();
        assert_eq!(timeline_segments(&items).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn blocked_stop_hook_is_visible_as_an_independent_timeline_item() {
        use hisyocode_core::agent::HookStatus;
        use hisyocode_core::session::HookRun;

        let hook = |status| TurnItem::Hook(HookRun {
            event: "Stop".into(), label: "Stop".into(), status, exit_code: Some(0),
            output: r#"{"decision":"block","reason":"続けてください"}"#.into(),
            at: None, source: None, duration_ms: None,
        });
        let blocked = hook(HookStatus::Blocked);
        let succeeded = hook(HookStatus::Succeeded);
        assert!(shows_in_detail(&blocked));
        assert!(!shows_in_detail(&succeeded));
        assert_eq!(
            item_text(&blocked).as_deref(),
            Some("Stop フックの指示で続けました\n続けてください"),
        );

        let items = [
            TurnItem::OtherTool { name: "前のツール".into() },
            blocked,
            TurnItem::OtherTool { name: "次のツール".into() },
        ];
        assert_eq!(
            timeline_segments(&items).collect::<Vec<_>>(),
            vec![TimelineSegment::Work(0..1), TimelineSegment::Item(1), TimelineSegment::Work(2..3)],
        );
    }

    #[test]
    fn markdown_visible_text_renders_math_in_paragraphs_and_lists() {
        let markdown_visible_text = |source| crate::transcript_markdown::parse(source).plain;
        let para = markdown_visible_text("式は $a^2 + b^2 = c^2$");
        assert!(!para.contains("$a^2"), "{para}");
        assert!(para.contains('²'), "{para}");

        let list = markdown_visible_text("- 式は正しい: $a^2 + b^2 = c^2$");
        assert!(!list.contains("$a^2"), "{list}");
        assert!(list.contains('²'), "{list}");

        let code = markdown_visible_text("```rs\n$x$\n```");
        assert!(code.contains("$x$"), "{code}");

        let heading = markdown_visible_text("# 式 $a^2$");
        assert!(!heading.contains("$a^2"), "{heading}");
        assert!(heading.contains('²'), "{heading}");

        let fence = markdown_visible_text("```math\na^2\n```");
        assert!(fence.contains('²'), "{fence}");
        assert!(!fence.contains('$'), "{fence}");

        let escaped = markdown_visible_text(r"cost is \$5");
        assert!(escaped.contains("$5"), "{escaped}");
        assert!(!escaped.contains('\\'), "{escaped}");
    }

    #[test]
    fn only_unfinished_commands_in_a_running_turn_are_running() {
        use hisyocode_core::session::CommandEnd;
        let command = |exit_code, end| TurnItem::Command {
            context: Default::default(),
            command: "git diff".into(),
            exit_code,
            output: Some("output".into()),
            end,
        };
        let unacknowledged = command(None, CommandEnd::Unspecified);
        assert_eq!(command_status_in_turn(&unacknowledged, &TurnStatus::Running), Some(CommandStatus::Running));
        assert_eq!(command_status_in_turn(&unacknowledged, &TurnStatus::Completed), Some(CommandStatus::Unknown));
        assert_eq!(command_status_in_turn(&unacknowledged, &TurnStatus::Interrupted), Some(CommandStatus::Unknown));
        assert_eq!(command_status_in_turn(&command(None, CommandEnd::Finished), &TurnStatus::Running), Some(CommandStatus::Unknown));
        assert_eq!(command_status_in_turn(&command(Some(0), CommandEnd::Finished), &TurnStatus::Running), Some(CommandStatus::Exited(0)));
        assert_eq!(command_status_in_turn(&command(Some(1), CommandEnd::Failed), &TurnStatus::Running), Some(CommandStatus::Failed(Some(1))));
    }

    #[test]
    fn plan_is_kept_for_search_but_not_shown_in_the_body() {
        let plan = TurnItem::Plan {
            steps: vec![PlanStep {
                text: "調べる".into(),
                status: PlanStepStatus::InProgress,
            }],
        };
        assert!(!shows_in_detail(&plan));
        let text = item_text(&plan).expect("find 用の本文は残す");
        assert!(text.contains("計画") && text.contains("[進行中] 調べる"), "{text}");
        assert!(shows_in_detail(&TurnItem::UserMessage { text: "直して".into() }));
    }

    #[test]
    fn timeline_attaches_adjacent_attachments_to_user_messages_and_keeps_standalone() {
        let make_turn = |items| Turn {
            index: 0,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items,
            usage: None,
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        };

        let before = make_turn(vec![
            TurnItem::Attachment { path: "/tmp/a.png".into() },
            TurnItem::UserMessage { text: "hi".into() },
        ]);
        assert_eq!(
            timeline_segments(&before.items).collect::<Vec<_>>(),
            vec![TimelineSegment::Item(1)]
        );
        assert_eq!(
            user_message_attachments(&before, 1),
            vec![PathBuf::from("/tmp/a.png")]
        );

        let after = make_turn(vec![
            TurnItem::UserMessage { text: "hi".into() },
            TurnItem::Attachment { path: "/tmp/a.png".into() },
        ]);
        assert_eq!(
            timeline_segments(&after.items).collect::<Vec<_>>(),
            vec![TimelineSegment::Item(0)]
        );
        assert_eq!(
            user_message_attachments(&after, 0),
            vec![PathBuf::from("/tmp/a.png")]
        );

        let between = make_turn(vec![
            TurnItem::UserMessage { text: "first".into() },
            TurnItem::Attachment { path: "/tmp/next.png".into() },
            TurnItem::UserMessage { text: "second".into() },
        ]);
        assert_eq!(
            timeline_segments(&between.items).collect::<Vec<_>>(),
            vec![TimelineSegment::Item(0), TimelineSegment::Item(2)]
        );
        assert!(user_message_attachments(&between, 0).is_empty());
        assert_eq!(
            user_message_attachments(&between, 2),
            vec![PathBuf::from("/tmp/next.png")]
        );

        let standalone = make_turn(vec![
            TurnItem::AssistantMessage { text: "ok".into() },
            TurnItem::Attachment { path: "/tmp/orphan.png".into() },
        ]);
        assert_eq!(
            timeline_segments(&standalone.items).collect::<Vec<_>>(),
            vec![TimelineSegment::Item(0), TimelineSegment::Attachments(1..2)]
        );

        let dedup = make_turn(vec![
            TurnItem::Attachment { path: "/tmp/dup.png".into() },
            TurnItem::UserMessage {
                text: "本文\n\n添付画像:\n/tmp/dup.png\n/tmp/extra.png".into(),
            },
        ]);
        assert_eq!(
            user_message_attachments(&dedup, 1),
            vec![PathBuf::from("/tmp/dup.png"), PathBuf::from("/tmp/extra.png")]
        );
    }

    #[test]
    fn work_log_header_has_only_count_and_time_when_running_or_done() {
        let mut turn = crate::root::test_session("tools", "ツール", TurnStatus::Running).turns.remove(0);
        turn.items = vec![
            TurnItem::Reasoning { text: "考えている".into() },
            TurnItem::OtherTool { name: r#"Monitor {"description":"テスト"}"#.into() },
            TurnItem::Command {
                command: "cargo test --workspace".into(),
                context: Default::default(), exit_code: None, output: None, end: Default::default(),
            },
        ];
        turn.started_at = Some(1000);
        let active = WorkLogPresentation::from_turn(&turn, 0..3, 0..3);
        assert_eq!(active.title, "ツール 2 件");
        assert_eq!(active.running_since, Some(1000));
        assert_eq!(tool_view::turn_activity(&turn).text, "cargo test --workspace を実行中");
        turn.status = TurnStatus::Completed;
        turn.completed_at = Some(27000);
        let done = WorkLogPresentation::from_turn(&turn, 0..3, 0..3);
        assert_eq!(done.title, "ツール 2 件");
        assert_eq!(done.elapsed, "0:26");
        assert_eq!(done.running_since, None);
    }

    #[test]
    fn work_log_header_uses_the_range_time_for_each_work_block() {
        let mut turn = crate::root::test_session("tools", "ツール", TurnStatus::Running).turns.remove(0);
        turn.items = vec![
            TurnItem::Reasoning { text: "前半".into() },
            TurnItem::AssistantMessage { text: "途中の返答".into() },
            TurnItem::OtherTool { name: "Search".into() },
        ];
        turn.item_times = [
            (0, hisyocode_core::session::ItemTime { started_at: 1_000, updated_at: 2_000 }),
            (1, hisyocode_core::session::ItemTime { started_at: 3_000, updated_at: 3_000 }),
            (2, hisyocode_core::session::ItemTime { started_at: 7_000, updated_at: 8_000 }),
        ].into();
        let first = WorkLogPresentation::from_turn(&turn, 0..1, [0]);
        let last = WorkLogPresentation::from_turn(&turn, 2..3, [2]);
        assert_eq!(first.elapsed, "0:02");
        assert_eq!(first.running_since, None);
        assert_eq!(last.elapsed, "");
        assert_eq!(last.running_since, Some(7_000));
    }

    #[test]
    fn reasoning_heading_uses_the_turn_status() {
        assert_eq!(reasoning_block_heading(true), "考え中");
        assert_eq!(reasoning_block_heading(false), "思考");
    }

    #[gpui::test]
    fn empty_user_message_has_no_bubble_but_nonempty_message_does(cx: &mut gpui::TestAppContext) {
        for (text, expected) in [(String::new(), false), ("そっちでやれよ".into(), true)] {
            let (view, cx) = cx.add_window_view(move |_, _| {
                let mut session = crate::root::test_session("empty-user-message", "会話", TurnStatus::Completed);
                session.turns[0].items = vec![TurnItem::UserMessage { text }];
                let mut root = crate::root::RootView::with_sessions(vec![session]);
                root.list.select(0);
                root
            });
            cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(720.)));
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            assert_eq!(cx.debug_bounds("user-message-bubble").is_some(), expected);
            drop(view);
        }
    }

    #[gpui::test]
    fn message_meta_is_visible_only_while_hovering_a_message(cx: &mut gpui::TestAppContext) {
        let (_view, cx) = cx.add_window_view(|_, _| {
            let mut session = crate::root::test_session("message-meta-hover", "会話", TurnStatus::Completed);
            let turn = &mut session.turns[0];
            turn.started_at = Some(1_000);
            turn.completed_at = Some(2_000);
            turn.items = vec![
                TurnItem::UserMessage { text: "質問".into() },
                TurnItem::AssistantMessage { text: "回答".into() },
            ];
            let mut root = crate::root::RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(720.)));
        draw(cx);
        assert!(cx.debug_bounds("transcript-message-meta").is_none());

        let user = cx.debug_bounds("user-message-bubble").unwrap();
        cx.simulate_mouse_move(user.center(), None, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("transcript-message-meta").is_some());

        let assistant = cx.debug_bounds("assistant-message").unwrap();
        cx.simulate_mouse_move(assistant.center(), None, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("transcript-message-meta").is_some());
    }
}
