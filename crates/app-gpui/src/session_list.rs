use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{ClickEvent, Context, SharedString, Styled, Window, div, px, rgb};
use hisyocode_core::event_replay;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::tool_view::{self, CommandStatus};
use hisyocode_core::session::{
    AgentKind, ApprovalKind, ErrorClass, PlanStep, Session,
    Turn, TurnItem, TurnStatus,
};
use crate::root::live_duration::{self, LiveDurations};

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
        location: session.location.clone(), model: session.model.clone(), title: None, git: None,
        parent: None, turns: Vec::new(), pending_approvals: Vec::new(), usage: Default::default(),
        context: None, context_updated_at: None, started_at: None, updated_at: None,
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
    detail: Option<(usize, Arc<Session>)>,
    pub(crate) detail_revision: u64,
    pub(super) sidebar_revision: u64,
    pub(crate) unread_activity: Vec<(ThreadKey, Option<hisyocode_core::notify::Activity>, String)>,
}

impl SessionList {
    pub fn new(sessions: Vec<Session>) -> Self {
        let mut indices = HashMap::with_capacity(sessions.len());
        for (index, session) in sessions.iter().enumerate() {
            indices.entry(ThreadKey::of(session)).or_insert(index);
        }
        Self { sessions, selected: None, indices, reconnectable: BTreeSet::new(), opened_external: BTreeSet::new(), detail: None, detail_revision: 0, sidebar_revision: 0, unread_activity: Vec::new() }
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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TranscriptRow {
    Item(usize, usize),
    Pending(usize),
    Attachments { turn: usize, range: Range<usize> },
    WorkLog { key: WorkLogKey, turn: usize, range: Range<usize>, open: bool },
    WorkMore { key: WorkLogKey, hidden: usize },
    WorkItem(usize, usize),
    History(usize),
}

impl TranscriptRow {
    pub(crate) fn same_slot(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Attachments { turn, range }, Self::Attachments { turn: other_turn, range: other_range }) =>
                turn == other_turn && range.start == other_range.start,
            (Self::WorkLog { key, .. }, Self::WorkLog { key: other_key, .. })
            | (Self::WorkMore { key, .. }, Self::WorkMore { key: other_key, .. }) => key == other_key,
            _ => self == other,
        }
    }

    pub(crate) fn turn_pos(&self) -> usize {
        match self {
            Self::Item(turn, _) | Self::WorkItem(turn, _) | Self::History(turn)
            | Self::Attachments { turn, .. } | Self::WorkLog { turn, .. } => *turn,
            Self::WorkMore { key, .. } => key.turn.index as usize,
            Self::Pending(_) => usize::MAX,
        }
    }

    pub(crate) fn gap_before(&self) -> gpui::Pixels {
        match self {
            Self::WorkMore { .. } | Self::WorkItem(..) => crate::theme::SP_1,
            _ => crate::theme::SP_4,
        }
    }
}

#[derive(Default)]
pub(super) struct TranscriptRows {
    turns: Vec<TurnRows>,
    counts: RowCounts,
    turn_positions: HashMap<u32, usize>,
    pending_rows: HashMap<usize, (usize, usize)>,
}

#[derive(Default)]
struct TurnRows {
    groups: Vec<RowGroup>,
    counts: RowCounts,
    items: HashMap<usize, usize>,
    work: BTreeMap<WorkLogKey, usize>,
    interrupted: Option<usize>,
}

// Each leaf holds a visible row count. Parent sums give offsets and locate a row in logarithmic time.
#[derive(Default)]
struct RowCounts(Vec<usize>);

impl RowCounts {
    fn new(counts: impl ExactSizeIterator<Item = usize>) -> Self {
        let leaf = counts.len().next_power_of_two();
        let mut sums = vec![0; 2 * leaf];
        for (slot, count) in sums[leaf..].iter_mut().zip(counts) {
            *slot = count;
        }
        for node in (1..leaf).rev() {
            sums[node] = sums[2 * node] + sums[2 * node + 1];
        }
        Self(sums)
    }

    fn len(&self) -> usize {
        self.0.get(1).copied().unwrap_or(0)
    }

    fn start(&self, index: usize) -> usize {
        let mut node = self.0.len() / 2 + index;
        let mut start = 0;
        while node > 1 {
            if node % 2 == 1 {
                start += self.0[node - 1];
            }
            node /= 2;
        }
        start
    }

    fn locate(&self, mut row: usize) -> Option<(usize, usize)> {
        if row >= self.len() {
            return None;
        }
        let leaf = self.0.len() / 2;
        let mut node = 1;
        while node < leaf {
            node *= 2;
            let left = self.0[node];
            if row >= left {
                row -= left;
                node += 1;
            }
        }
        Some((node - leaf, row))
    }

    fn set(&mut self, index: usize, count: usize) {
        let mut node = self.0.len() / 2 + index;
        self.0[node] = count;
        while node > 1 {
            node /= 2;
            self.0[node] = self.0[2 * node] + self.0[2 * node + 1];
        }
    }
}

enum RowGroup {
    Row(TranscriptRow),
    Work(WorkRows),
}

struct WorkRows {
    key: WorkLogKey,
    turn: usize,
    range: Range<usize>,
    entries: Arc<[usize]>,
    active: bool,
    hidden: Option<usize>,
    header: Option<WorkLogPresentation>,
}

impl WorkRows {
    fn len(&self) -> usize {
        1 + self.hidden.map_or(0, |hidden| self.entries.len() - hidden + usize::from(hidden > 0))
    }

    fn row(&self, offset: usize) -> TranscriptRow {
        if offset == 0 {
            return TranscriptRow::WorkLog {
                key: self.key, turn: self.turn, range: self.range.clone(), open: self.hidden.is_some(),
            };
        }
        let hidden = self.hidden.expect("visible work row");
        if offset == 1 && hidden > 0 {
            TranscriptRow::WorkMore { key: self.key, hidden }
        } else {
            TranscriptRow::WorkItem(self.turn, self.entries[hidden + offset - 1 - usize::from(hidden > 0)])
        }
    }
}

