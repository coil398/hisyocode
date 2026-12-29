use super::*;

pub(super) fn item_parts<'a>(kind: &ItemKind, text: &'a str) -> impl Iterator<Item = &'a str> {
    let (first, remaining) = if matches!(kind, ItemKind::FileChange) {
        text.split_once('\n').unwrap_or((text, ""))
    } else {
        (text, "")
    };
    std::iter::once(first).chain(remaining.lines())
}

pub(super) fn conflicts_with_text_kind(kind: &ItemKind, entry: &TurnItem) -> bool {
    matches!(
        (kind, entry),
        (ItemKind::AgentMessage, TurnItem::Reasoning { .. } | TurnItem::UserMessage { .. })
            | (ItemKind::Reasoning, TurnItem::AssistantMessage { .. } | TurnItem::UserMessage { .. })
            | (ItemKind::UserMessage, TurnItem::AssistantMessage { .. } | TurnItem::Reasoning { .. })
    )
}

/// Claude Code sends the notes it writes to the user between tool calls as thinking blocks with
/// text. Its actual reasoning arrives empty.
pub(super) fn is_claude_note(item_id: &str) -> bool {
    item_id.starts_with("msg_") && item_id.ends_with("-thinking")
}

/// The kind an item is shown as: a note from Claude is a reply.
pub(super) fn shown_kind<'a>(kind: &'a ItemKind, item_id: &str, text: &str) -> &'a ItemKind {
    if matches!(kind, ItemKind::Reasoning) && is_claude_note(item_id) && !text.trim().is_empty() {
        &ItemKind::AgentMessage
    } else {
        kind
    }
}

pub(super) fn shown_stream(stream: DeltaStream, item_id: &str) -> DeltaStream {
    if stream == DeltaStream::Reasoning && is_claude_note(item_id) { DeltaStream::Message } else { stream }
}

pub(super) fn separates_stream(agent: &AgentKind, stream: DeltaStream, entry: &TurnItem) -> bool {
    // Codex can start a background tool between chunks of the same reply.
    let codex_reply = *agent == AgentKind::Codex && stream == DeltaStream::Message;
    (!codex_reply && crate::session::tool_view::is_tool(entry))
        || match entry {
            TurnItem::UserMessage { .. } => stream != DeltaStream::UserMessage,
            TurnItem::AssistantMessage { .. } => stream != DeltaStream::Message,
            TurnItem::Reasoning { .. } => stream != DeltaStream::Reasoning,
            TurnItem::Notice { .. }
            | TurnItem::Error { .. }
            | TurnItem::Attachment { .. }
            | TurnItem::OutputImages { .. } => true,
            TurnItem::Hook(run) if run.continuation().is_some() => true,
            _ => false,
        }
}

pub(super) fn strip_stream_prefix<'a>(turn: &Turn, mut text: &'a str, prefix: Option<&[usize]>) -> &'a str {
    // A final snapshot can repeat text already displayed before a tool or intervening message.
    for &part in prefix.unwrap_or_default() {
        match &turn.items[part] {
            TurnItem::Reasoning { text: previous }
            | TurnItem::AssistantMessage { text: previous }
            | TurnItem::UserMessage { text: previous } => {
                text = text.strip_prefix(previous.as_str()).unwrap_or("");
            }
            _ => {}
        }
    }
    text
}

pub(super) fn item_slot(turn: &Turn, items: &mut BTreeMap<String, (usize, usize)>, id: &str, pos: usize) -> usize {
    if let Some(&(_, slot)) = items.get(id).filter(|&&(turn_pos, slot)| turn_pos == pos && slot < turn.items.len()) {
        return slot;
    }
    let slot = turn.items.len();
    if !id.is_empty() {
        items.insert(id.to_owned(), (pos, slot));
    }
    slot
}

const REASONING_ITEM_PREFIX: &str = "reasoning:";

