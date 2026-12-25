//! ツール呼び出しの要約と、実行中の出力表示。

use std::collections::BTreeSet;
use std::ops::Range;

use crate::session::{CommandEnd, ItemTime, Timestamp, ToolOperation as Operation, Turn, TurnItem};

pub fn is_tool(item: &TurnItem) -> bool {
    matches!(item, TurnItem::Command { .. } | TurnItem::FileChange { .. }
        | TurnItem::McpCall { .. } | TurnItem::OtherTool { .. })
}

pub fn is_work_item(item: &TurnItem) -> bool {
    is_tool(item) || matches!(item, TurnItem::Reasoning { .. } | TurnItem::OutputImages { tool: true, .. })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkLogTiming { None, Elapsed(String), RunningSince(Timestamp) }

pub fn work_log_timing(turn: &Turn, range: Range<usize>) -> WorkLogTiming {
    let end = range.end.min(turn.items.len());
    let start = range.start.min(end);
    let after = &turn.items[end..];
    let is_work_boundary = |item: &TurnItem| matches!(item,
        TurnItem::UserMessage { .. } | TurnItem::AssistantMessage { .. } | TurnItem::Notice { .. }
        | TurnItem::ApprovalReview(_) | TurnItem::OutputPreviews { .. }
        | TurnItem::OutputImages { tool: false, .. } | TurnItem::Error { .. }
    ) || matches!(item, TurnItem::Hook(run) if run.continuation().is_some());
    let closed_by_following = after.iter().any(|item| is_work_boundary(item) || is_work_item(item));
    let running = turn.status.is_active() && turn.completed_at.is_none() && !closed_by_following;
    let item_time = |index: usize| turn.item_times.get(&index).copied().or_else(|| {
        let TurnItem::Command { context, .. } = &turn.items[index] else { return None };
        let at = context.started_at?;
        Some(ItemTime { started_at: at, updated_at: at })
    });
    let times: Vec<_> = (start..end).filter_map(item_time).collect();
    let block_start = times.iter().map(|time| time.started_at).min();
    let block_end = times.iter().map(|time| time.updated_at).max();
    if let Some(started_at) = block_start {
        if running { return WorkLogTiming::RunningSince(started_at); }
        let mut finished_at = block_end.unwrap_or(started_at);
        if closed_by_following {
            if let Some(next_start) = (end..turn.items.len())
                .find(|&i| is_work_boundary(&turn.items[i]) || is_work_item(&turn.items[i]))
                .and_then(|i| item_time(i).map(|time| time.started_at))
            { finished_at = finished_at.max(next_start); }
        } else if let Some(completed_at) = turn.completed_at {
            finished_at = finished_at.max(completed_at);
        }
        return WorkLogTiming::Elapsed(elapsed_text(started_at, finished_at));
    }
    let single_work_block = !turn.items[..start].iter().any(is_work_item) && !after.iter().any(is_work_item);
    if !single_work_block { return WorkLogTiming::None; }
    if running { return turn.started_at.map_or(WorkLogTiming::None, WorkLogTiming::RunningSince); }
    if !turn.status.is_active() {
        return turn.started_at.zip(turn.completed_at).map_or(WorkLogTiming::None,
            |(s, e)| WorkLogTiming::Elapsed(elapsed_text(s, e)));
    }
    WorkLogTiming::None
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Activity {
    pub text: String,
    pub monospace: bool,
}

impl Activity {
    pub(crate) fn new(operation: Operation, target: &str, running: bool) -> Self {
        let text = match operation {
            Operation::Command => {
                let command = command_preview(target);
                match (command.is_empty(), running) {
                    (true, true) => "コマンドを実行中".to_owned(),
                    (true, false) => "コマンド".to_owned(),
                    (false, true) => format!("{command} を実行中"),
                    (false, false) => command,
                }
            }
            Operation::Read | Operation::Edit | Operation::Write => {
                let file = truncate_text(file_name(target.lines().next().unwrap_or("")), 48);
                let (active, done) = match operation {
                    Operation::Read => ("を読んでいる", "を読んだ"),
                    Operation::Edit => ("を編集中", "を編集"),
                    _ => ("に書き込み中", "に書き込み"),
                };
                let subject = if file.is_empty() { "ファイル" } else { &file };
                let action = if running { active } else { done };
                format!("{subject} {action}")
            }
            Operation::Tool => compact(target, 48),
        };
        Self { text, monospace: operation == Operation::Command }
    }
}

fn compact(text: &str, limit: usize) -> String {
    truncate_text(&text.split_whitespace().collect::<Vec<_>>().join(" "), limit)
}

fn truncate_text(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_owned(),
    }
}

fn file_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(path)
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(key, _)| {
        !key.is_empty() && key.as_bytes().iter().enumerate().all(|(i, byte)| {
            byte.is_ascii_alphabetic() || *byte == b'_' || (i > 0 && byte.is_ascii_digit())
        })
    })
}

