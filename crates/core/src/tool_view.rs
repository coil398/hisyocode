//! ツール呼び出しの要約と、実行中の出力表示。

use std::collections::BTreeSet;
use std::ops::Range;

use crate::session::{CommandEnd, ToolOperation as Operation, Turn, TurnItem};

pub fn is_tool(item: &TurnItem) -> bool {
    matches!(item, TurnItem::Command { .. } | TurnItem::FileChange { .. }
        | TurnItem::McpCall { .. } | TurnItem::OtherTool { .. })
}

pub struct Activity<'a> {
    pub(crate) operation: Operation,
    pub(crate) target: std::borrow::Cow<'a, str>,
    pub(crate) running: bool,
}

impl Activity<'_> {
    pub fn label(&self, short: bool) -> String {
        let action = match (self.operation, self.running) {
            (Operation::Command, true) => "実行中",
            (Operation::Command, false) => "実行した",
            (Operation::Edit, true) => "編集中",
            (Operation::Edit, false) => "編集した",
            (Operation::Read, true) => "読み込み中",
            (Operation::Read, false) => "読んだ",
            (Operation::Tool, true) => "使用中",
            (Operation::Tool, false) => "使った",
        };
        let target = self.target.lines().next().unwrap_or("").trim();
        let target = if short && matches!(self.operation, Operation::Edit | Operation::Read) {
            target.rsplit(['/', '\\']).next().unwrap_or(target)
        } else {
            target
        };
        if target.is_empty() {
            action.to_owned()
        } else if short {
            format!("{action} {target}")
        } else {
            format!("{action}: {target}")
        }
    }
}

/// Prefer a tool still in flight, then the last completed one, by update order.
pub fn current_activity(turn: &Turn, range: Range<usize>) -> Option<Activity<'_>> {
    let (index, running) = latest_activity_item(turn, range)?;
    let item = &turn.items[index];
    let operation_override = turn.tool_updates.get(&index).and_then(|update| update.operation);
    let (operation, target) = match item {
        TurnItem::Command { command, .. } => (Operation::Command, command.as_str().into()),
        TurnItem::FileChange { path, .. } => (Operation::Edit, path.to_string_lossy()),
        TurnItem::McpCall { server, tool } => (Operation::Tool, format!("{server} / {tool}").into()),
        TurnItem::OtherTool { name } => {
            // Older ACP logs stored the read location as an untyped tool title.
            let is_path = name.starts_with(['/', '\\']) || name.starts_with("<home>/")
                || name.as_bytes().get(1..3).is_some_and(|prefix| matches!(prefix, b":\\" | b":/"));
            (if is_path { Operation::Read } else { Operation::Tool }, name.as_str().into())
        }
        _ => return None,
    };
    Some(Activity { operation: operation_override.unwrap_or(operation), target, running })
}

pub(crate) fn latest_activity_item(turn: &Turn, range: Range<usize>) -> Option<(usize, bool)> {
    let mut latest = None;
    for (offset, item) in turn.items.get(range.clone())?.iter().enumerate() {
        let index = range.start + offset;
        if !is_tool(item) {
            continue;
        }
        let update = turn.tool_updates.get(&index);
        let finished = update.map_or_else(|| {
            !matches!(item, TurnItem::Command { exit_code, end, .. }
                if command_status(*exit_code, *end) == CommandStatus::Running)
        }, |update| update.finished);
        let running = !finished && turn.status.is_active();
        if !running && !finished {
            continue;
        }
        let rank = (running, update.is_some(), update.map_or(index, |update| update.order), index);
        if latest.is_none_or(|previous| rank > previous) {
            latest = Some(rank);
        }
    }
    latest.map(|(running, _, _, index)| (index, running))
}

pub fn activity_counts(turn: &Turn) -> (usize, usize) {
    let mut paths = BTreeSet::new();
    let mut commands = 0;
    for (index, item) in turn.items.iter().enumerate() {
        let update = turn.tool_updates.get(&index);
        let edited = update.is_none_or(|update| update.finished);
        match item {
            TurnItem::FileChange { path, .. } if edited && !path.as_os_str().is_empty() => {
                paths.insert(path.as_path());
            }
            TurnItem::Command { command, .. } => match update.and_then(|update| update.operation) {
                Some(Operation::Edit) if edited && !command.is_empty() => {
                    paths.insert(std::path::Path::new(command));
                }
                None | Some(Operation::Command) => commands += 1,
                _ => {}
            },
            _ => {}
        }
    }
    (paths.len(), commands)
}