pub(super) fn reasoning_item_key(id: &str) -> Cow<'_, str> {
    if id.is_empty() || id == "legacy-claude-thought" {
        Cow::Borrowed(id)
    } else {
        Cow::Owned(format!("{REASONING_ITEM_PREFIX}{id}"))
    }
}

pub(super) fn claude_provider_item(id: &str) -> bool {
    let id = id.strip_prefix(REASONING_ITEM_PREFIX).unwrap_or(id);
    id.starts_with("msg_") || id.starts_with("toolu_") || id.starts_with(crate::agent::SEND_ITEM_PREFIX)
}

pub(super) fn replayed_claude_item(
    items: &BTreeMap<String, (usize, usize)>, turns: &[Turn],
    turn_index: &BTreeMap<String, usize>, item_id: &str, turn_id: &str,
) -> bool {
    claude_provider_item(item_id) && items.get(item_id).is_some_and(|&(owner, _)| {
        turn_index.get(turn_id) != Some(&owner) || !turns[owner].status.is_active()
    })
}

pub(super) fn apply_item_content(turn: &mut Turn, slot: usize, kind: &ItemKind, text: &str,
    update: (ItemPhase, Option<i32>, Option<ItemOutcome>), (index, at): (usize, Timestamp),
) {
    let (phase, exit_code, outcome) = update;
    if let Some(item) = turn.items.get_mut(slot) {
        update_item(item, kind, text, phase, exit_code, outcome);
    } else {
        turn.items.push(new_item(kind, text, phase, exit_code, outcome));
    }
    turn.record_item_time(slot, at);
    if let TurnItem::Command { context, .. } = &mut turn.items[slot] {
        if phase != ItemPhase::Completed && matches!(kind, ItemKind::Command | ItemKind::CommandIn { .. }) {
            context.started_at.get_or_insert(at);
        }
        if let ItemKind::CommandIn { cwd } = kind {
            context.cwd = Some(cwd.clone());
        }
    }
    if crate::session::tool_view::is_tool(&turn.items[slot]) {
        use crate::agent::FileToolAction;
        let previous = turn.tool_updates.get(&slot);
        let operation = match kind {
            ItemKind::FileTool { action, .. } => Some(match action {
                FileToolAction::Read => ToolOperation::Read,
                FileToolAction::Edit => ToolOperation::Edit,
                FileToolAction::Write => ToolOperation::Write,
            }),
            ItemKind::FileRead => Some(ToolOperation::Read),
            ItemKind::Command | ItemKind::CommandIn { .. } | ItemKind::FileChange => None,
            _ => previous.and_then(|update| update.operation),
        };
        let arguments = match kind {
            ItemKind::FileTool { arguments, .. } => Some(arguments.clone()),
            _ => previous.and_then(|update| update.arguments.clone()),
        };
        let output = if !matches!(&turn.items[slot], TurnItem::Command { .. }) && !text.is_empty()
            && matches!(kind, ItemKind::Other { name } if name == "tool_result")
        {
            Some(text.to_owned())
        } else {
            previous.and_then(|update| update.output.clone())
        };
        turn.tool_updates.insert(slot, ToolUpdate {
            order: index,
            finished: phase == ItemPhase::Completed || outcome.is_some(),
            operation,
            arguments,
            outcome,
            output,
        });
    }
    turn.remember_user_message(slot);
}

pub(super) fn record_work_item_id(turn: &mut Turn, slot: usize, seq: u64, part: usize) {
    let item = &turn.items[slot];
    if crate::session::tool_view::is_tool(item) || matches!(item, TurnItem::Reasoning { .. }) {
        turn.event_ids.work_items.entry(slot).or_insert((seq, part));
    }
}