fn shell_words(command: &str) -> Option<Vec<String>> {
    let mut quote = None;
    let mut escaped = false;
    command.split(|ch| {
        if escaped {
            escaped = false;
        } else if ch == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() {
            if matches!(ch, '\'' | '"' | '`') {
                quote = Some(ch);
            } else {
                return matches!(ch, ';' | '|' | '&' | '\n');
            }
        }
        false
    }).find_map(|segment| {
        let mut words = shlex::Shlex::new(segment).peekable();
        while words.next_if(|word| assignment(word)
            || matches!(word.as_str(), "{" | "(" | "do" | "then" | "else" | "if")).is_some() {}
        if words.next_if(|word| word == "env").is_some() {
            while let Some(option) = words.next_if(|word| word.starts_with('-') || assignment(word)) {
                if matches!(option.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                    words.next();
                }
            }
        }
        let program = words.next()?;
        if matches!(program.as_str(), "cd" | "export" | "set" | "for" | "done" | "fi" | "}") {
            return None;
        }
        Some(std::iter::once(program).chain(words).collect())
    })
}

fn command_preview(command: &str) -> String {
    let Some(mut words) = shell_words(command) else { return String::new() };
    if matches!(file_name(&words[0]), "bash" | "sh" | "zsh") {
        if let Some(inner) = words.windows(2).find(|pair| {
            pair[0].starts_with('-') && pair[0].ends_with('c')
        }).and_then(|pair| shell_words(&pair[1])) {
            words = inner;
        }
    }
    let home = dirs::home_dir();
    let home = home.as_deref().and_then(std::path::Path::to_str);
    let words: Vec<_> = words.iter().enumerate().map(|(index, word)| {
        let (prefix, value) = word.split_once('=').filter(|(key, _)| key.starts_with('-'))
            .map_or(("", word.as_str()), |(key, value)| (&word[..key.len() + 1], value));
        let absolute = value.starts_with('/')
            || value.as_bytes().get(1..3).is_some_and(|p| matches!(p, b":\\" | b":/"));
        let relative_to_home = home.and_then(|home| value.strip_prefix(home))
            .filter(|rest| rest.is_empty() || rest.starts_with(['/', '\\']));
        let value = if index == 0 && absolute {
            file_name(value).to_owned()
        } else if let Some(rest) = relative_to_home {
            if rest.chars().count() > 34 { format!("~/…/{}", file_name(rest)) } else { format!("~{rest}") }
        } else if absolute && value.chars().count() > 34 {
            format!("…/{}", file_name(value))
        } else {
            value.to_owned()
        };
        let word = format!("{prefix}{value}");
        if word.contains(char::is_whitespace) { format!("'{word}'") } else { word }
    }).collect();
    truncate_text(&words.join(" "), 68)
}

fn tool_parts(text: &str) -> (&str, Option<&str>) {
    let text = text.trim();
    let end = text.find(|ch: char| ch.is_whitespace() || matches!(ch, '{' | '['))
        .unwrap_or(text.len());
    let (name, args) = text.split_at(end);
    let args = args.trim_start();
    (name, (!args.is_empty()).then_some(args))
}

