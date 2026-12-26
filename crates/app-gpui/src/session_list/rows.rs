use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptRow {
    Item(usize, usize),
    JoinedAssistant { turn: usize, first: usize, last: usize },
    Pending(usize),
    Attachments { turn: usize, range: Range<usize> },
    WorkLog { key: WorkLogKey, turn: usize, range: Range<usize>, open: bool },
    WorkMore { key: WorkLogKey, turn: usize, hidden: usize },
    WorkImages { key: WorkLogKey, turn: usize, range: Range<usize>, slots: Vec<crate::transcript::image::ThumbnailSlot> },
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

    pub(crate) fn is_navigation_anchor(&self, session: &Session) -> bool {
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
    pub(super) parts: Vec<TranscriptPart>,
    pub(super) work_logs: BTreeMap<WorkLogKey, WorkLogPresentation>,
    pub(super) work_items: HashMap<(usize, usize), std::sync::OnceLock<WorkPresentation>>,
    pub(super) default_rows: [std::sync::OnceLock<Arc<Vec<TranscriptRow>>>; 3],
    pub(super) active_work_logs: BTreeSet<WorkLogKey>,
}

pub(super) enum TranscriptPart {
    Row(TranscriptRow),
    Work { turn: usize, key: WorkLogKey, range: Range<usize>, entries: Vec<(usize, WorkLogKey)> },
}

impl TranscriptPlan {
    pub(crate) fn prepare(session: &Session, stubs: Option<&BTreeMap<usize, event_replay::TurnStub>>) -> Self {
        let _span = hisyocode_core::dlog::slow("transcript.rows.prepare");
        let mut parts = Vec::new();
        let mut work_logs = BTreeMap::new();
        let mut work_items = HashMap::new();
        let mut active_work_logs = BTreeSet::new();
        transcript_parts(session, stubs, |part| {
            if let TranscriptPart::Work { key, turn, range, entries } = &part {
                let turn_data = &session.turns[*turn];
                work_logs.insert(*key, WorkLogPresentation::from_turn(turn_data, range.clone(), entries.iter().map(|&(item, _)| item)));
                work_items.extend(entries.iter().map(|&(item, _)| ((*turn, item), std::sync::OnceLock::new())));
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
    pub(crate) fn prepare_rows(&self, session: &Session, previous: Option<&PreparedRows>) -> PreparedRows {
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
    pub(crate) fn measure_images(&self, session: &Session, rows: &PreparedRows, previous: Option<&ImageSizes>) -> ImageSizes {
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
            crate::transcript::view::image_groups(&message.document.blocks, key, &mut 0, &mut |id, images| sizes.measure(id, images));
        }
        sizes
    }

    pub(crate) fn default_rows(&self, session: &Session, mode: TranscriptDetail, hit: Option<(u32, usize)>, logs: Option<&WorkLogs>) -> Option<Arc<Vec<TranscriptRow>>> {
        (hit.is_none() && logs.is_none_or(|logs| {
            logs.choices.is_empty() && logs.auto_open.is_subset(&self.active_work_logs)
        })).then(|| self.default_rows[mode as usize].get_or_init(||
            Arc::new(windowed_rows(session, mode, None, None, None, Some(self)))
        ).clone())
    }
}

pub(crate) fn windowed_rows(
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
            let slots = work_image_slots(&session.turns[*turn].items[range.clone()]);
            if !slots.is_empty() {
                rows.push(TranscriptRow::WorkImages { key: *key, turn: *turn, range: range.clone(), slots });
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

fn work_image_slots(items: &[TurnItem]) -> Vec<crate::transcript::image::ThumbnailSlot> {
    use crate::transcript::image::ThumbnailSlot;
    let mut slots = Vec::new();
    for item in items {
        if let TurnItem::OutputImages { images, tool: true } = item {
            if images.is_empty() {
                slots.push(ThumbnailSlot::Pending);
            } else {
                slots.extend(images.iter().map(crate::transcript::image::thumbnail_slot));
            }
        }
    }
    slots
}

#[cfg(test)]
mod image_slot_tests {
    use super::*;
    use crate::transcript::image::ThumbnailSlot as Slot;
    use hisyocode_core::session::conversation_image::ImageSource;

    fn reference(path: &str) -> ConversationImage {
        ConversationImage { label: path.into(), source: ImageSource::Reference(path.into()) }
    }

    fn embedded(width: u32, height: u32) -> ConversationImage {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let mut header = *b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\0\0\0\0\0";
        header[16..20].copy_from_slice(&width.to_be_bytes());
        header[20..24].copy_from_slice(&height.to_be_bytes());
        ConversationImage { label: "image.png".into(), source: ImageSource::Base64(STANDARD.encode(header).into()) }
    }

    #[test]
    fn image_slots_preserve_mixed_order_and_reference_rehydration() {
        let ready = reference("/tmp/ready.png");
        let waiting = [
            TurnItem::OutputImages { images: Vec::new(), tool: true },
            TurnItem::OutputImages { images: vec![ready.clone()], tool: true },
        ];
        assert_eq!(work_image_slots(&waiting).as_slice(), &[Slot::Pending, Slot::Reference]);

        let restored = [
            TurnItem::OutputImages { images: vec![embedded(640, 320)], tool: true },
            TurnItem::OutputImages { images: vec![ready], tool: true },
        ];
        assert_eq!(work_image_slots(&restored).as_slice(), &[Slot::Embedded(Some((640, 320))), Slot::Reference]);
        assert_ne!(work_image_slots(&waiting), work_image_slots(&restored));
    }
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

pub(super) fn turn_parts(turn_index: usize, turn: &Turn) -> impl Iterator<Item = TranscriptPart> + '_ {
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

pub(crate) fn first_assistant_message(turn: &Turn, index: usize) -> bool {
    matches!(turn.items[index], TurnItem::AssistantMessage { .. })
        && !turn.items[..index].iter().any(|item| matches!(item, TurnItem::AssistantMessage { .. }))
}