pub(super) fn push_event_item(turn: &mut Turn, event: &ThreadEvent, item: TurnItem) {
    let slot = turn.items.len();
    if let AgentEvent::OutputImages { item_id, images, tool: true, .. } = &event.event {
        if images.len() == 1 && matches!(images[0].source, crate::session::conversation_image::ImageSource::Reference(_)) {
            turn.event_ids.image_items.insert(slot, item_id.clone());
        }
    }
    turn.items.push(item);
    turn.record_item_time(slot, event.at_ms);
    record_work_item_id(turn, slot, event.seq, 0);
}

pub(super) fn apply_approval_review(turn: &mut Turn, slot: usize, review: &crate::session::ApprovalReview, at: Timestamp) {
    let item = TurnItem::ApprovalReview(review.clone());
    if let Some(previous) = turn.items.get_mut(slot) {
        *previous = item;
    } else {
        turn.items.push(item);
    }
    turn.record_item_time(slot, at);
}

pub(super) fn pushed_item(ev: &ThreadEvent) -> Option<TurnItem> {
    use crate::subagents::{Report, Status};
    Some(match &ev.event {
        AgentEvent::Item { kind: ItemKind::Hook { event, label, status, source, duration_ms }, text, exit_code, .. } => {
            TurnItem::Hook(crate::session::HookRun {
                event: event.clone(), label: label.clone(), status: *status,
                exit_code: *exit_code, output: text.clone(),
                at: Some(ev.at_ms),
                source: source.clone(),
                duration_ms: *duration_ms,
            })
        }
        AgentEvent::Item { kind: ItemKind::HookContext { event }, text, .. } =>
            TurnItem::HookContext(crate::session::HookContext { event: event.clone(), text: text.clone() }),
        AgentEvent::AutoCompactionStarted { used_percent, threshold_percent } => TurnItem::Notice {
            text: format!("自動圧縮を開始（使用率 {used_percent:.1}%・設定 {threshold_percent}%）"),
        },
        AgentEvent::AutoCompacted { pre_tokens, post_tokens } => TurnItem::Notice {
            text: match (pre_tokens, post_tokens) {
                (Some(pre), Some(post)) => format!("自動で圧縮しました（{} → {}トークン）",
                    crate::usage::format_tokens(*pre), crate::usage::format_tokens(*post)),
                _ => "自動で圧縮しました".into(),
            },
        },
        AgentEvent::QuestionsAnswered { answers } => TurnItem::Notice {
            text: format!("質問に回答しました{}", answers.iter().map(|answer| format!("\n{}\n→ {}", answer.question, answer.answer)).collect::<String>()),
        },
        AgentEvent::GuardianWarning { message } => TurnItem::Notice { text: message.clone() },
        AgentEvent::CacheCompactionStarted => TurnItem::Notice { text: "送信前に圧縮".into() },
        AgentEvent::Subagent { id, title, status, summary, .. } => TurnItem::ProviderSubagent(Report {
            id: id.clone(), title: title.clone(), status: *status, summary: summary.clone(),
            started_at: (*status == Status::Running).then_some(ev.at_ms), updated_at: ev.at_ms,
        }),
        AgentEvent::OutputPreviews { previews, .. } => TurnItem::OutputPreviews { previews: previews.clone() },
        AgentEvent::OutputImages { images, tool, .. } => TurnItem::OutputImages { images: images.clone(), tool: *tool },
        AgentEvent::Attachment { path } => TurnItem::Attachment { path: path.clone() },
        AgentEvent::Approval { request } => TurnItem::OtherTool { name: format!("承認 {}", approval_label(request)) },
        AgentEvent::ApprovalResolved { decision, .. } => TurnItem::OtherTool {
            name: if matches!(decision, Some(ApprovalDecision::Decline)) { "拒否しました" } else { "承認しました" }.into(),
        },
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. } | AgentEvent::Error { message, .. } => {
            TurnItem::Error { class: crate::scan::classify_error(message), message: message.clone() }
        }
        _ => return None,
    })
}

