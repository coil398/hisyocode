use super::*;

#[derive(Clone, Copy, Default)]
pub(crate) struct WorkLogExpansion {
    pub(crate) open: Option<bool>,
    pub(crate) show_all: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum WorkLogTurn {
    Event(u64),
    Imported(u32, Option<hisyocode_core::session::Timestamp>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum WorkItemId {
    Event(u64, usize),
    Imported(u64, usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct WorkLogKey {
    pub(super) turn: WorkLogTurn,
    pub(super) start: WorkItemId,
}

impl WorkLogKey {
    pub(super) fn element_id(self) -> String {
        format!("{:?}-{:?}", self.turn, self.start)
    }

    #[cfg(test)]
    pub(crate) fn at_item(turn: &Turn, index: usize) -> Self {
        work_item_keys(turn).find(|&(item, _)| item == index).unwrap().1
    }
}

pub(super) fn work_item_keys(turn: &Turn) -> impl Iterator<Item = (usize, WorkLogKey)> + '_ {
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
    pub(crate) auto_open: BTreeSet<WorkLogKey>,
    pub(crate) choices: BTreeMap<WorkLogKey, WorkLogExpansion>,
}

pub(crate) fn unobserved_work_logs(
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

pub(super) const RECENT_WORK_ENTRIES: usize = 4;

pub(super) struct WorkLogPresentation {
    pub(super) title: String,
    pub(super) tools_title: Option<String>,
    pub(super) elapsed: String,
    pub(super) running_since: Option<u64>,
}

impl WorkLogPresentation {
    pub(super) fn from_turn(turn: &Turn, range: Range<usize>, entries: impl IntoIterator<Item = usize>) -> Self {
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

pub(super) fn work_log_header(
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

pub(super) fn reasoning_block_heading(active: bool) -> &'static str {
    if active { "考え中" } else { "思考" }
}

pub(super) fn reasoning_block(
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
    session.turns.last().and_then(hisyocode_core::session::tool_view::sleeping_since)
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

pub(super) fn command_status_in_turn(item: &TurnItem, turn_status: &TurnStatus) -> Option<CommandStatus> {
    let TurnItem::Command { exit_code, end, .. } = item else { return None };
    let status = hisyocode_core::session::tool_view::command_status(*exit_code, *end);
    Some(match status {
        CommandStatus::Running if !turn_status.is_active() => CommandStatus::Unknown,
        status => status,
    })
}

pub(crate) fn tool_status_in_turn(turn: &Turn, index: usize) -> Option<CommandStatus> {
    use hisyocode_core::agent::ItemOutcome;
    command_status_in_turn(&turn.items[index], &turn.status).or_else(|| {
        match turn.tool_updates.get(&index)?.outcome? {
            ItemOutcome::Failed => Some(CommandStatus::Failed(None)),
            ItemOutcome::Rejected => Some(CommandStatus::Rejected),
        }
    })
}

pub(super) enum WorkPresentation {
    Reasoning { closed_title: String },
    Tool(ToolPresentation),
}

impl WorkPresentation {
    pub(super) fn new(turn: &Turn, index: usize, cwd: Option<&Path>) -> Self {
        if let TurnItem::Reasoning { text } = &turn.items[index] {
            let heading = reasoning_block_heading(turn.status.is_active());
            Self::Reasoning { closed_title: format!("{heading} · {}", tool_view::reasoning_preview(text)) }
        } else {
            Self::Tool(ToolPresentation::new(turn, index, cwd))
        }
    }
}

pub(super) struct ToolPresentation {
    pub(super) icon: crate::ui::Icon,
    pub(super) activity: tool_view::Activity,
    pub(super) summary: String,
    pub(super) tone: crate::theme::StatusTone,
}

impl ToolPresentation {
    pub(super) fn new(turn: &Turn, index: usize, cwd: Option<&Path>) -> Self {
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