fn pretty_arguments(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text).ok()
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or_else(|| text.to_owned())
}

fn named_tool(name: &str, arguments: Option<&str>, running: bool) -> Activity {
    let input = arguments.and_then(|args| serde_json::from_str::<serde_json::Value>(args).ok());
    let field = |keys: &[&str]| keys.iter().find_map(|key| {
        let value = input.as_ref()?.get(key)?.as_str()?.trim();
        (!value.is_empty()).then_some(value)
    });
    let short = |target: &str| compact(target, 48);
    let file = || field(&["file_path", "path", "notebook_path"]);
    let action = |target: String, live: &str, done: &str| {
        let verb = if running { live } else { done };
        format!("{target}{verb}")
    };
    let lower = name.to_ascii_lowercase();
    let operation = match lower.as_str() {
        "bash" | "bashtool" | "terminal" | "exec_command" => field(&["command", "cmd"]).map(|cmd| (Operation::Command, cmd)),
        "read" | "read_file" => file().map(|path| (Operation::Read, path)),
        "edit" | "multiedit" | "notebookedit" | "strreplace" | "apply_patch" => file().map(|path| (Operation::Edit, path)),
        "write" | "write_file" => file().map(|path| (Operation::Write, path)),
        _ => None,
    };
    if let Some((operation, target)) = operation {
        return Activity::new(operation, target, running);
    }
    let text = match lower.as_str() {
        "askuserquestion" => Some(if running { "回答を待っている" } else { "質問した" }.to_owned()),
        "sleep" => Some(if running { "スリープ中" } else { "スリープ" }.to_owned()),
        "toolsearch" => Some(if running { "ツールを準備中" } else { "ツールを準備" }.to_owned()),
        "grep" | "glob" | "search" | "websearch" | "web_search" =>
            field(&["pattern", "query", "q"]).map(|query| action(format!("\"{}\"", short(query)), " を検索中", " を検索")),
        "webfetch" | "web_fetch" | "fetch" | "open_url" => field(&["url"])
            .and_then(|url| reqwest::Url::parse(url).ok())
            .and_then(|url| url.host_str().map(short))
            .map(|host| action(host, " を開いている", " を開いた")),
        "monitor" | "wait" | "wait_agent" | "wait_for" => Some(action(
            field(&["description"]).map_or_else(|| "結果".to_owned(), short), "を待っている", "を待った",
        )),
        "task" | "agent" | "spawn_agent" | "followup_task" => Some(action(
            field(&["description", "task_name", "title", "message"]).map_or_else(|| "作業".to_owned(), short),
            "を任せている", "を任せた",
        )),
        _ => None,
    };
    let display_name = name.strip_prefix("mcp__").and_then(|name| name.split_once("__"))
        .map_or_else(|| if name.is_empty() { "ツール".to_owned() } else { short(name) },
            |(server, tool)| short(&format!("{server} / {tool}")));
    Activity { text: text.unwrap_or(display_name), monospace: false }
}

fn is_running(turn: &Turn, index: usize) -> bool {
    turn.status.is_active() && !is_finished(turn, index)
}

fn is_finished(turn: &Turn, index: usize) -> bool {
    turn.tool_updates.get(&index).map_or_else(|| {
        !matches!(&turn.items[index], TurnItem::Command { exit_code, end, .. }
            if command_status(*exit_code, *end) == CommandStatus::Running)
    }, |update| update.finished)
}