impl TurnRows {
    fn push(
        &mut self, row: TranscriptRow, rows: &mut std::iter::Peekable<impl Iterator<Item = TranscriptRow>>,
        turn: Option<&Turn>, plan: Option<&TranscriptPlan>,
    ) {
        let group = self.groups.len();
        match row {
            TranscriptRow::WorkLog { key, turn: turn_pos, range, open } => {
                let turn = turn.expect("work log turn");
                let planned = plan.and_then(|plan| plan.work_entries(key));
                let entries = planned.cloned().unwrap_or_else(|| {
                    range.clone().filter(|&item| shows_in_detail(&turn.items[item])).collect()
                });
                let header = plan.is_none().then(|| WorkLogPresentation::from_turn(turn, range.clone(), &entries));
                self.items.extend(entries.iter().map(|&item| (item, group)));
                self.work.insert(key, group);
                let hidden = open.then(|| {
                    if let Some(TranscriptRow::WorkMore { hidden, .. }) = rows.peek() {
                        let hidden = *hidden;
                        rows.next();
                        hidden
                    } else {
                        0
                    }
                });
                while matches!(rows.peek(), Some(TranscriptRow::WorkItem(..))) {
                    rows.next();
                }
                self.groups.push(RowGroup::Work(WorkRows {
                    key, turn: turn_pos, range, entries, active: turn.status.is_active(), hidden, header,
                }));
            }
            row => {
                let item = match &row {
                    TranscriptRow::Item(_, item) => Some(*item),
                    TranscriptRow::Attachments { range, .. } => Some(range.start),
                    _ => None,
                };
                if let Some(item) = item {
                    self.items.insert(item, group);
                }
                self.groups.push(RowGroup::Row(row));
            }
        }
    }

    fn finish(&mut self, turn: Option<&Turn>) {
        self.counts = RowCounts::new(self.groups.iter().map(|group| match group {
            RowGroup::Row(_) => 1,
            RowGroup::Work(work) => work.len(),
        }));
        self.interrupted = turn.and_then(interrupted_message_index);
    }

    fn row(&self, row: usize) -> Option<TranscriptRow> {
        let (group, offset) = self.counts.locate(row)?;
        Some(match &self.groups[group] {
            RowGroup::Row(row) => row.clone(),
            RowGroup::Work(work) => work.row(offset),
        })
    }

    fn append_rows(&self, rows: &mut Vec<TranscriptRow>) {
        for group in &self.groups {
            match group {
                RowGroup::Row(row) => rows.push(row.clone()),
                RowGroup::Work(work) => rows.extend((0..work.len()).map(|offset| work.row(offset))),
            }
        }
    }

    fn index_of(&self, item: usize) -> Option<usize> {
        let group = *self.items.get(&item)?;
        let offset = match &self.groups[group] {
            RowGroup::Row(_) => 0,
            RowGroup::Work(work) => {
                let hidden = work.hidden?;
                let entry = work.entries.binary_search(&item).ok()?;
                1 + entry.checked_sub(hidden)? + usize::from(hidden > 0)
            }
        };
        Some(self.counts.start(group) + offset)
    }
}

impl TranscriptRows {
    pub(super) fn new(session: &Session, rows: Vec<TranscriptRow>, plan: Option<&TranscriptPlan>) -> Self {
        let mut layout = Self::default();
        layout.turns.resize_with(session.turns.len() + 1, TurnRows::default);
        layout.turn_positions.extend(session.turns.iter().enumerate().map(|(pos, turn)| (turn.index, pos)));
        let mut rows = rows.into_iter().peekable();
        let mut pos = 0;
        while let Some(row) = rows.next() {
            if let TranscriptRow::Pending(id) = row {
                // A pending prompt can replace a user row in place. Keep its order even across turns.
                layout.pending_rows.insert(id, (pos, layout.turns[pos].groups.len()));
            } else {
                pos = row.turn_pos();
            }
            layout.turns[pos].push(row, &mut rows, session.turns.get(pos), plan);
        }
        for (pos, rows) in layout.turns.iter_mut().enumerate() {
            rows.finish(session.turns.get(pos));
        }
        layout.counts = RowCounts::new(layout.turns.iter().map(|rows| rows.counts.len()));
        layout
    }

    pub(super) fn len(&self) -> usize {
        self.counts.len()
    }

    #[cfg(test)]
    pub(super) fn storage(&self) -> *const usize {
        self.counts.0.as_ptr()
    }

    pub(super) fn row(&self, index: usize) -> Option<TranscriptRow> {
        let (turn, offset) = self.counts.locate(index)?;
        self.turns[turn].row(offset)
    }

    pub(super) fn flatten(&self) -> Vec<TranscriptRow> {
        let mut rows = Vec::with_capacity(self.len());
        for turn in &self.turns {
            turn.append_rows(&mut rows);
        }
        rows
    }

    pub(super) fn work_at(&self, item: (u32, usize)) -> Option<WorkLogKey> {
        let pos = *self.turn_positions.get(&item.0)?;
        let rows = &self.turns[pos];
        match &rows.groups[*rows.items.get(&item.1)?] {
            RowGroup::Work(work) => Some(work.key),
            RowGroup::Row(_) => None,
        }
    }

    fn work_header(&self, key: &WorkLogKey) -> Option<&WorkLogPresentation> {
        let rows = &self.turns[*self.turn_positions.get(&key.turn.index)?];
        match &rows.groups[*rows.work.get(key)?] {
            RowGroup::Work(work) => work.header.as_ref(),
            RowGroup::Row(_) => unreachable!(),
        }
    }

    pub(super) fn index_of(&self, item: (u32, usize)) -> Option<usize> {
        let (pos, offset) = if item.0 == u32::MAX {
            let (pos, group) = *self.pending_rows.get(&item.1)?;
            (pos, self.turns[pos].counts.start(group))
        } else {
            let pos = *self.turn_positions.get(&item.0)?;
            (pos, self.turns[pos].index_of(item.1)?)
        };
        Some(self.counts.start(pos) + offset)
    }