pub(super) fn update_hook(item: &mut TurnItem, ev: &ThreadEvent, started_at: Option<Timestamp>) {
    let TurnItem::Hook(run) = item else { return };
    match &ev.event {
        AgentEvent::Item { kind: ItemKind::Hook { status, source, duration_ms, .. }, phase, text, exit_code, .. } => {
            run.status = *status;
            run.exit_code = *exit_code;
            if let Some(source) = source {
                run.source = Some(source.clone());
            }
            if *phase == ItemPhase::Completed {
                run.duration_ms = duration_ms.or_else(|| ev.at_ms.checked_sub(started_at?));
            }
            if !text.is_empty() {
                run.output.clone_from(text);
            }
        }
        AgentEvent::Exited { .. } => run.status = crate::agent::HookStatus::Unknown,
        _ => {}
    }
}

pub(super) fn update_subagent(item: &mut TurnItem, ev: &ThreadEvent) -> bool {
    let (TurnItem::ProviderSubagent(report), AgentEvent::Subagent { title, status, summary, .. }) = (item, &ev.event)
    else { return false };
    if title.is_some() {
        report.title.clone_from(title);
    }
    if report.status != *status || *status == crate::subagents::Status::Running {
        report.updated_at = ev.at_ms;
    }
    report.status = *status;
    if !summary.is_empty() {
        report.summary.clone_from(summary);
    }
    true
}

fn command_end(phase: ItemPhase, exit_code: Option<i32>, outcome: Option<ItemOutcome>) -> CommandEnd {
    match outcome {
        Some(ItemOutcome::Rejected) => CommandEnd::Rejected,
        Some(ItemOutcome::Failed) => CommandEnd::Failed,
        _ if matches!(phase, ItemPhase::Completed) => {
            if exit_code.filter(|code| *code != 0).is_some() {
                CommandEnd::Failed
            } else {
                CommandEnd::Finished
            }
        }
        _ => CommandEnd::Unspecified,
    }
}

pub(super) fn mark_command_rejected(item: &mut TurnItem) {
    if let TurnItem::Command { end, .. } = item {
        *end = CommandEnd::Rejected;
    }
}

fn new_item(
    kind: &ItemKind,
    text: &str,
    phase: ItemPhase,
    exit_code: Option<i32>,
    outcome: Option<ItemOutcome>,
) -> TurnItem {
    match kind {
        ItemKind::UserMessage => TurnItem::UserMessage { text: text.to_string() },
        ItemKind::AgentMessage => TurnItem::AssistantMessage { text: text.to_string() },
        ItemKind::Reasoning => TurnItem::Reasoning { text: text.to_string() },
        ItemKind::Command | ItemKind::CommandIn { .. } => TurnItem::Command {
            context: Default::default(),
            command: text.to_string(),
            exit_code,
            output: None,
            end: command_end(phase, exit_code, outcome),
        },
        ItemKind::FileChange | ItemKind::FileTool {
            action: crate::agent::FileToolAction::Edit | crate::agent::FileToolAction::Write, ..
        } => TurnItem::FileChange {
            path: PathBuf::from(text.lines().next().unwrap_or(text)),
            additions: None,
            deletions: None,
        },
        ItemKind::ToolCall | ItemKind::FileRead | ItemKind::FileTool {
            action: crate::agent::FileToolAction::Read, ..
        } => TurnItem::OtherTool { name: text.to_string() },
        ItemKind::Hook { .. } | ItemKind::HookContext { .. } =>
            unreachable!("hooks are replayed with their own lifecycle"),
        ItemKind::Plan => TurnItem::Plan { steps: parse_plan_steps(text) },
        ItemKind::Other { name } => TurnItem::OtherTool { name: name.clone() },
    }
}