pub fn tool_activity(turn: &Turn, index: usize) -> Option<Activity> {
    let running = is_running(turn, index);
    let item = &turn.items[index];
    let operation = turn.tool_updates.get(&index).and_then(|update| update.operation);
    let (operation, target) = match item {
        TurnItem::Command { command, .. } => (operation.unwrap_or(Operation::Command), command.as_str().into()),
        TurnItem::FileChange { path, additions, deletions } => {
            let default = if additions.is_some() && deletions.is_none() { Operation::Write } else { Operation::Edit };
            (operation.unwrap_or(default), path.to_string_lossy())
        }
        TurnItem::McpCall { server, tool } => {
            let (name, _) = tool_parts(tool);
            return Some(Activity::new(Operation::Tool, &format!("{server} / {name}"), running));
        }
        TurnItem::OtherTool { name } => {
            // Older ACP logs stored the read location as an untyped tool title.
            let is_path = name.starts_with(['/', '\\']) || name.starts_with("<home>/")
                || name.as_bytes().get(1..3).is_some_and(|p| matches!(p, b":\\" | b":/"));
            let operation = operation.or(is_path.then_some(Operation::Read));
            if let Some(operation) = operation.filter(|op| *op != Operation::Tool) {
                (operation, name.as_str().into())
            } else {
                let (name, arguments) = tool_parts(name);
                return Some(named_tool(name, arguments, running));
            }
        }
        _ => return None,
    };
    Some(Activity::new(operation, &target, running))
}

/// Short summaries for the transcript. The raw command is available when the row is opened.
pub fn work_log_activity(turn: &Turn, index: usize, cwd: Option<&std::path::Path>) -> Option<Activity> {
    let activity = tool_activity(turn, index)?;
    let running = is_running(turn, index);
    if activity.monospace {
        let mut words = activity.text.split_whitespace();
        let operation = match (words.next(), words.next()) {
            (Some("git"), Some("status" | "diff" | "log" | "show")) => "Git の状態を確認",
            (Some("cargo" | "npm" | "go" | "pnpm" | "yarn"), Some("test"))
            | (Some("pytest" | "vitest"), _) => "テストを実行",
            _ => "コマンドを実行",
        };
        let text = if running { format!("{operation}中") } else { operation.to_owned() };
        return Some(Activity { text, monospace: false });
    }
    if let TurnItem::FileChange { path, .. } = &turn.items[index] {
        if let Some(relative) = cwd.and_then(|cwd| path.strip_prefix(cwd).ok())
            .or_else(|| (!path.is_absolute()).then_some(path.as_path()))
        {
            let file = file_name(&path.to_string_lossy()).to_owned();
            let text = activity.text.replacen(&truncate_text(&file, 48),
                &truncate_text(&relative.to_string_lossy(), 48), 1);
            return Some(Activity { text, monospace: false });
        }
    }
    Some(activity)
}

pub fn tool_arguments(turn: &Turn, index: usize) -> Option<String> {
    if let Some(args) = turn.tool_updates.get(&index).and_then(|update| update.arguments.as_deref()) {
        return Some(pretty_arguments(args));
    }
    match &turn.items[index] {
        TurnItem::Command { command, .. } => (!command.is_empty()).then(|| command.clone()),
        TurnItem::FileChange { path, .. } => Some(path.display().to_string()),
        TurnItem::McpCall { tool, .. } => tool_parts(tool).1.map(pretty_arguments),
        TurnItem::OtherTool { name } => {
            let (tool, arguments) = tool_parts(name);
            if arguments.is_some_and(|args| args.starts_with(['{', '['])) {
                arguments.map(pretty_arguments)
            } else {
                (arguments.is_some() || tool.contains(['/', '\\'])
                    || turn.tool_updates.get(&index).is_some_and(|update| update.operation == Some(Operation::Read)))
                    .then(|| name.clone())
            }
        }
        _ => None,
    }
}

pub fn work_log_label(tools: usize, thoughts: usize) -> String {
    if tools > 0 {
        format!("ツール {tools} 件")
    } else if thoughts > 0 {
        format!("思考 {thoughts} 件")
    } else {
        "作業".to_owned()
    }
}

pub const COMPACTING: &str = "圧縮中…";

pub fn compaction_activity() -> Activity {
    Activity::new(Operation::Tool, COMPACTING, true)
}

/// 送信前の圧縮は終わっている前のターンに記録されるので、ターンの状態では見分けられない。
pub fn compaction_running(since: Option<crate::session::Timestamp>, turn: &Turn, index: usize) -> bool {
    since.is_some() && turn.item_times.get(&index).map(|time| time.started_at) == since
}