    pub(super) fn update_work(
        &mut self, key: WorkLogKey, hit: Option<WorkLogKey>, expand_all: bool, logs: Option<&WorkLogs>,
        list: Option<&gpui::ListState>,
    ) {
        let Some(&pos) = self.turn_positions.get(&key.turn.index) else { return };
        let turn = &mut self.turns[pos];
        let Some(&group) = turn.work.get(&key) else { return };
        let start = self.counts.start(pos) + turn.counts.start(group) + 1; // The list starts with the transcript header.
        let RowGroup::Work(work) = &mut turn.groups[group] else { unreachable!() };
        let hidden = work_hidden(key, work.entries.len(), work.active, hit == Some(key), expand_all, logs);
        let old = work.hidden;
        if hidden == old {
            return;
        }
        let before = work.len();
        work.hidden = hidden;
        let after = work.len();
        if let Some(list) = list {
            // Both open states share the recent entries. Keep their measured heights and offsets.
            let suffix = work.entries.len() - old.unwrap_or(work.entries.len()).max(hidden.unwrap_or(work.entries.len()));
            let range = start + 1..start + before - suffix;
            let top = list.logical_scroll_top();
            let anchor_header = hidden.is_none() && range.contains(&top.item_ix);
            list.splice(range, after - 1 - suffix);
            if old.is_some() != hidden.is_some() {
                invalidate_list_row(list, start);
            }
            if anchor_header {
                list.scroll_to(gpui::ListOffset { item_ix: start, offset_in_item: px(0.) });
            }
        }
        turn.counts.set(group, after);
        self.counts.set(pos, turn.counts.len());
    }

    pub(super) fn replace_turn(
        &mut self, pos: usize, turn: &Turn, rows: Vec<TranscriptRow>, plan: &TranscriptPlan,
        list: &gpui::ListState, stamps: &mut HashMap<TranscriptRow, u64>,
    ) {
        let start = self.counts.start(pos) + 1;
        let previous = &self.turns[pos];
        let range = start..start + previous.counts.len();
        let top = list.logical_scroll_top();
        let mut old_rows = Vec::new();
        previous.append_rows(&mut old_rows);
        let restore = range.contains(&top.item_ix).then(|| {
            let same = rows.iter().position(|row| row.same_slot(&old_rows[top.item_ix - start]));
            gpui::ListOffset {
                item_ix: start + same.unwrap_or(0), offset_in_item: same.map_or(px(0.), |_| top.offset_in_item),
            }
        });
        for row in &old_rows {
            stamps.remove(row);
        }
        list.splice(range, rows.len());
        if let Some(top) = restore {
            list.scroll_to(top);
        }
        let mut replacement = TurnRows::default();
        let mut rows = rows.into_iter().peekable();
        while let Some(row) = rows.next() {
            replacement.push(row, &mut rows, Some(turn), Some(plan));
        }
        replacement.finish(Some(turn));
        self.counts.set(pos, replacement.counts.len());
        self.turns[pos] = replacement;
    }
}

/// Remeasure one row while keeping its offset when it anchors the viewport.
pub(super) fn invalidate_list_row(list: &gpui::ListState, item_ix: usize) {
    let top = list.logical_scroll_top();
    list.splice(item_ix..item_ix + 1, 1);
    if top.item_ix == item_ix {
        list.scroll_to(top);
    }
}

pub(crate) fn transcript_rows(
    session: &Session,
    expand_all: bool,
    find_hit: Option<(u32, usize)>,
    work_logs: Option<&WorkLogs>,
) -> Vec<TranscriptRow> {
    windowed_rows(session, expand_all, find_hit, work_logs, None, None)
}

pub(crate) struct TranscriptPlan {
    parts: Vec<TranscriptPart>,
    work_logs: BTreeMap<WorkLogKey, (WorkLogPresentation, Arc<[usize]>)>,
    work_items: HashMap<(usize, usize), WorkPresentation>,
    default_rows: Arc<Vec<TranscriptRow>>,
    latest_active: Option<WorkLogTurn>,
}

enum TranscriptPart {
    Row(TranscriptRow),
    Work { turn: usize, key: WorkLogKey, range: Range<usize>, entries: Arc<[usize]> },
}

impl TranscriptPlan {
    pub(super) fn prepare(session: &Session, stubs: Option<&BTreeMap<usize, event_replay::TurnStub>>) -> Self {
        let _span = hisyocode_core::dlog::slow("transcript.rows.prepare");
        let mut parts = Vec::new();
        let mut work_logs = BTreeMap::new();
        let mut work_items = HashMap::new();
        transcript_parts(session, stubs, |part| {
            if let TranscriptPart::Work { key, turn, range, entries } = &part {
                let turn_data = &session.turns[*turn];
                work_logs.insert(*key, (WorkLogPresentation::from_turn(turn_data, range.clone(), entries), entries.clone()));
                work_items.extend(entries.iter().map(|&item| ((*turn, item), WorkPresentation::new(turn_data, item))));
            }
            parts.push(part);
        });
        let latest_active = session.turns.last().filter(|turn| turn.status.is_active()).map(WorkLogTurn::from);
        let mut plan = Self { parts, work_logs, work_items, default_rows: Arc::default(), latest_active };
        plan.default_rows = Arc::new(windowed_rows(session, false, None, None, stubs, Some(&plan)));
        plan
    }

    fn work_entries(&self, key: WorkLogKey) -> Option<&Arc<[usize]>> {
        self.work_logs.get(&key).map(|(_, entries)| entries)
    }

    pub(super) fn default_rows(&self, expand_all: bool, hit: Option<(u32, usize)>, logs: Option<&WorkLogs>) -> Option<Arc<Vec<TranscriptRow>>> {
        (!expand_all && hit.is_none() && logs.is_none_or(|logs| {
            logs.choices.is_empty() && (logs.auto_open.is_none() || logs.auto_open == self.latest_active)
        })).then(|| self.default_rows.clone())
    }
}

