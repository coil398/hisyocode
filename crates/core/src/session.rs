use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::scan::{
    Agent, ClaudeEnd, ClaudeMarker, CodexEnd, GrokEnd, GrokMarker, LogLine, OpenCodeEnd, OpenCodeMarker,
    Permit, Turn as ScanTurn,
};

mod from_agent;

#[cfg(test)]
use from_agent::{
    claude_edit_tool, grok_file_tool, grok_plan_tool, opencode_file_name, opencode_plan_name,
    opencode_shell_name,
};
pub use from_agent::from_agent;

pub mod conversation_image;
pub mod conversation_preview;
pub mod handoff;
pub mod plan_card;
pub mod plan_doc;
pub mod session_hooks;
pub mod session_prompts;
pub mod thread_details;
pub mod thread_ref;
pub mod titles;
pub mod tool_view;

/// ミリ秒。scan の `started_at` / `Turn.at` と同じ。
pub type Timestamp = u64;

pub fn relative_time(at: Timestamp, now: Timestamp) -> String {
    let age = now.saturating_sub(at) / 1000;
    match age {
        0..60 => "たった今".into(),
        60..3600 => format!("{} 分前", age / 60),
        3600..86400 => format!("{} 時間前", age / 3600),
        _ => format!("{} 日前", age / 86400),
    }
}

/// 時間の長さ。全画面で同じ書式（「5 日 14 時間」）。1 分未満は「1 分未満」。
pub fn duration_text(ms: u64) -> String {
    if ms < 60_000 {
        return "1 分未満".into();
    }
    let minutes = ms.div_ceil(60_000);
    let (days, hours, minutes) = (minutes / 1_440, minutes / 60 % 24, minutes % 60);
    if days > 0 {
        if hours > 0 { format!("{days} 日 {hours} 時間") } else { format!("{days} 日") }
    } else if hours > 0 {
        if minutes > 0 { format!("{hours} 時間 {minutes} 分") } else { format!("{hours} 時間") }
    } else {
        format!("{minutes} 分")
    }
}

/// 残り時間（「あと 5 日 14 時間」）。
pub fn remaining_time(until: Timestamp, now: Timestamp) -> String {
    format!("あと {}", duration_text(until.saturating_sub(now)))
}