pub fn turn_activity_status(turn: &Turn) -> Option<&'static str> {
    if !turn.status.is_active() {
        return None;
    }
    match turn.items.last() {
        Some(TurnItem::Reasoning { .. }) => Some("考え中…"),
        _ => None,
    }
}

pub fn turn_activity(turn: &Turn) -> Activity {
    if let Some(text) = turn_activity_status(turn) {
        return Activity::new(Operation::Tool, text, true);
    }
    current_activity(turn, 0..turn.items.len())
        .unwrap_or_else(|| Activity::new(Operation::Tool, "作業中", true))
}

/// The agent paused itself with its sleep tool. Returns when the pause began.
pub fn sleeping_since(turn: &Turn) -> Option<Timestamp> {
    if !turn.status.is_active() {
        return None;
    }
    let (index, running) = latest_activity_item(turn, 0..turn.items.len())?;
    let TurnItem::OtherTool { name } = &turn.items[index] else { return None };
    (running && tool_parts(name).0 == "sleep").then(|| turn.item_times.get(&index).map(|time| time.started_at))?
}

pub fn sleeping_text(since: Timestamp, now: Timestamp) -> String {
    format!("スリープ {}", crate::session::duration_text(now.saturating_sub(since)))
}

/// Prefer a tool still in flight, then the last completed one, by update order.
pub fn current_activity(turn: &Turn, range: Range<usize>) -> Option<Activity> {
    let (index, _) = latest_activity_item(turn, range)?;
    tool_activity(turn, index)
}