pub(super) fn windowed_rows(
    session: &Session,
    expand_all: bool,
    find_hit: Option<(u32, usize)>,
    work_logs: Option<&WorkLogs>,
    stubs: Option<&BTreeMap<usize, event_replay::TurnStub>>,
    plan: Option<&TranscriptPlan>,
) -> Vec<TranscriptRow> {
    let mut rows = Vec::new();
    let mut append = |part: &TranscriptPart| {
        let active = match part {
            TranscriptPart::Work { turn, .. } => session.turns[*turn].status.is_active(),
            TranscriptPart::Row(_) => false,
        };
        append_part(part, active, expand_all, find_hit, work_logs, &mut rows);
    };
    if let Some(plan) = plan {
        plan.parts.iter().for_each(append);
    } else {
        transcript_parts(session, stubs, |part| append(&part));
    }
    rows
}

pub(super) fn windowed_turn_rows(
    pos: usize, turn: &Turn, stub: Option<&event_replay::TurnStub>,
    expand_all: bool, find_hit: Option<(u32, usize)>, work_logs: Option<&WorkLogs>,
) -> Vec<TranscriptRow> {
    let mut rows = Vec::new();
    transcript_turn_parts(pos, turn, stub, |part| {
        append_part(&part, turn.status.is_active(), expand_all, find_hit, work_logs, &mut rows);
    });
    rows
}

fn append_part(
    part: &TranscriptPart, active: bool, expand_all: bool, find_hit: Option<(u32, usize)>,
    work_logs: Option<&WorkLogs>, rows: &mut Vec<TranscriptRow>,
) {
    match part {
        TranscriptPart::Row(row) => rows.push(row.clone()),
        TranscriptPart::Work { turn, key, range, entries } => {
            let hit = find_hit.is_some_and(|(t, i)| t == key.turn.index && entries.binary_search(&i).is_ok());
            let hidden = work_hidden(*key, entries.len(), active, hit, expand_all, work_logs);
            rows.push(TranscriptRow::WorkLog { key: *key, turn: *turn, range: range.clone(), open: hidden.is_some() });
            if let Some(hidden) = hidden {
                if hidden > 0 {
                    rows.push(TranscriptRow::WorkMore { key: *key, hidden });
                }
                rows.extend(entries[hidden..].iter().map(|&item| TranscriptRow::WorkItem(*turn, item)));
            }
        }
    }
}

fn work_hidden(
    key: WorkLogKey, count: usize, active: bool, hit: bool, expand_all: bool, logs: Option<&WorkLogs>,
) -> Option<usize> {
    let auto_open = active || logs.is_some_and(|logs| logs.auto_open == Some(key.turn));
    let state = logs.and_then(|logs| logs.choices.get(&key)).copied().unwrap_or_default();
    (hit || state.open.unwrap_or(auto_open || expand_all)).then(|| {
        if auto_open && !hit && !expand_all && !state.show_all {
            count.saturating_sub(RECENT_WORK_ENTRIES)
        } else {
            0
        }
    })
}

fn transcript_parts(
    session: &Session,
    stubs: Option<&BTreeMap<usize, event_replay::TurnStub>>,
    mut append: impl FnMut(TranscriptPart),
) {
    for (pos, turn) in session.turns.iter().enumerate() {
        transcript_turn_parts(pos, turn, stubs.and_then(|stubs| stubs.get(&pos)), &mut append);
    }
}

fn transcript_turn_parts(
    pos: usize, turn: &Turn, stub: Option<&event_replay::TurnStub>,
    mut append: impl FnMut(TranscriptPart),
) {
    if let Some(stub) = stub {
        if stub.items > stub.hook_items.as_deref().map_or(0, <[_]>::len) {
            append(TranscriptPart::Row(TranscriptRow::History(pos)));
        }
        return;
    }
    let mut block = 0;
    for segment in timeline_segments(&turn.items) {
        append(match segment {
            TimelineSegment::Item(index) => TranscriptPart::Row(TranscriptRow::Item(pos, index)),
            TimelineSegment::Attachments(range) => TranscriptPart::Row(TranscriptRow::Attachments { turn: pos, range }),
            TimelineSegment::Work(range) => {
                let key = WorkLogKey::new(turn, block);
                block += 1;
                let entries = range.clone().filter(|&index| shows_in_detail(&turn.items[index])).collect();
                TranscriptPart::Work { key, turn: pos, range, entries }
            }
        });
    }
}