pub fn elapsed_text(started_at: u64, now: u64) -> String {
    let secs = now.saturating_sub(started_at) / 1_000;
    let hours = secs / 3600;
    let minutes = secs / 60 % 60;
    let seconds = secs % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

pub fn reasoning_preview(text: &str) -> &str {
    let line = text.lines().rev().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
    let mut start = 0;
    for (index, ch) in line.char_indices() {
        let rest = &line[index + ch.len_utf8()..];
        let boundary = matches!(ch, '。' | '！' | '？')
            || (matches!(ch, '.' | '!' | '?') && rest.starts_with(char::is_whitespace));
        if boundary && !rest.trim().is_empty() {
            start = index + ch.len_utf8();
        }
    }
    line[start..].trim_start()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandView {
    pub summary: String,
    pub body: String,
    pub live: bool,
}

pub fn command_view(
    command: &str,
    exit_code: Option<i32>,
    output: &Option<String>,
    end: CommandEnd,
    expanded: bool,
) -> CommandView {
    let status = command_status(exit_code, end);
    let live = matches!(status, CommandStatus::Running);
    let summary = command_summary(command, &status, output);
    let body = full_text(command, &status, output);
    CommandView {
        summary: summary.clone(),
        body: if live || expanded { body } else { summary },
        live,
    }
}

/// 表示用の終わり方。終了コードも拒否も無い完了は「結果不明」であり、成功とも実行中ともしない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandStatus {
    Running,
    Unknown,
    Succeeded,
    Exited(i32),
    Failed(Option<i32>),
    Rejected,
}

pub fn command_status(exit_code: Option<i32>, end: CommandEnd) -> CommandStatus {
    match end {
        CommandEnd::Rejected => CommandStatus::Rejected,
        CommandEnd::Failed => CommandStatus::Failed(exit_code),
        CommandEnd::Succeeded => match exit_code {
            Some(code) if code != 0 => CommandStatus::Failed(Some(code)),
            _ => CommandStatus::Succeeded,
        },
        CommandEnd::Finished => match exit_code {
            Some(code) if code != 0 => CommandStatus::Failed(Some(code)),
            Some(code) => CommandStatus::Exited(code),
            None => CommandStatus::Unknown,
        },
        CommandEnd::Unspecified => match exit_code {
            Some(code) if code != 0 => CommandStatus::Failed(Some(code)),
            Some(code) => CommandStatus::Exited(code),
            None => CommandStatus::Running,
        },
    }
}

fn status_label(status: &CommandStatus) -> Option<String> {
    match status {
        CommandStatus::Running => None,
        CommandStatus::Unknown => Some("結果不明".into()),
        CommandStatus::Succeeded => Some("成功".into()),
        CommandStatus::Exited(code) => Some(format!("exit {code}")),
        CommandStatus::Failed(Some(code)) => Some(format!("失敗 ({code})")),
        CommandStatus::Failed(None) => Some("失敗".into()),
        CommandStatus::Rejected => Some("拒否".into()),
    }
}

pub fn command_summary(command: &str, status: &CommandStatus, output: &Option<String>) -> String {
    let live = matches!(status, CommandStatus::Running);
    let mut text = if live {
        if command.is_empty() {
            "実行中".to_string()
        } else {
            format!("実行中  {command}")
        }
    } else {
        command.to_string()
    };
    if let Some(label) = status_label(status) {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&label);
    }
    if let Some(output) = output.as_deref().filter(|item| !item.is_empty()) {
        let lines = output.lines().count();
        let bytes = output.len();
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&format!("{lines}行 {bytes}B"));
    }
    text
}

pub fn full_text(command: &str, status: &CommandStatus, output: &Option<String>) -> String {
    let live = matches!(status, CommandStatus::Running);
    let mut text = if live && !command.is_empty() {
        format!("実行中  {command}")
    } else {
        command.to_string()
    };
    if let Some(label) = status_label(status) {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&label);
    }
    if let Some(output) = output.as_deref().filter(|item| !item.is_empty()) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(output);
    }
    text
}