pub(crate) fn latest_activity_item(turn: &Turn, range: Range<usize>) -> Option<(usize, bool)> {
    let mut latest = None;
    for (offset, item) in turn.items.get(range.clone())?.iter().enumerate() {
        let index = range.start + offset;
        if !is_tool(item) {
            continue;
        }
        let update = turn.tool_updates.get(&index);
        let finished = is_finished(turn, index);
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
                Some(Operation::Edit | Operation::Write) if edited && !command.is_empty() => {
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

/// 表示用の終わり方。終了コードも拒否も無い完了は Unknown で、成功とも実行中ともしない。ラベルは出さない。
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
        CommandStatus::Unknown => None,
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

    fn timed_turn(status: crate::session::TurnStatus, items: Vec<TurnItem>, times: &[(usize,u64,u64)]) -> Turn {
        Turn { index: 0, status, started_at: Some(1_000), completed_at: None, items,
            item_times: times.iter().map(|&(i,s,e)| (i, ItemTime { started_at:s, updated_at:e })).collect(),
            user_message_sends: Default::default(), tool_updates: Default::default(), event_ids: Default::default(),
            usage: None, reported_usage: Vec::new(), checkpoint: None }
    }

    #[test]
    fn work_log_timing_is_per_block_and_falls_back_only_for_one_block() {
        let work = || TurnItem::OtherTool { name: "tool".into() };
        let reply = || TurnItem::AssistantMessage { text: "reply".into() };
        let mut turn = timed_turn(crate::session::TurnStatus::Running,
            vec![work(), reply(), work()], &[(0,1_000,2_000),(1,3_000,3_000),(2,7_000,8_000)]);
        assert_eq!(work_log_timing(&turn, 0..1), WorkLogTiming::Elapsed("0:02".into()));
        assert_eq!(work_log_timing(&turn, 2..3), WorkLogTiming::RunningSince(7_000));
        turn.items.push(reply());
        turn.item_times.insert(3, ItemTime { started_at: 9_000, updated_at: 9_000 });
        assert_eq!(work_log_timing(&turn, 2..3), WorkLogTiming::Elapsed("0:02".into()));
        let mut done = timed_turn(crate::session::TurnStatus::Completed,
            vec![work(), reply(), work()], &[(0,1_000,2_000),(1,3_000,3_000),(2,4_000,7_000)]);
        done.completed_at = Some(9_000);
        assert_eq!(work_log_timing(&done, 0..1), WorkLogTiming::Elapsed("0:02".into()));
        assert_eq!(work_log_timing(&done, 2..3), WorkLogTiming::Elapsed("0:05".into()));
        let mut old = timed_turn(crate::session::TurnStatus::Completed, vec![work(),reply(),work()], &[]);
        old.completed_at = Some(61_000);
        assert_eq!(work_log_timing(&old, 0..1), WorkLogTiming::None);
        assert_eq!(work_log_timing(&old, 2..3), WorkLogTiming::None);
        old.items = vec![work()];
        assert_eq!(work_log_timing(&old, 0..1), WorkLogTiming::Elapsed("1:00".into()));
    }

    #[test]
    fn work_log_timing_stops_at_first_untimed_boundary() {
        let turn = timed_turn(crate::session::TurnStatus::Completed,
            vec![
                TurnItem::OtherTool { name: "first".into() },
                TurnItem::AssistantMessage { text: "reply".into() },
                TurnItem::OtherTool { name: "later".into() },
            ],
            &[(0, 1_000, 2_000), (2, 9_000, 10_000)]);
        assert_eq!(work_log_timing(&turn, 0..1), WorkLogTiming::Elapsed("0:01".into()));
    }

    #[test]
    fn sleep_time_starts_when_the_running_sleep_tool_starts() {
        use crate::session::ToolUpdate;
        let tool = |name: &str| TurnItem::OtherTool { name: name.into() };
        let update = |order, finished| ToolUpdate { order, finished, ..Default::default() };
        let mut turn = timed_turn(crate::session::TurnStatus::Running,
            vec![tool("Search"), tool("sleep")], &[(0, 2_000, 3_000), (1, 100_000, 100_000)]);
        turn.tool_updates.extend([(0, update(1, true)), (1, update(2, false))]);
        assert_eq!(sleeping_since(&turn), Some(100_000));
        assert_eq!(sleeping_text(100_000, 100_000 + 47 * 60_000), "スリープ 47 分");
        assert_eq!(turn_activity(&turn).text, "スリープ中");

        turn.tool_updates.insert(1, update(3, true));
        assert_eq!(sleeping_since(&turn), None, "a finished sleep returns to the turn clock");
        turn.tool_updates.insert(1, update(2, false));
        turn.status = crate::session::TurnStatus::Completed;
        assert_eq!(sleeping_since(&turn), None);
    }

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
        let label = |end| {
            let session = crate::event_replay::session_from_events("h-1", None, &events[..end]);
            let turn = &session.turns[0];
            current_activity(turn, 0..turn.items.len()).unwrap().text
        };
        assert_eq!(label(2), "git status を実行中");
        assert_eq!(label(3), "live.rs を編集中");
        assert_eq!(label(4), "live.rs を編集中");
        assert_eq!(label(5), "live.rs を編集");
    }

    #[test]
    fn tool_labels_cover_running_and_finished_calls() {
        for (name, args, live, done) in [
            ("Bash", r#"{"command":"git status"}"#, "git status を実行中", "git status"),
            ("Read", r#"{"file_path":"/tmp/src/main.rs"}"#, "main.rs を読んでいる", "main.rs を読んだ"),
            ("Edit", r#"{"file_path":"C:\\src\\main.rs"}"#, "main.rs を編集中", "main.rs を編集"),
            ("Write", r#"{"file_path":"/tmp/docs/README.md"}"#, "README.md に書き込み中", "README.md に書き込み"),
            ("Grep", r#"{"pattern":"tool_activity","path":"/tmp/src"}"#, "\"tool_activity\" を検索中", "\"tool_activity\" を検索"),
            ("Glob", r#"{"pattern":"**/*.rs"}"#, "\"**/*.rs\" を検索中", "\"**/*.rs\" を検索"),
            ("WebFetch", r#"{"url":"https://example.org/docs?q=hello","prompt":"読む"}"#, "example.org を開いている", "example.org を開いた"),
            ("AskUserQuestion", r#"{"questions":[{"question":"誰に任せますか？"}]}"#, "回答を待っている", "質問した"),
            ("ToolSearch", r#"{"query":"select:Monitor"}"#, "ツールを準備中", "ツールを準備"),
            ("Monitor", r#"{"description":"テストの完了","command":"R=/home/long; wait"}"#, "テストの完了を待っている", "テストの完了を待った"),
            ("Task", r#"{"description":"ログの確認","prompt":"詳細"}"#, "ログの確認を任せている", "ログの確認を任せた"),
            ("Agent", r#"{"description":"翻訳"}"#, "翻訳を任せている", "翻訳を任せた"),
            ("mcp__notion__search", r#"{"query":"docs"}"#, "notion / search", "notion / search"),
            ("Unknown", r#"{"command":"never shown"}"#, "Unknown", "Unknown"),
        ] {
            let active = named_tool(name, Some(args), true);
            assert_eq!(active.text, live, "{name}");
            assert_eq!(active.monospace, name == "Bash", "{name}");
            assert_eq!(named_tool(name, Some(args), false).text, done, "{name}");
        }
    }

    #[test]
    fn command_previews_skip_setup_and_keep_only_the_first_command() {
        for (command, preview) in [
            ("git status && git diff", "git status"),
            ("R=/home/operator/long/path; cd \"$R\"; rg -n 'hello; world' src | head", "rg -n 'hello; world' src"),
            ("FOO=1 BAR='a b' cargo test --workspace\ncat result", "cargo test --workspace"),
            ("env -i -u TOKEN HOME=/tmp /usr/bin/git log | head", "git log"),
            ("/bin/bash -lc 'cd /tmp && npm test && npm run build'", "npm test"),
            ("cd /tmp\n# check status\ngit status", "git status"),
            ("cat /var/lib/a-very-long-directory-name/src/output.log", "cat …/output.log"),
            ("cd /tmp; VAR=1", ""),
            (r#"R=/tmp; cd "$R"; P='a; b'; { echo "$P"; cat scope.md; }"#, "echo $P"),
            (r#"for f in a b; do cargo test "$f"; done"#, "cargo test $f"),
        ] {
            assert_eq!(command_preview(command), preview, "{command}");
        }
        if let Some(home) = dirs::home_dir() {
            assert_eq!(command_preview(&format!("ls '{}'/src", home.display())), "ls ~/src");
        }
        assert_eq!(command_preview(&format!("echo {}", "あ".repeat(100))), format!("echo {}…", "あ".repeat(63)));
    }

    #[test]
    fn work_log_labels_only_show_counts() {
        assert_eq!(work_log_label(5, 2), "ツール 5 件");
        assert_eq!(work_log_label(0, 2), "思考 2 件");
        assert_eq!(work_log_label(0, 0), "作業");
    }

    #[test]
    fn file_tool_replay_preserves_the_action_and_args_after_completion() {
        use crate::agent::{AgentEvent, FileToolAction, ItemKind, ItemPhase, ThreadEvent, ThreadId};
        let args = r#"{"file_path":"/tmp/report.md","content":"report"}"#;
        let event = |seq, kind, phase, text: &str| ThreadEvent {
            seq, at_ms: 1000 + seq, thread_id: ThreadId("h-1".into()),
            event: AgentEvent::Item {
                turn_id: "t".into(), item_id: "write".into(), phase, kind, text: text.into(), exit_code: None, outcome: None,
            },
        };
        let events = [
            event(1, ItemKind::FileTool { action: FileToolAction::Write, arguments: args.into() },
                ItemPhase::Started, "/tmp/report.md"),
            event(2, ItemKind::Other { name: "tool_result".into() }, ItemPhase::Completed, "OK"),
        ];
        let session = crate::event_replay::session_from_events("h-1", None, &events);
        let turn = &session.turns[0];
        assert_eq!(tool_activity(turn, 0).unwrap().text, "report.md に書き込み");
        let arguments = tool_arguments(turn, 0).unwrap();
        assert!(arguments.starts_with("{\n  ") && arguments.ends_with("\n}"));
        assert_eq!(serde_json::from_str::<serde_json::Value>(&arguments).unwrap(),
            serde_json::from_str::<serde_json::Value>(args).unwrap());
        assert_eq!(activity_counts(turn), (1, 0));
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