fn parse_plan_steps(text: &str) -> Vec<crate::session::PlanStep> {
    use crate::session::{PlanStep, PlanStepStatus};
    text.lines()
        .filter_map(|raw| {
            let line = raw.trim();
            if line.is_empty() {
                return None;
            }
            let (status, rest) = if let Some(rest) = line.strip_prefix("[completed]") {
                (PlanStepStatus::Completed, rest)
            } else if let Some(rest) = line.strip_prefix("[in_progress]") {
                (PlanStepStatus::InProgress, rest)
            } else if let Some(rest) = line.strip_prefix("[pending]") {
                (PlanStepStatus::Pending, rest)
            } else if let Some(rest) = line
                .strip_prefix("- [x]")
                .or_else(|| line.strip_prefix("- [X]"))
                .or_else(|| line.strip_prefix("* [x]"))
                .or_else(|| line.strip_prefix("* [X]"))
            {
                (PlanStepStatus::Completed, rest)
            } else if let Some(rest) = line
                .strip_prefix("- [~]")
                .or_else(|| line.strip_prefix("* [~]"))
            {
                (PlanStepStatus::InProgress, rest)
            } else if let Some(rest) = line
                .strip_prefix("- [ ]")
                .or_else(|| line.strip_prefix("* [ ]"))
            {
                (PlanStepStatus::Pending, rest)
            } else if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
                (PlanStepStatus::Pending, rest)
            } else {
                (PlanStepStatus::Pending, line)
            };
            let step_text = rest.trim();
            if step_text.is_empty() {
                None
            } else {
                Some(PlanStep {
                    text: step_text.to_string(),
                    status,
                })
            }
        })
        .collect()
}

fn update_item(
    item: &mut TurnItem,
    kind: &ItemKind,
    text: &str,
    phase: ItemPhase,
    next_exit: Option<i32>,
    outcome: Option<ItemOutcome>,
) {
    match item {
        // The empty reasoning before a note has the same ID. The note takes its place.
        TurnItem::Reasoning { text: dest } if matches!(kind, ItemKind::AgentMessage) && dest.trim().is_empty() => {
            *item = new_item(kind, text, phase, next_exit, outcome);
        }
        TurnItem::UserMessage { text: dest }
        | TurnItem::AssistantMessage { text: dest }
        | TurnItem::Reasoning { text: dest } => {
            if !text.is_empty() {
                *dest = text.to_string();
            }
        }
        TurnItem::Command { command, exit_code, end, output, .. } => {
            if matches!(kind, ItemKind::Other { name } if name == "tool_result") && !text.is_empty() {
                *output = Some(text.to_owned());
            }
            if matches!(kind, ItemKind::Command | ItemKind::CommandIn { .. }) && !text.is_empty() {
                *command = text.to_string();
            }
            if next_exit.is_some() {
                *exit_code = next_exit;
            }
            let next = command_end(phase, next_exit.or(*exit_code), outcome);
            // 先に拒否と分かっていれば、後からの完了で上書きしない。
            if !matches!(*end, CommandEnd::Rejected) {
                *end = next;
            }
        }
        TurnItem::FileChange { path, .. } => {
            if matches!(kind, ItemKind::FileChange | ItemKind::FileTool { .. }) && !text.is_empty() {
                *path = PathBuf::from(text.lines().next().unwrap_or(text));
            }
        }
        TurnItem::Plan { steps } => {
            if matches!(kind, ItemKind::Plan) && !text.is_empty() {
                *steps = parse_plan_steps(text);
            }
        }
        TurnItem::OtherTool { name } => {
            if matches!(kind, ItemKind::Command | ItemKind::CommandIn { .. } | ItemKind::FileChange
                | ItemKind::FileTool { action: crate::agent::FileToolAction::Edit | crate::agent::FileToolAction::Write, .. }) {
                *item = new_item(kind, text, phase, next_exit, outcome);
            } else if !text.is_empty() && !matches!(kind, ItemKind::Other { name } if name == "tool_result") {
                *name = text.to_string();
            }
        }
        _ => {}
    }
}