pub fn item_is_command(item: &TurnItem) -> bool {
    matches!(item, TurnItem::Command { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_tool_prefers_running_then_latest_completion() {
        use crate::agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent, ThreadId};
        let tool = |seq, id: &str, kind, phase, text: &str| ThreadEvent {
            seq, at_ms: 1000 + seq, thread_id: ThreadId("h-1".into()),
            event: AgentEvent::Item {
                turn_id: "t".into(), item_id: id.into(), phase, kind, text: text.into(), exit_code: None, outcome: None,
            },
        };
        let events = [
            tool(1, "edit", ItemKind::FileChange, ItemPhase::Started, "crates/app/src/live.rs"),
            tool(2, "cmd", ItemKind::Command, ItemPhase::Started, "git status"),
            tool(3, "edit", ItemKind::FileChange, ItemPhase::Updated, "crates/app/src/live.rs"),
            tool(4, "cmd", ItemKind::Command, ItemPhase::Completed, "git status"),
            tool(5, "edit", ItemKind::FileChange, ItemPhase::Completed, "crates/app/src/live.rs"),
        ];
        let label = |end, short| {
            let session = crate::event_replay::session_from_events("h-1", None, &events[..end]);
            let turn = &session.turns[0];
            current_activity(turn, 0..turn.items.len()).unwrap().label(short)
        };
        assert_eq!(label(2, false), "実行中: git status");
        assert_eq!(label(3, false), "編集中: crates/app/src/live.rs");
        assert_eq!(label(4, true), "編集中 live.rs");
        assert_eq!(label(5, false), "編集した: crates/app/src/live.rs");
    }

    #[test]
    fn elapsed_and_reasoning_preview_are_compact() {
        assert_eq!(elapsed_text(2_000, 1_000), "0:00");
        assert_eq!(elapsed_text(1_000, 10_999), "0:09");
        assert_eq!(elapsed_text(1_000, 61_000), "1:00");
        assert_eq!(elapsed_text(1_000, 3_662_000), "1:01:01");
        assert_eq!(reasoning_preview("First. Checking live.rs now.\n\n"), "Checking live.rs now.");
        assert_eq!(reasoning_preview("最初の文。次の文を"), "次の文を");
    }

    #[test]
    fn live_streams_output_and_completed_collapses() {
        let output = Some("a.rs\nb.rs\n".into());
        let live = command_view("ls", None, &output, CommandEnd::Unspecified, false);
        assert!(live.live);
        assert!(live.body.contains("a.rs"));
        assert!(live.body.contains("実行中"));
        let done = command_view("ls", Some(0), &output, CommandEnd::Finished, false);
        assert!(!done.live);
        assert_eq!(done.body, done.summary);
        assert!(!done.body.contains("a.rs"));
        assert!(done.summary.contains("exit 0"));
        assert!(done.summary.contains("2行"));
        let expanded = command_view("ls", Some(0), &output, CommandEnd::Finished, true);
        assert!(expanded.body.contains("a.rs"));
    }

    #[test]
    fn finished_without_code_is_unknown_not_success_or_live() {
        let view = command_view("ls", None, &None, CommandEnd::Finished, false);
        assert!(!view.live);
        assert!(view.summary.contains("結果不明"));
        assert!(!view.summary.contains("exit 0"));
        assert!(!view.summary.contains("実行中"));
    }

    #[test]
    fn rejected_and_failed_are_labeled() {
        let rejected = command_view("touch a", None, &None, CommandEnd::Rejected, false);
        assert!(rejected.summary.contains("拒否"));
        assert!(!rejected.summary.contains("exit 0"));
        let failed = command_view("false", Some(1), &None, CommandEnd::Failed, false);
        assert!(failed.summary.contains("失敗"));
        assert!(failed.summary.contains("失敗 (1)"));
        let failed_only = command_view("cmd", None, &None, CommandEnd::Failed, false);
        assert!(failed_only.summary.contains("失敗"));
        assert!(!failed_only.summary.contains('('));
    }
}
