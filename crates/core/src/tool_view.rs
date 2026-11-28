//! ツール呼び出しの要約と、実行中の出力表示。

use crate::session::{CommandEnd, TurnItem};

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
        CommandStatus::Failed(Some(code)) => Some(format!("失敗 exit {code}")),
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
        assert!(failed.summary.contains("exit 1"));
        let failed_only = command_view("cmd", None, &None, CommandEnd::Failed, false);
        assert!(failed_only.summary.contains("失敗"));
        assert!(!failed_only.summary.contains("exit"));
    }
}