/// English remaining time for UI messages.
pub fn remaining_time_en(until: Timestamp, now: Timestamp) -> String {
    let ms = until.saturating_sub(now);
    if ms < 60_000 {
        return "under 1m".into();
    }
    let minutes = ms.div_ceil(60_000);
    let (days, hours, minutes) = (minutes / 1_440, minutes / 60 % 24, minutes % 60);
    if days > 0 {
        if hours > 0 { format!("{days}d {hours}h") } else { format!("{days}d") }
    } else if hours > 0 {
        if minutes > 0 { format!("{hours}h {minutes}m") } else { format!("{hours}h") }
    } else {
        format!("{minutes}m")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentKind {
    Codex,
    Claude,
    Cursor,
    Grok,
    OpenCode,
    Devin,
    DeepSeek,
    Sakana,
    Other(String),
}

impl AgentKind {
    pub fn runtime_name(&self) -> &str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Cursor => "cursor",
            Self::Grok => "grok",
            Self::OpenCode => "opencode",
            Self::Devin => "devin",
            Self::DeepSeek => "deepseek",
            Self::Sakana => "sakana",
            Self::Other(name) => name,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GoalStatus {
    Active,
    Paused,
    Blocked,
    #[serde(alias = "usage_limited")]
    UsageLimited,
    #[serde(alias = "budget_limited")]
    BudgetLimited,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadGoal {
    pub objective: String,
    pub status: GoalStatus,
    #[serde(default, alias = "tokensUsed")]
    pub tokens_used: u64,
    #[serde(default, alias = "tokenBudget", skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    #[serde(default, alias = "timeUsedSeconds")]
    pub time_used_seconds: u64,
}

impl ThreadGoal {
    pub(crate) fn active(objective: String) -> Self {
        Self { objective, status: GoalStatus::Active, tokens_used: 0, token_budget: None, time_used_seconds: 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<ThreadGoal>,
    pub id: SessionId,
    pub agent: AgentKind,
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_from_provider: bool,
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<crate::agent::location::Location>,
    pub git: Option<GitContext>,
    pub parent: Option<SessionId>,
    pub model: ModelSelection,
    pub turns: Vec<Turn>,
    pub pending_approvals: Vec<ApprovalRequest>,
    pub usage: TokenUsage,
    pub context: Option<ContextWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_updated_at: Option<Timestamp>,
    /// 圧縮を始めた時刻。圧縮中だけ入る。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacting_since: Option<Timestamp>,
    pub started_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
}

/// branch と worktree は M3 で cwd から取る。今は常に None。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitContext {
    pub branch: Option<String>,
    pub worktree: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelection {
    pub model: Option<String>,
    pub effort: Option<ReasoningEffort>,
    pub service_tier: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReasoningEffort {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub index: u32,
    pub status: TurnStatus,
    pub started_at: Option<Timestamp>,
    pub completed_at: Option<Timestamp>,
    pub items: Vec<TurnItem>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub item_times: BTreeMap<usize, ItemTime>,
    #[serde(skip)]
    pub user_message_sends: BTreeMap<usize, String>,
    #[serde(skip)]
    pub user_message_texts: BTreeMap<usize, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_updates: BTreeMap<usize, ToolUpdate>,
    #[serde(default, skip_serializing_if = "TurnEventIds::is_empty")]
    pub event_ids: TurnEventIds,
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reported_usage: Vec<ReportedUsage>,
    pub checkpoint: Option<CheckpointRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemTime {
    pub started_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Event sequence numbers identify the original turn and work items across projections.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEventIds {
    pub turn: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub work_items: BTreeMap<usize, (u64, usize)>,
    #[serde(skip)]
    pub(crate) image_items: BTreeMap<usize, String>,
}

impl TurnEventIds {
    fn is_empty(&self) -> bool {
        self.turn.is_none() && self.work_items.is_empty()
    }

    pub(crate) fn shift_work_items(&mut self, count: usize) {
        self.image_items = std::mem::take(&mut self.image_items).into_iter()
            .map(|(index, id)| (index + count, id)).collect();
        self.work_items = std::mem::take(&mut self.work_items).into_iter()
            .map(|(index, id)| (index + count, id)).collect();
    }
}

/// The last lifecycle event per tool, indexed by its position in `Turn::items`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUpdate {
    pub(crate) order: usize,
    pub(crate) finished: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) operation: Option<ToolOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<crate::agent::ItemOutcome>,
    // Full replay retains the result for export. The underlying event owns the serialized copy.
    #[serde(skip)]
    pub output: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ToolOperation {
    Command,
    Edit,
    Read,
    Write,
    Tool,
}

impl Turn {
    pub(crate) fn record_item_time(&mut self, slot: usize, at: Timestamp) {
        if at == 0 { return; }
        self.item_times.entry(slot).and_modify(|time| {
            time.started_at = time.started_at.min(at);
            time.updated_at = time.updated_at.max(at);
        }).or_insert(ItemTime { started_at: at, updated_at: at });
    }

    pub(crate) fn shift_item_times(&mut self, from: usize, count: usize) {
        if count == 0 { return; }
        self.item_times = std::mem::take(&mut self.item_times).into_iter()
            .map(|(index, time)| (if index >= from { index + count } else { index }, time)).collect();
    }

    pub(crate) fn remember_user_message(&mut self, slot: usize) {
        if let Some(TurnItem::UserMessage { text }) = self.items.get(slot) {
            self.user_message_texts.insert(slot, text.clone());
        } else {
            self.user_message_texts.remove(&slot);
        }
    }

    pub(crate) fn remember_user_messages(&mut self) {
        self.user_message_texts.clear();
        for slot in 0..self.items.len() {
            self.remember_user_message(slot);
        }
    }

    pub(crate) fn prepend_user_message(&mut self, text: String) {
        self.items.insert(0, TurnItem::UserMessage { text: text.clone() });
        self.shift_item_times(0, 1);
        self.event_ids.shift_work_items(1);
        self.user_message_sends = std::mem::take(&mut self.user_message_sends).into_iter()
            .map(|(index, id)| (index + 1, id)).collect();
        self.user_message_texts = std::mem::take(&mut self.user_message_texts).into_iter()
            .map(|(index, text)| (index + 1, text)).collect();
        self.user_message_texts.insert(0, text);
        self.tool_updates = std::mem::take(&mut self.tool_updates).into_iter()
            .map(|(index, update)| (index + 1, update)).collect();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnStatus {
    Running,
    Completed,
    Interrupted,
    Failed(ErrorClass),
    WaitingApproval,
    Unknown,
}

pub fn thread_status_label(status: &str) -> &'static str {
    match status {
        "starting" => "起動中",
        "running" => "実行中",
        "waitingApproval" | "attention" => "要対応",
        "completed" => "完了",
        "failed" => "失敗",
        "interrupted" | "exited" => "停止",
        _ => "",
    }
}

impl TurnStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Running | Self::WaitingApproval)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnItem {
    UserMessage { text: String },
    AssistantMessage { text: String },
    Notice { text: String },
    ApprovalReview(ApprovalReview),
    Reasoning { text: String },
    Command {
        command: String,
        #[serde(default, flatten)]
        context: CommandContext,
        exit_code: Option<i32>,
        output: Option<String>,
        /// 終わり方。無い（古い履歴や実行中）のは未指定。終了コード 0 と決めない。
        #[serde(default, skip_serializing_if = "CommandEnd::is_unspecified")]
        end: CommandEnd,
    },
    FileChange {
        path: PathBuf,
        additions: Option<u32>,
        deletions: Option<u32>,
    },
    McpCall { server: String, tool: String },
    Hook(HookRun),
    HookContext(HookContext),
    OtherTool { name: String },
    Plan { steps: Vec<PlanStep> },
    Subagent { child: SessionId },
    ProviderSubagent(crate::subagents::Report),
    Attachment { path: PathBuf },
    OutputPreviews { previews: Vec<crate::session::conversation_preview::Preview> },
    OutputImages { images: Vec<crate::session::conversation_image::ConversationImage>, tool: bool },
    Error { class: ErrorClass, message: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRun {
    pub event: String,
    pub label: String,
    pub status: crate::agent::HookStatus,
    pub exit_code: Option<i32>,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HookContext {
    pub event: String,
    pub text: String,
}

impl HookRun {
    /// Stop フックが止めずに続けさせたときにエージェントへ渡した指示。
    pub fn continuation(&self) -> Option<String> {
        if self.event != "Stop" || self.status != crate::agent::HookStatus::Blocked {
            return None;
        }

        let output = self.output.trim();
        if output.starts_with('{') {
            return Some(
                serde_json::from_str::<serde_json::Value>(output)
                    .ok()
                    .and_then(|value| value.get("reason").and_then(serde_json::Value::as_str).map(str::to_owned))
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
            );
        }
        Some(output.to_owned())
    }

    pub fn heading(&self) -> String {
        if self.label.is_empty() || self.label == self.event {
            self.event.clone()
        } else if let Some(detail) = self.label.strip_prefix(&self.event).and_then(|label| label.strip_prefix(':')) {
            format!("{} · {detail}", self.event)
        } else {
            format!("{} · {}", self.event, self.label)
        }
    }
}

/// コマンドの終わり方。未指定は実行中か、古い履歴で結果が分からないとき。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandEnd {
    #[default]
    Unspecified,
    Finished,
    Succeeded,
    Rejected,
    Failed,
}

impl CommandEnd {
    pub fn is_unspecified(&self) -> bool {
        matches!(self, Self::Unspecified)
    }
}

/// 計画は型名だけを置いている。ステップは本文と閉じた状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub text: String,
    pub status: PlanStepStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalReview {
    pub id: String,
    pub thread_id: String,
    pub decision: ApprovalReviewDecision,
    pub reason: Option<String>,
    pub risk_level: Option<String>,
    pub action: serde_json::Value,
    /// Codex protocol payload for confirming this specific denial.
    pub(crate) denied_event: Option<serde_json::Value>,
}

impl ApprovalReview {
    pub fn can_retry(&self) -> bool {
        self.decision == ApprovalReviewDecision::Denied && self.denied_event.is_some()
    }

    pub fn action_text(&self) -> String {
        use serde_json::Value;
        fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
            value.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
        }
        let action = &self.action;
        let cwd = field(action, "cwd").map(|cwd| format!("\n作業フォルダ: {cwd}")).unwrap_or_default();
        let text = match field(action, "type").unwrap_or("") {
            "command" => format!("コマンド: {}{cwd}", field(action, "command").unwrap_or("(不明)")),
            "execve" => {
                let argv = action.get("argv").and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_str).collect::<Vec<_>>()).unwrap_or_default();
                let program = field(action, "program").or_else(|| field(action, "executable"));
                let (name, args) = match (program, argv.first().copied()) {
                    (Some(program), _) => (program, if argv.is_empty() { &[][..] } else { &argv[1..] }),
                    (None, Some(first)) => (first, &argv[1..]),
                    (None, None) => ("(不明)", &[][..]),
                };
                format!("実行: {}{}{cwd}", name, if args.is_empty() { String::new() } else { format!(" {}", args.join(" ")) })
            }
            "writeStdin" | "write_stdin" => {
                let input = field(action, "stdin").or_else(|| field(action, "input")).or_else(|| field(action, "chars")).unwrap_or("");
                let summary = input.chars().take(120).collect::<String>();
                let process = action.get("processId").or_else(|| action.get("process_id")).map(|v| format!("\nプロセス: {v}")).unwrap_or_default();
                format!("端末への入力: {}{process}{cwd}", if input.chars().count() > 120 { format!("{summary}…") } else { summary })
            }
            "applyPatch" | "apply_patch" => {
                let files = action.get("files").and_then(Value::as_array).map(|files| {
                    files.iter().map(|file| file.as_str().or_else(|| field(file, "path")).unwrap_or("(不明)").to_owned()).collect::<Vec<_>>()
                }).or_else(|| action.get("files").and_then(Value::as_object).map(|files| files.keys().cloned().collect()))
                    .or_else(|| field(action, "patch").map(|patch| {
                        patch.lines().filter_map(|line| {
                            ["*** Update File: ", "*** Add File: ", "*** Delete File: ", "*** Move to ", "+++ b/"]
                                .iter().find_map(|prefix| line.strip_prefix(prefix)).map(str::to_owned)
                        }).collect::<Vec<_>>()
                    }));
                let names = files.map(|files| {
                    let shown = files.iter().take(5).map(String::as_str).collect::<Vec<_>>();
                    let rest = files.len().saturating_sub(shown.len());
                    format!("{}{}", shown.join("、"), if rest > 0 { format!("、ほか {rest} 件") } else { String::new() })
                }).filter(|names| !names.is_empty()).unwrap_or_else(|| "対象ファイル".to_owned());
                format!("ファイル変更: {names}")
            }
            "networkAccess" | "network_access" => {
                let target = field(action, "target").map(str::to_owned).unwrap_or_else(|| {
                    let protocol = field(action, "protocol").unwrap_or("https");
                    let host = field(action, "host").unwrap_or("(不明)");
                    let port = action.get("port").map(|v| format!(":{v}")).unwrap_or_default();
                    format!("{protocol}://{host}{port}")
                });
                format!("ネットワーク接続: {target}")
            }
            "mcpToolCall" | "mcp_tool_call" => format!("MCP: {} / {}", field(action, "server").unwrap_or("(不明)"),
                field(action, "toolName").or_else(|| field(action, "tool_name")).or_else(|| field(action, "toolTitle")).or_else(|| field(action, "tool_title")).unwrap_or("(不明)")),
            "requestPermissions" | "request_permissions" => {
                let mut details = Vec::new();
                if let Some(permissions) = action.get("permissions") {
                    if let Some(fs) = permissions.get("fileSystem").or_else(|| permissions.get("file_system")).filter(|v| !v.is_null()) {
                        if let Some(entries) = fs.get("entries").and_then(Value::as_array).filter(|v| !v.is_empty()) {
                            let shown = entries.iter().take(5).map(|entry| {
                                let access = field(entry, "access").unwrap_or("ファイル");
                                let path_value = entry.get("path");
                                let path = path_value.and_then(Value::as_object).map(|path| {
                                    match path.get("type").and_then(Value::as_str).unwrap_or("") {
                                        "path" => path.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("(不明)").to_owned(),
                                        "glob_pattern" => path.get("pattern").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("(不明)").to_owned(),
                                        "special" => path.get("value").and_then(Value::as_object).map(|value| {
                                            ["kind", "subpath", "path"].iter().filter_map(|key| value.get(*key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(|v| if *key == "kind" { v.to_owned() } else { format!("{key}: {v}") })).collect::<Vec<_>>().join(" / ")
                                        }).filter(|v| !v.is_empty()).unwrap_or_else(|| "special".into()),
                                        _ => "(不明)".into(),
                                    }
                                }).or_else(|| path_value.and_then(Value::as_str).map(str::to_owned))
                                    .or_else(|| field(entry, "representation").map(str::to_owned)).unwrap_or_else(|| "(不明)".into());
                                format!("{access}: {path}")
                            }).collect::<Vec<_>>();
                            details.extend(shown);
                            if entries.len() > 5 { details.push(format!("ほか {} 件", entries.len() - 5)); }
                        } else {
                            for (key, label) in [("read", "読み取り"), ("write", "書き込み")] {
                                if let Some(paths) = fs.get(key).and_then(Value::as_array).filter(|v| !v.is_empty()) {
                                    details.push(format!("{label}: {}", paths.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("、")));
                                }
                            }
                        }
                    }
                    if permissions.pointer("/network/enabled").and_then(Value::as_bool) == Some(true) { details.push("ネットワーク".into()); }
                }
                if let Some(reason) = field(action, "reason").or_else(|| self.reason.as_deref().filter(|s| !s.is_empty())) { details.push(format!("理由: {reason}")); }
                format!("権限の要求: {}", if details.is_empty() { "詳細を確認してください".into() } else { details.join("・") })
            }
            _ => format!("{}: 操作の詳細を確認してください", field(action, "type").unwrap_or("不明な操作")),
        };
        const MAX_BYTES: usize = 1500;
        if text.len() <= MAX_BYTES { return text; }
        let mut end = MAX_BYTES - 3;
        while !text.is_char_boundary(end) { end -= 1; }
        format!("{}...", &text[..end])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalReviewDecision {
    InProgress,
    Approved,
    Denied,
    TimedOut,
    Aborted,
}

impl ApprovalReviewDecision {
    pub fn label(self) -> &'static str {
        match self {
            Self::InProgress => "自動審査 · 審査中",
            Self::Approved => "自動審査 · 許可",
            Self::Denied => "自動審査 · 拒否",
            Self::TimedOut => "自動審査 · 時間切れ",
            Self::Aborted => "自動審査 · 中断",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub kind: ApprovalKind,
    pub detail: String,
    pub requested_at: Option<Timestamp>,
    #[serde(default)]
    pub call_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalKind {
    Command,
    FilePatch,
    Permissions,
    UserInput,
}

/// 送信と設定側。ログからは読まない。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PermissionMode {
    Supervised,
    AutoEdits,
    AutoReview,
    Auto,
    FullAccess,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input: u64,
    pub cached_input: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
}

impl TokenUsage {
    // Codex includes cached reads in inputTokens. Pricing expects disjoint counts.
    pub(crate) fn codex_uncached(mut self) -> Self {
        self.input = self.input.saturating_sub(self.cached_input);
        self
    }

    pub(crate) fn keep_max(&mut self, other: &Self) {
        self.input = self.input.max(other.input);
        self.cached_input = self.cached_input.max(other.cached_input);
        self.cache_write = self.cache_write.max(other.cache_write);
        self.output = self.output.max(other.output);
        self.reasoning = self.reasoning.max(other.reasoning);
    }

    pub(crate) fn add(&mut self, other: &Self) {
        self.input = self.input.saturating_add(other.input);
        self.cached_input = self.cached_input.saturating_add(other.cached_input);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.output = self.output.saturating_add(other.output);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
    }

    pub fn saturating_sub(&self, other: &Self) -> Self {
        Self {
            input: self.input.saturating_sub(other.input),
            cached_input: self.cached_input.saturating_sub(other.cached_input),
            cache_write: self.cache_write.saturating_sub(other.cache_write),
            output: self.output.saturating_sub(other.output),
            reasoning: self.reasoning.saturating_sub(other.reasoning),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedUsage {
    pub request: Option<(String, String)>,
    pub model: String,
    pub usage: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextWindow {
    pub used: u64,
    /// Claude のログに上限は無い。そのときは None。
    pub max: Option<u64>,
    /// 起動時に確定した目印の位置。0 は目印なし、None は設定未取得。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorClass {
    UsageLimit,
    Provider,
    Transport,
    Permission,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRef {
    pub git_ref: String,
    pub commit: String,
}

#[cfg(test)]
mod tests;