pub(crate) fn render_rows(
    session: &Session,
    rows: &[TranscriptRow],
    layout: &TranscriptRows,
    find_scroll: Option<(usize, gpui::ScrollHandle)>,
    local: bool,
    expand_all: bool,
    find_hit: Option<(u32, usize)>,
    find_query: Option<&str>,
    expanded: &BTreeSet<(u32, usize)>,
    expanded_reasoning: &BTreeSet<(u32, usize, bool)>,
    markdown_cache: &std::cell::RefCell<crate::transcript_cache::MarkdownCache>,
    pending: &[crate::root::PendingPrompt],
    live_durations: Option<&LiveDurations>,
    plan: Option<&TranscriptPlan>,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    let theme = crate::theme::Theme::current();
    let mono = markdown_cache.borrow().monospace(cx);
    let markdown = crate::transcript_view::MarkdownView::new(session, theme, find_query, mono, cx);
    markdown_cache.borrow_mut().begin(ThreadKey::of(session));
    let mut body = div().debug_selector(|| "transcript-rows".into()).flex().flex_col().flex_shrink_0().w_full().min_w_0();
    for (position, row) in rows.iter().enumerate() {
        let content = match row {
            TranscriptRow::Item(turn_index, index) => {
                let turn = &session.turns[*turn_index];
                let index = *index;
                let item = &turn.items[index];
                let key = (turn.index, index);
                let (document, attachments) = match item {
                    TurnItem::AssistantMessage { text } => (
                        markdown_cache.borrow_mut().document(key, text, false), None,
                    ),
                    TurnItem::UserMessage { text } => {
                        let mut cache = markdown_cache.borrow_mut();
                        let document = cache.document(key, text, session.agent == AgentKind::Claude);
                        let attachments = cache.attachments(
                            key, AttachmentContext::of(session, local), adjacent_attachments(turn, index),
                            true,
                        );
                        (document, attachments)
                    }
                    _ => (None, None),
                };
                append_turn_item(div(), turn.index, index, item, attachments.as_deref().unwrap_or_default(),
                    theme, find_hit == Some(key), find_query, expanded, layout.turns[*turn_index].interrupted == Some(index),
                    session, &markdown, document.as_deref(), false, cx)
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
                div().debug_selector(|| "pending-user-message".into()).child(append_turn_item(
                    div(), u32::MAX, *id, &prompt.item, &attachments, theme, false, None,
                    expanded, false, session, &markdown, document.as_deref(), true, cx,
                ))
            }
            TranscriptRow::Attachments { turn, range } => {
                let turn_obj = &session.turns[*turn];
                let paths: Vec<PathBuf> = turn_obj.items[range.clone()]
                    .iter()
                    .filter_map(|item| match item {
                        TurnItem::Attachment { path } => Some(path.clone()),
                        _ => None,
                    })
                    .collect();
                let attachments = markdown_cache.borrow_mut().attachments(
                    (turn_obj.index, range.start), AttachmentContext::of(session, local), paths, false,
                );
                let attachments = attachments.as_deref().unwrap_or_default();
                div().child(message_bubble(
                    true,
                    attachments.len() <= 1,
                    speaker_row("あなた", None, turn_obj.index, range.start, false, theme, cx),
                    render_attachments(turn_obj.index, range.start, attachments, theme, cx),
                    theme,
                    false,
                ))
            }
            TranscriptRow::WorkLog { key, open, .. } => {
                let presentation = plan.and_then(|plan| plan.work_logs.get(key)).map(|(header, _)| header)
                    .or_else(|| layout.work_header(key)).expect("work log presentation");
                div().child(work_log_header(*key, presentation, *open, theme, live_durations, cx))
            }
            TranscriptRow::WorkMore { key, hidden } => {
                let key = *key;
                div().pl_3().child(disclosure(
                    format!("work-log-more-{}", key.element_id()), false, "",
                    format!("さらに {hidden} 件"), String::new(), theme.fg[1], theme, cx,
                    move |root| root.show_all_work_log_entries(key),
                ))
            }
            TranscriptRow::History(_) => unreachable!("history placeholders are rendered by the virtual list"),
            TranscriptRow::WorkItem(turn_index, index) => {
                let turn = &session.turns[*turn_index];
                let on_demand;
                let presentation = if let Some(presentation) = plan.and_then(|plan| plan.work_items.get(&(*turn_index, *index))) {
                    presentation
                } else {
                    on_demand = WorkPresentation::new(turn, *index);
                    &on_demand
                };
                let index = *index;
                let key = (turn.index, index);
                let hit = find_hit == Some(key);
                div().pl_3().child(match presentation {
                    WorkPresentation::Reasoning { closed_title } => reasoning_block(turn, index, closed_title, hit,
                        find_query, expand_all, expanded_reasoning, theme, cx),
                    WorkPresentation::Tool(tool) => {
                        let open = hit || (expand_all ^ expanded.contains(&key));
                        tool_row(turn, index, tool, (open, hit), find_query, theme, cx)
                    }
                })
            }
        };
        let scroll = find_scroll.as_ref().filter(|(row, _)| *row == position)
            .map(|(_, scroll)| scroll.clone());
        body = body.child(content.w_full().min_w_0()
            .when(position > 0, |content| content.pt(row.gap_before()))
            .when_some(scroll, |content, scroll| {
                let view = cx.entity_id();
                content.relative().child(gpui::canvas(|_, _, _| (), move |bounds, (), _, cx| {
                    let offset = scroll.offset();
                    let y = (scroll.bounds().top() - bounds.top() + offset.y)
                        .clamp(-scroll.max_offset().height, px(0.));
                    if y != offset.y {
                        scroll.set_offset(gpui::point(offset.x, y));
                        // Paint uses the offset captured in prepaint.
                        cx.defer(move |cx| cx.notify(view));
                    }
                }).absolute().inset_0())
            }));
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

fn append_turn_item<E: ParentElement>(
    body: E,
    turn: u32,
    item_index: usize,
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
    cx: &mut Context<crate::root::RootView>,
) -> E {
    match item {
        TurnItem::UserMessage { text } | TurnItem::AssistantMessage { text } => {
            let mine = matches!(item, TurnItem::UserMessage { .. });
            let key = (turn, item_index);
            if let Some((summary, decoded)) = message.and_then(|model| model.system_note.as_ref()) {
                let expanded = hit || expanded.contains(&key);
                return body.child(div().w_full().min_w_0()
                    .child(disclosure(format!("system-note-{turn}-{item_index}"), expanded, "", summary.clone(),
                        String::new(), theme.fg[2], theme, cx, move |root| root.toggle_tool(turn, item_index)))
                    .when(expanded, |note| note.child(div().pl_4().text_color(rgb(theme.fg[1]))
                        .child(stacked_text(decoded, theme, find_query)))));
            }
            let speaker = match (mine, interrupted) {
                (true, true) => "あなた · 中断",
                (true, false) => "あなた",
                (false, true) => "アシスタント · 中断",
                (false, false) => "アシスタント",
            };
            let preview = message.is_none().then(|| crate::transcript_cache::plain_preview(text)).flatten();
            let message = message.or(preview.as_ref());
            let short = attachments.len() <= 1 && message.is_some_and(|message| message.short);
            // 会話を巻き戻す公式の手順があるプロバイダーだけ「ここから編集」を出す。
            let editable = mine && !pending && !session.id.0.starts_with('@')
                && hisyocode_core::rollback::official_method(runtime_name(&session.agent)).is_some();
            let source = message.filter(|m| m.source.as_ref() == text)
                .map_or_else(|| Arc::<str>::from(text.as_str()), |m| m.source.clone());
            let plain = message.map_or_else(|| source.clone(), |m| m.document.plain.clone());
            let selection = markdown.selection(key, plain, source, cx);
            let rendered = message.map_or_else(div, |m| markdown.render(&m.document, key, short, &selection, cx));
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
                speaker_row(speaker, message.map(|m| m.source.clone()), turn, item_index, editable, theme, cx),
                mark_hit(content, hit, theme),
                theme,
                pending,
            );
            body.child(selection.with_context_menu(bubble, None))
        }
        other => match item_text(other) {
            Some(text) => body.child(mark_hit(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(if matches!(other, TurnItem::Error { .. }) {
                        theme.danger
                    } else {
                        theme.fg[1]
                    }))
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
    header: gpui::Div,
    content: gpui::Div,
    theme: crate::theme::Theme,
    pending: bool,
) -> gpui::Div {
    let bubble = div()
        .flex()
        .flex_col()
        .gap(crate::theme::SP_1)
        .max_w(gpui::relative(if mine { 0.88 } else { 1. }))
        .min_w(px(0.))
        // 長い発言は幅を決めてから折り返す（縮む箱のままだと高さを狭い幅で測ってしまう）。
        .when(!short || !mine, |bubble| bubble.w(gpui::relative(if mine { 0.88 } else { 1. })))
        .px(crate::theme::SP_3)
        .py(crate::theme::SP_2)
        .rounded(crate::theme::R_MD)
        .text_size(crate::theme::TEXT_BASE)
        .line_height(gpui::relative(1.55))
        .child(header)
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
        bubble.px(px(0.))
    };
    div()
        .flex()
        .w_full()
        .min_w(px(0.))
        .when(mine, |row| row.justify_end())
        .child(bubble)
}

#[derive(Debug, PartialEq, Eq)]
enum TimelineSegment {
    Item(usize),
    Attachments(Range<usize>),
    Work(Range<usize>),
}

fn is_work(item: &TurnItem) -> bool {
    tool_view::is_tool(item) || matches!(item, TurnItem::Reasoning { .. })
}

fn is_attachment(item: &TurnItem) -> bool {
    matches!(item, TurnItem::Attachment { .. })
}

fn timeline_segments(items: &[TurnItem]) -> impl Iterator<Item = TimelineSegment> + '_ {
    let mut items = items.iter().enumerate()
        .filter(|(_, item)| is_work(item) || shows_in_detail(item) || is_attachment(item))
        .peekable();
    let mut prev_user = false;
    std::iter::from_fn(move || loop {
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
            return Some(TimelineSegment::Item(first));
        }
        prev_user = false;
        let mut last = first;
        let mut visible = shows_in_detail(item);
        while let Some((index, item)) = items.next_if(|(_, item)| is_work(item)) {
            last = index;
            visible |= shows_in_detail(item);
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
                    .child(gpui::img(file_path.clone()).size_full().object_fit(gpui::ObjectFit::Contain))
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct WorkLogTurn {
    index: u32,
    started_at: Option<hisyocode_core::session::Timestamp>,
}

impl From<&Turn> for WorkLogTurn {
    fn from(turn: &Turn) -> Self {
        Self { index: turn.index, started_at: turn.started_at }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct WorkLogKey {
    turn: WorkLogTurn,
    // 先頭にユーザー発言や添付が補われても、作業ブロックの順番は同じ。
    block: usize,
}

impl WorkLogKey {
    pub(crate) fn new(turn: &Turn, block: usize) -> Self {
        Self { turn: turn.into(), block }
    }

    fn element_id(self) -> String {
        format!("{}-{}", self.turn.index, self.block)
    }
}

#[derive(Default)]
pub(crate) struct WorkLogs {
    auto_open: Option<WorkLogTurn>,
    pub(crate) choices: BTreeMap<WorkLogKey, WorkLogExpansion>,
}

impl WorkLogs {
    pub(crate) fn observe_latest(&mut self, turn: WorkLogTurn, active: bool) {
        self.auto_open = (active || self.auto_open == Some(turn)).then_some(turn);
    }
}

const RECENT_WORK_ENTRIES: usize = 4;

fn work_log_header_label(tools: usize, thoughts: usize) -> String {
    let mut parts = vec!["作業".to_owned()];
    if tools > 0 {
        parts.push(format!("ツール {tools} 件"));
    }
    if thoughts > 0 {
        parts.push(format!("思考 {thoughts} 件"));
    }
    parts.join(" · ")
}

struct WorkLogPresentation {
    title: String,
    summary: String,
    failed: bool,
    running_since: Option<u64>,
}

impl WorkLogPresentation {
    fn from_turn(turn: &Turn, range: Range<usize>, entries: &[usize]) -> Self {
        let active = turn.status.is_active();
        let mut tools = 0;
        let mut failed = 0;
        for &index in entries {
            if tool_view::is_tool(&turn.items[index]) {
                tools += 1;
                failed += usize::from(matches!(tool_status_in_turn(turn, index),
                    Some(CommandStatus::Failed(_) | CommandStatus::Rejected)));
            }
        }
        let thoughts = entries.len() - tools;
        let mut title = work_log_header_label(tools, thoughts);
        if active {
            let activity = match &turn.items[*entries.last().expect("visible work entry")] {
                TurnItem::Reasoning { .. } => Some("考え中".to_owned()),
                _ => tool_view::current_activity(turn, range).map(|activity| activity.label(true)),
            };
            if let Some(activity) = activity {
                title.push_str(" · ");
                title.push_str(&activity);
            }
        }
        let mut summary = Vec::new();
        if failed > 0 {
            summary.push(format!("失敗 {failed} 件"));
        }
        if let Some((start, end)) = turn.started_at.zip(turn.completed_at) {
            summary.push(tool_view::elapsed_text(start, end));
        }
        Self {
            title, summary: summary.join(" · "), failed: failed > 0,
            running_since: turn.started_at.filter(|_| active && turn.completed_at.is_none()),
        }
    }
}

fn work_log_header(
    key: WorkLogKey,
    presentation: &WorkLogPresentation,
    open: bool,
    theme: crate::theme::Theme,
    live_durations: Option<&LiveDurations>,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Stateful<gpui::Div> {
    let color = if presentation.failed { theme.danger } else { theme.fg[1] };
    disclosure(
        format!("work-log-{}", key.element_id()), open, "", presentation.title.clone(), presentation.summary.clone(),
        color, theme, cx,
        move |root| root.toggle_work_log(key, open),
    )
    .when_some(presentation.running_since, |row, start| {
        row.child(div().flex().items_center().gap_1().flex_shrink_0().text_color(rgb(color))
            .when(presentation.failed, |summary| summary.child("·"))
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
            format!("reasoning-{}-{index}", turn.index), open, "", title, String::new(),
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

pub(crate) fn session_activity(session: &Session) -> Option<tool_view::Activity<'_>> {
    let turn = session.turns.last().filter(|turn| turn.status.is_active())?;
    tool_view::current_activity(turn, 0..turn.items.len())
}

pub(crate) fn active_turn_start(session: &Session) -> Option<u64> {
    session.turns.last().filter(|turn| turn.status.is_active())?.started_at
}

fn tool_kind(item: &TurnItem) -> Option<(&'static str, &'static str)> {
    match item {
        TurnItem::Command { .. } => Some((">_", "コマンド")),
        TurnItem::FileChange { .. } => Some(("±", "ファイル")),
        TurnItem::McpCall { .. } => Some(("◇", "MCP")),
        TurnItem::OtherTool { .. } => Some(("·", "ツール")),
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
    fn new(turn: &Turn, index: usize) -> Self {
        if let TurnItem::Reasoning { text } = &turn.items[index] {
            let heading = reasoning_block_heading(turn.status.is_active());
            Self::Reasoning { closed_title: format!("{heading} · {}", tool_view::reasoning_preview(text)) }
        } else {
            Self::Tool(ToolPresentation::new(turn, index))
        }
    }
}

struct ToolPresentation {
    icon: &'static str,
    title: String,
    preview: String,
    summary: String,
    tone: crate::theme::StatusTone,
}

impl ToolPresentation {
    fn new(turn: &Turn, index: usize) -> Self {
        use crate::theme::StatusTone;
        let item = &turn.items[index];
        let status = tool_status_in_turn(turn, index);
        let (icon, kind) = tool_kind(item).expect("tool row");
        let (label, tone) = match status.as_ref() {
            Some(CommandStatus::Running) => ("実行中".into(), StatusTone::Running),
            Some(CommandStatus::Exited(_) | CommandStatus::Succeeded) => ("成功".into(), StatusTone::Idle),
            Some(CommandStatus::Failed(Some(code))) => (format!("失敗（{code}）"), StatusTone::Error),
            Some(CommandStatus::Failed(None)) => ("失敗".into(), StatusTone::Error),
            Some(CommandStatus::Rejected) => ("拒否".into(), StatusTone::Error),
            Some(CommandStatus::Unknown) | None => (String::new(), StatusTone::Idle),
        };
        let title = match item {
            TurnItem::Command { command, .. } => command.clone(),
            _ => item_text(item).unwrap_or_default(),
        };
        let summary = match tool_output(item) {
            Some(text) if label.is_empty() => format!("{} 行", text.lines().count()),
            Some(text) => format!("{label} · {} 行", text.lines().count()),
            None => label,
        };
        let first_line = title.lines().next().filter(|line| !line.is_empty()).unwrap_or(kind);
        let preview = if title.lines().nth(1).is_some() { format!("{first_line}…") } else { first_line.to_owned() };
        Self { icon, title, preview, summary, tone }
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
    let turn = turn.index;
    let color = match tool.tone {
        StatusTone::Running => theme.info,
        StatusTone::Error => theme.danger,
        _ => theme.fg[1],
    };
    let mut row = div().flex().flex_col().gap_1().w_full().min_w_0().rounded(crate::theme::R_SM)
        .bg(rgb(theme.log))
        .child(disclosure(
            format!("tool-toggle-{turn}-{index}"), open, tool.icon, tool.preview.clone(), tool.summary.clone(), color, theme, cx,
            move |root| root.toggle_tool(turn, index),
        ));
    if open {
        row = row.child(code_block(format!("tool-command-{turn}-{index}"), None, &tool.title, theme, find_query));
        if let Some(output) = tool_output(item).filter(|output| !output.is_empty()) {
            row = row.child(code_block(format!("tool-output-{turn}-{index}"), None, output, theme, find_query));
        }
    }
    mark_hit(row, hit, theme)
}

fn disclosure(
    id: String,
    open: bool,
    icon: &'static str,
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
        else if icon.is_empty() { "system-note" } else { "tool-row" };
    div().id(SharedString::from(id))
        .debug_selector(move || selector.into())
        .key_context("tool-disclosure")
        .tab_index(0)
        .cursor_pointer()
        .flex().items_center().gap_2().w_full().min_w_0()
        .px(crate::theme::SP_2_5).py(crate::theme::SP_1)
        .rounded(crate::theme::R_SM)
        .text_size(crate::theme::TEXT_XS)
        .text_color(rgb(theme.fg[1]))
        .hover(move |style| style.bg(rgb(theme.bg[2])))
        .focus(move |style| {
            style.bg(rgb(theme.bg[2])).text_color(rgb(theme.accent)).text_size(crate::theme::TEXT_XS)
        })
        .child(div().flex_shrink_0().child(if open { "▾" } else { "▸" }))
        .when(!icon.is_empty(), |row| row.child(div().flex_shrink_0().child(icon)))
        .child(crate::theme::single_line(title).flex_1())
        .when(!summary.is_empty(), |row| row.child(div().flex_shrink_0().whitespace_nowrap()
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

fn speaker_row(
    label: &str,
    cited: Option<std::sync::Arc<str>>,
    turn: u32,
    item_index: usize,
    editable: bool,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .w_full()
        .min_w(px(0.))
        .text_size(crate::theme::TEXT_MICRO)
        .child(speaker_label(label, theme))
        .when(editable, |row| row.child(div().id(SharedString::from(format!("edit-from-{turn}-{item_index}")))
            .flex_shrink_0().cursor_pointer().text_color(rgb(theme.fg[2]))
            .hover(|style| style.text_color(rgb(theme.fg[0])))
            .child("ここから編集")
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.edit_from_turn(turn).err();
                cx.notify();
            }))))
        .when_some(cited, |row, cited| row.child(
            div()
                .id(SharedString::from(format!("cite-{turn}-{item_index}")))
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_color(rgb(theme.fg[2]))
                .hover(|style| style.text_color(rgb(theme.fg[0])))
                .child(SharedString::from("引用"))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.composer.cite(&hisyocode_core::scan::decode_message_entities(&cited));
                    this.focus = crate::root::Focus::Composer;
                    cx.notify();
                })),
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


fn speaker_label(label: &str, theme: crate::theme::Theme) -> gpui::Div {
    div()
        .flex_1()
        .min_w(px(0.))
        .whitespace_nowrap()
        .text_color(rgb(theme.fg[2]))
        .child(SharedString::from(label.to_string()))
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
    let mut scroll = div().id(SharedString::from(id))
        .debug_selector(|| "transcript-code".into())
        .flex().w_full().min_w_0()
        .overflow_x_scroll();
    scroll.style().restrict_scroll_to_axis = Some(true);
    block.child(scroll.child(
        div().id("code-text").debug_selector(|| "transcript-code-text".into())
            .flex().flex_col().flex_shrink_0().min_w(gpui::relative(1.)).px_3().py_2()
            .children(text.split('\n').map(|line| {
                highlight_line(line, theme, find_query).whitespace_nowrap().w_auto()
            })),
    ))
}

/// 会話の本文に出すか。計画は計画カード側だけに出す（本文と二重にしない）。
pub fn shows_in_detail(item: &TurnItem) -> bool {
    match item {
        TurnItem::Reasoning { text } => !text.trim().is_empty(),
        TurnItem::Plan { .. } | TurnItem::Subagent { .. } | TurnItem::ProviderSubagent(_)
        | TurnItem::Attachment { .. } | TurnItem::Hook(_) | TurnItem::HookContext(_) => false,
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
        TurnItem::McpCall { server, tool } => Some(format!("{server} / {tool}")),
        TurnItem::OtherTool { name } => Some(name.clone()),
        TurnItem::Subagent { .. } | TurnItem::ProviderSubagent(_) | TurnItem::Attachment { .. }
        | TurnItem::Hook(_) | TurnItem::HookContext(_) => None,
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
    match agent {
        AgentKind::Codex => "codex",
        AgentKind::Claude => "claude",
        AgentKind::Cursor => "cursor",
        AgentKind::Grok => "grok",
        AgentKind::OpenCode => "opencode",
        AgentKind::Devin => "devin",
        AgentKind::Other(name) => name,
    }
}

pub fn agent_label(kind: &AgentKind) -> String {
    match kind {
        AgentKind::Codex => "Codex".into(),
        AgentKind::Claude => "Claude".into(),
        AgentKind::Cursor => "Cursor".into(),
        AgentKind::Grok => "Grok".into(),
        AgentKind::OpenCode => "OpenCode".into(),
        AgentKind::Devin => "Devin".into(),
        AgentKind::Other(name) => crate::live::provider_label(name).to_owned(),
    }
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
            Self::Attention(_) => "要対応",
            Self::Running => "実行中",
            Self::Completed => "完了",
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

pub(crate) fn thread_tree(sessions: &[Session], visible: &BTreeSet<ThreadKey>) -> (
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
            .and_then(|id| ids.get(id));
        let Some(parent) = parent.filter(|key| visible.contains(*key)) else { continue };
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

pub(crate) const STATUS_SLOT: gpui::Rems = crate::theme::text_units(54.);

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
    use hisyocode_core::usage::format_exact_tokens;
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
        parts.push(format!("入力 {}", format_exact_tokens(usage.input)));
    }
    if usage.cached_input != 0 {
        parts.push(format!("キャッシュ読込 {}", format_exact_tokens(usage.cached_input)));
    }
    if usage.cache_write != 0 {
        parts.push(format!("キャッシュ書込 {}", format_exact_tokens(usage.cache_write)));
    }
    if usage.output != 0 {
        parts.push(format!("出力 {}", format_exact_tokens(usage.output)));
    }
    if usage.reasoning != 0 {
        parts.push(format!("推論 {}", format_exact_tokens(usage.reasoning)));
    }
    parts.join("・")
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
                "{} {}  今回のみ / このセッションで許可 / 拒否",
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
        let (_, children) = thread_tree(&self.sessions, &sessions.keys().cloned().collect());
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
                        .child(format!("{} · {}", repo_label(session), agent_label(&session.agent)))))
                .child(status_badge(status, theme))
        }))
    }
}

#[cfg(test)]
mod tool_filter_tests {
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
            let count = transcript_rows(&session, false, None, None).len();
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
            let rows = windowed_rows(&detail.0, false, None, None, Some(&detail.1), None);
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
            reported_usage: Vec::new(),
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
    fn work_log_header_and_reasoning_heading_omit_zero_counts() {
        assert_eq!(work_log_header_label(2, 0), "作業 · ツール 2 件");
        assert_eq!(work_log_header_label(0, 3), "作業 · 思考 3 件");
        assert_eq!(work_log_header_label(2, 3), "作業 · ツール 2 件 · 思考 3 件");
        assert_eq!(work_log_header_label(0, 0), "作業");
        assert_eq!(reasoning_block_heading(true), "考え中");
        assert_eq!(reasoning_block_heading(false), "思考");
    }
}