pub(super) fn apply_delta_content(turn: &mut Turn, slot: usize, stream: DeltaStream, text: &str, index: usize, at: Timestamp) {
    if let Some(item) = turn.items.get_mut(slot) {
        append_delta(item, stream, text);
    } else {
        let mut item = match stream {
            DeltaStream::Message => TurnItem::AssistantMessage { text: String::new() },
            DeltaStream::UserMessage => TurnItem::UserMessage { text: String::new() },
            DeltaStream::Reasoning => TurnItem::Reasoning { text: String::new() },
            DeltaStream::CommandOutput => TurnItem::Command {
                context: Default::default(),
                command: String::new(),
                exit_code: None,
                output: Some(String::new()),
                end: crate::session::CommandEnd::Unspecified,
            },
        };
        append_delta(&mut item, stream, text);
        turn.items.push(item);
    }
    turn.record_item_time(slot, at);
    turn.remember_user_message(slot);
    if stream == DeltaStream::CommandOutput {
        let update = turn.tool_updates.entry(slot).or_insert(ToolUpdate {
            order: index, finished: false, operation: None, arguments: None, outcome: None, output: None,
        });
        if !update.finished {
            update.order = index;
        }
    }
}

pub(super) fn delta_matches_item(item: &TurnItem, stream: DeltaStream) -> bool {
    matches!((item, stream),
        (TurnItem::AssistantMessage { .. }, DeltaStream::Message)
        | (TurnItem::UserMessage { .. }, DeltaStream::UserMessage)
        | (TurnItem::Reasoning { .. }, DeltaStream::Reasoning)
        | (TurnItem::Command { .. }, DeltaStream::CommandOutput)
    )
}

fn append_delta(item: &mut TurnItem, stream: DeltaStream, text: &str) {
    if stream == DeltaStream::Message && matches!(item, TurnItem::Reasoning { text } if text.trim().is_empty()) {
        *item = TurnItem::AssistantMessage { text: String::new() };
    }
    match (item, stream) {
        (TurnItem::UserMessage { text: dest }, DeltaStream::UserMessage)
        | (TurnItem::AssistantMessage { text: dest }, DeltaStream::Message)
        | (TurnItem::Reasoning { text: dest }, DeltaStream::Reasoning) => dest.push_str(text),
        (TurnItem::Command { output, .. }, DeltaStream::CommandOutput) => {
            let dest = output.get_or_insert_with(String::new);
            dest.push_str(text);
        }
        _ => {}
    }
}

pub(super) fn map_approval(request: &crate::agent::ApprovalRequest, at: Timestamp) -> ApprovalRequest {
    let (kind, detail) = match &request.kind {
        AgentApprovalKind::Command { command, cwd } => (
            ApprovalKind::Command,
            format!("{command} ({cwd})"),
        ),
        AgentApprovalKind::FileChange { summary, .. } => (ApprovalKind::FilePatch, summary.clone()),
        AgentApprovalKind::Permissions { summary } => (ApprovalKind::Permissions, summary.clone()),
        AgentApprovalKind::UserInput { prompt, .. } => (ApprovalKind::UserInput, prompt.clone()),
        AgentApprovalKind::Other { summary } => (ApprovalKind::Permissions, summary.clone()),
    };
    ApprovalRequest {
        kind,
        detail,
        requested_at: Some(at),
        call_id: request.id.clone(),
    }
}

fn approval_label(request: &crate::agent::ApprovalRequest) -> String {
    request
        .detail
        .clone()
        .unwrap_or_else(|| request.id.clone())
}

pub(crate) fn agent_kind(runtime: &str) -> AgentKind {
    match runtime.to_ascii_lowercase().as_str() {
        "codex" => AgentKind::Codex,
        "claude" => AgentKind::Claude,
        "cursor" => AgentKind::Cursor,
        "grok" => AgentKind::Grok,
        "opencode" => AgentKind::OpenCode,
        "devin" => AgentKind::Devin,
        "deepseek" => AgentKind::DeepSeek,
        "sakana" => AgentKind::Sakana,
        other => AgentKind::Other(other.to_string()),
    }
}
