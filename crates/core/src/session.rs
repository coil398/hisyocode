use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::scan::{
    Agent, ClaudeEnd, ClaudeMarker, CodexEnd, GrokEnd, GrokMarker, LogLine, OpenCodeEnd, OpenCodeMarker,
    Permit, Turn as ScanTurn,
};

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
    /// 送信前の圧縮を始めた時刻。圧縮中だけ入る。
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

    pub(crate) fn prepend_user_message(&mut self, text: String) {
        self.items.insert(0, TurnItem::UserMessage { text });
        self.shift_item_times(0, 1);
        self.event_ids.shift_work_items(1);
        self.user_message_sends = std::mem::take(&mut self.user_message_sends).into_iter()
            .map(|(index, id)| (index + 1, id)).collect();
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
    OutputPreviews { previews: Vec<crate::conversation_preview::Preview> },
    OutputImages { images: Vec<crate::conversation_image::ConversationImage>, tool: bool },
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

/// scan が埋めた項目を移す。git と checkpoint は空。service tier はログから読まない。
pub fn from_agent(agent: &Agent) -> Session {
    Session {
        goal: agent.thread_goal.clone(),
        id: session_id(agent),
        agent: agent_kind(&agent.runtime),
        title: nonempty(&agent.name),
        title_from_provider: agent.title_from_provider,
        cwd: nonempty(&agent.cwd).map(PathBuf::from),
        location: crate::agent::location::unc_linux(&agent.path)
            .map(|(distro, _)| crate::agent::location::Location::Wsl { distro }),
        git: None,
        parent: nonempty(&agent.parent_id).map(SessionId),
        model: ModelSelection {
            model: nonempty(&agent.model),
            effort: agent.codex.effort.clone().or(agent.claude.effort.clone()),
            service_tier: None,
            provider: nonempty(&agent.provider),
        },
        turns: turns_from(agent),
        pending_approvals: approvals(&agent.permit),
        usage: usage_of(agent),
        context: context_window(agent),
        context_updated_at: agent.codex.context_at.or(agent.claude.context_at),
        compacting_since: None,
        started_at: stamp(agent.started_at),
        updated_at: stamp(agent.last_beat_at),
    }
}

fn context_window(agent: &Agent) -> Option<ContextWindow> {
    if let Some(used) = agent.codex.context_used.filter(|_| agent.codex.saw_window) {
        return Some(ContextWindow {
            used,
            max: Some(agent.codex.context_max),
            auto_compact_threshold: None,
        });
    }
    if let Some(used) = agent.claude.context_used {
        return Some(ContextWindow {
            used,
            max: None,
            auto_compact_threshold: None,
        });
    }
    if agent.grok.context_used > 0 {
        return Some(ContextWindow {
            used: agent.grok.context_used,
            max: None,
            auto_compact_threshold: None,
        });
    }
    if agent.opencode.context_used > 0 {
        return Some(ContextWindow {
            used: agent.opencode.context_used,
            max: None,
            auto_compact_threshold: None,
        });
    }
    None
}

fn session_id(agent: &Agent) -> SessionId {
    SessionId(crate::scan::scan_session_id(agent).to_owned())
}

fn agent_kind(runtime: &str) -> AgentKind {
    match runtime.to_ascii_lowercase().as_str() {
        "codex" => AgentKind::Codex,
        "claude" => AgentKind::Claude,
        "cursor" => AgentKind::Cursor,
        "grok" => AgentKind::Grok,
        "opencode" => AgentKind::OpenCode,
        "devin" => AgentKind::Devin,
        "deepseek" => AgentKind::DeepSeek,
        "sakana" => AgentKind::Sakana,
        _ => AgentKind::Other(runtime.to_string()),
    }
}

fn nonempty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// scan は未設定の時刻を 0 にする。
fn stamp(ms: u64) -> Option<Timestamp> {
    if ms == 0 {
        None
    } else {
        Some(ms)
    }
}

/// scan の状態はセッション全体で一つ。最後の turn にだけ載せる。
/// idle と done は完了。interrupted は中断。
/// error は種別が無いので Failed(Unknown)。waiting は承認待ち以外の待ちも含む。
fn turn_status(status: &str) -> TurnStatus {
    match status {
        "running" => TurnStatus::Running,
        "waiting" => TurnStatus::WaitingApproval,
        "idle" | "done" => TurnStatus::Completed,
        "interrupted" => TurnStatus::Interrupted,
        "error" => TurnStatus::Failed(ErrorClass::Unknown),
        _ => TurnStatus::Unknown,
    }
}

/// `cached` は cache read と cache creation の合算。cache_write は分かれていない。
fn usage_of(agent: &Agent) -> TokenUsage {
    let stats = &agent.token_stats;
    TokenUsage {
        input: stats.input,
        cached_input: stats.cached,
        cache_write: 0,
        output: stats.output,
        reasoning: stats.reason,
    }
}

fn approvals(permit: &Permit) -> Vec<ApprovalRequest> {
    if permit.kind.is_empty() {
        return Vec::new();
    }
    let (kind, detail) = match permit.kind.as_str() {
        "exec" => (ApprovalKind::Command, permit_detail(permit)),
        "patch" => (ApprovalKind::FilePatch, permit_detail(permit)),
        "perm" => (ApprovalKind::Permissions, permit_detail(permit)),
        "input" => (ApprovalKind::UserInput, permit_detail(permit)),
        other => {
            let detail = permit_detail(permit);
            let detail = if detail.is_empty() {
                other.to_string()
            } else {
                format!("{other}: {detail}")
            };
            (ApprovalKind::Command, detail)
        }
    };
    vec![ApprovalRequest {
        kind,
        detail,
        requested_at: None,
        call_id: permit.call_id.clone(),
    }]
}

fn permit_detail(permit: &Permit) -> String {
    if !permit.detail.is_empty() {
        permit.detail.clone()
    } else {
        permit.title.clone()
    }
}

/// Codex に task 境界があるときは発話の区切りよりそちらを使う。無いときは 1 user 発話が 1 turn。
fn turns_from(agent: &Agent) -> Vec<Turn> {
    if agent.runtime.eq_ignore_ascii_case("codex") && !agent.codex.markers.is_empty() {
        return native_codex_turns(agent);
    }
    if agent.runtime.eq_ignore_ascii_case("claude") && !agent.claude.markers.is_empty() {
        return claude_turns(agent);
    }
    if agent.runtime.eq_ignore_ascii_case("grok") && !agent.grok.markers.is_empty() {
        return grok_turns(agent);
    }
    if agent.runtime.eq_ignore_ascii_case("opencode")
        && (!agent.opencode.items.is_empty() || !agent.opencode.markers.is_empty())
    {
        return opencode_turns(agent);
    }
    utterance_turns(agent)
}

/// 発話 turn のまま。bash/shell、file 変更、todowrite の Plan は part 時刻が [started, next.started) の turn へ入る。
fn opencode_turns(agent: &Agent) -> Vec<Turn> {
    let mut groups = utterance_groups(agent);
    let last_status = turn_status(&agent.status);
    if groups.is_empty() {
        let mut turn = synthetic_turn(0, agent.started_at, Vec::new());
        turn.status = last_status;
        let mut items = agent.opencode.items.clone();
        items.sort_by_key(|(at, _)| *at);
        turn.items = items.iter().map(|(_, item)| item.clone()).collect();
        for (slot, (at, _)) in items.iter().enumerate() { turn.record_item_time(slot, *at); }
        if let Some((at, class)) = agent.opencode.failed.last() {
            turn.status = TurnStatus::Failed(class.clone());
            turn.completed_at = stamp(*at).or(turn.completed_at);
        }
        return vec![turn];
    }
    let starts: Vec<u64> = groups
        .iter()
        .map(|group| {
            group
                .iter()
                .find(|(_, item)| matches!(item, TurnItem::UserMessage { .. }))
                .or(group.first())
                .map(|(at, _)| *at)
                .unwrap_or(0)
        })
        .collect();
    for timed in &agent.opencode.items {
        if let Some(index) = starts.iter().rposition(|start| timed.0 >= *start) {
            groups[index].push(timed.clone());
        }
    }
    let last = groups.len().saturating_sub(1);
    groups
        .into_iter()
        .enumerate()
        .map(|(index, mut group)| {
            let commands = group
                .iter()
                .filter(|(_, item)| matches!(item, TurnItem::Command { .. }))
                .count();
            let files = group
                .iter()
                .filter(|(_, item)| matches!(item, TurnItem::FileChange { .. }))
                .count();
            let plans = group
                .iter()
                .filter(|(_, item)| matches!(item, TurnItem::Plan { .. }))
                .count();
            group.sort_by_key(|(at, _)| *at);
            let mut turn = turn_from_group(index as u32, group, index == last, &last_status);
            let mut timed: Vec<_> = turn.items.iter().enumerate().map(|(slot, item)|
                (turn.item_times.get(&slot).map_or(0, |time| time.started_at), item.clone())).collect();
            drop_claude_tool_dupes(&mut timed, commands, opencode_shell_name);
            drop_claude_tool_dupes(&mut timed, files, opencode_file_name);
            drop_claude_tool_dupes(&mut timed, plans, opencode_plan_name);
            set_timed_items_except(&mut turn, timed, None);
            let next = starts.get(index + 1).copied();
            if let Some(marker) = opencode_turn_marker(&agent.opencode.markers, index, starts[index], next) {
                apply_opencode_marker(&mut turn, marker, index == last, &last_status);
            }
            if let Some((at, class)) = opencode_turn_failure(&agent.opencode.failed, starts[index], next) {
                turn.status = TurnStatus::Failed(class);
                turn.completed_at = stamp(at).or(turn.completed_at);
            }
            turn
        })
        .collect()
}

fn opencode_turn_marker(
    markers: &[OpenCodeMarker],
    index: usize,
    start: u64,
    next: Option<u64>,
) -> Option<&OpenCodeMarker> {
    markers
        .iter()
        .rev()
        .find(|marker| marker.started_at >= start && next.map(|end| marker.started_at < end).unwrap_or(true))
        .or_else(|| markers.get(index))
}

/// Failed は呼び出し側が後から載せる。finish=stop だけで `time.completed` が無い最後の turn は last_status。
fn apply_opencode_marker(turn: &mut Turn, marker: &OpenCodeMarker, is_last: bool, last_status: &TurnStatus) {
    turn.usage = marker.usage.clone();
    turn.started_at = stamp(marker.started_at).or(turn.started_at);
    let closed = match marker.end {
        OpenCodeEnd::Interrupted => true,
        OpenCodeEnd::Completed => marker.completed_at != 0,
        OpenCodeEnd::Open => false,
    };
    if closed {
        turn.status = match marker.end {
            OpenCodeEnd::Interrupted => TurnStatus::Interrupted,
            _ => TurnStatus::Completed,
        };
        turn.completed_at = stamp(marker.completed_at).or(turn.completed_at);
        return;
    }
    if is_last {
        turn.status = last_status.clone();
        if matches!(turn.status, TurnStatus::Running | TurnStatus::WaitingApproval) {
            turn.completed_at = None;
        }
    }
}

/// この発話の assistant finish/error。ツールの Error 項目では落とさない。
fn opencode_turn_failure(
    failed: &[(u64, ErrorClass)],
    start: u64,
    next: Option<u64>,
) -> Option<(u64, ErrorClass)> {
    failed.iter().rev().find_map(|(at, class)| {
        let in_turn = *at >= start && next.map(|end| *at < end).unwrap_or(true);
        if in_turn { Some((*at, class.clone())) } else { None }
    })
}

fn opencode_shell_name(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    name == "bash" || name == "shell" || name.starts_with("bash ") || name.starts_with("shell ")
}

fn opencode_file_name(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    let head = name.split_once(' ').map(|(head, _)| head).unwrap_or(&name);
    matches!(head, "edit" | "write" | "patch")
}

fn opencode_plan_name(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    name == "todowrite" || name.starts_with("todowrite ")
}

/// 区切りは発話のまま。状態と時刻は updates.jsonl の印を添字で重ねる。
fn grok_turns(agent: &Agent) -> Vec<Turn> {
    let groups = utterance_groups(agent);
    let last = groups.len().saturating_sub(1);
    let last_status = turn_status(&agent.status);
    groups
        .into_iter()
        .enumerate()
        .map(|(index, group)| {
            let is_last = index == last;
            let mut turn = turn_from_group(index as u32, group.clone(), is_last, &last_status);
            if let Some(marker) = agent.grok.markers.get(index) {
                overlay_grok(&mut turn, &group, marker, is_last, &last_status, agent.last_beat_at);
            }
            turn
        })
        .collect()
}

fn overlay_grok(
    turn: &mut Turn,
    group: &[(u64, TurnItem)],
    marker: &GrokMarker,
    is_last: bool,
    last_status: &TurnStatus,
    last_beat_at: u64,
) {
    if !marker.items.is_empty() {
        let mut merged = group.to_vec();
        merged.extend(marker.items.iter().cloned());
        merged.sort_by_key(|(at, _)| *at);
        let commands = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::Command { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, commands, grok_exec_tool);
        let files = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::FileChange { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, files, grok_file_tool);
        let plans = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::Plan { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, plans, grok_plan_tool);
        set_timed_items_except(turn, merged, Some(last_beat_at));
    } else {
        set_timed_items_except(turn, group.to_vec(), Some(last_beat_at));
    }
    turn.usage = marker.usage.clone();
    if matches!(marker.end, GrokEnd::Open) && is_last {
        turn.status = last_status.clone();
    } else {
        turn.status = match &marker.end {
            GrokEnd::Interrupted => TurnStatus::Interrupted,
            GrokEnd::Completed => TurnStatus::Completed,
            GrokEnd::Failed(class) => TurnStatus::Failed(class.clone()),
            GrokEnd::Open => turn.status.clone(),
        };
    }
    turn.completed_at = match turn.status {
        TurnStatus::Running | TurnStatus::WaitingApproval => None,
        _ => stamp(marker.completed_at).or(turn.completed_at),
    };
    // 時刻の無い chat_history 行は全員 last_beat_at になる。それは発話の開始時刻ではない。
    let user_at = group
        .iter()
        .find(|(_, item)| matches!(item, TurnItem::UserMessage { .. }))
        .map(|(at, _)| *at)
        .filter(|at| *at != 0 && *at != last_beat_at);
    turn.started_at = user_at
        .and_then(stamp)
        .or_else(|| stamp(marker.started_at))
        .or(turn.started_at);
}

/// 区切りは発話のまま。状態・終了時刻・エラーを parser の印から重ねる。印は user 行の時刻で突き合わせる。
fn claude_turns(agent: &Agent) -> Vec<Turn> {
    let groups = utterance_groups(agent);
    let last = groups.len().saturating_sub(1);
    let last_status = turn_status(&agent.status);
    groups
        .into_iter()
        .enumerate()
        .map(|(index, group)| {
            let user_at = group
                .iter()
                .find(|(_, item)| matches!(item, TurnItem::UserMessage { .. }))
                .map(|(at, _)| *at);
            let marker = user_at.and_then(|at| agent.claude.markers.iter().find(|m| m.started_at == at));
            let is_last = index == last;
            let mut turn = turn_from_group(index as u32, group.clone(), is_last, &last_status);
            if let Some(marker) = marker {
                overlay_claude(&mut turn, &group, marker, is_last, &last_status);
            }
            turn
        })
        .collect()
}

fn overlay_claude(
    turn: &mut Turn,
    timed: &[(u64, TurnItem)],
    marker: &ClaudeMarker,
    is_last: bool,
    last_status: &TurnStatus,
) {
    if !marker.items.is_empty() {
        let mut merged = timed.to_vec();
        merged.extend(marker.items.iter().cloned());
        merged.sort_by_key(|(at, _)| *at);
        // ツール名だけの複製を、足した本数だけ外す。
        let commands = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::Command { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, commands, |name| name == "Bash");
        let files = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::FileChange { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, files, claude_edit_tool);
        let plans = marker
            .items
            .iter()
            .filter(|(_, item)| matches!(item, TurnItem::Plan { .. }))
            .count();
        drop_claude_tool_dupes(&mut merged, plans, |name| name == "TodoWrite");
        set_timed_items_except(turn, merged, None);
    }
    turn.usage = marker.usage.clone();
    turn.reported_usage = marker.reported_usage.clone();
    for error in &marker.errors {
        let slot = turn.items.len();
        turn.items.push(error.clone());
        turn.record_item_time(slot, marker.completed_at);
    }
    let live = is_last && matches!(last_status, TurnStatus::Running | TurnStatus::WaitingApproval);
    turn.status = match &marker.end {
        ClaudeEnd::Failed(class) => TurnStatus::Failed(class.clone()),
        ClaudeEnd::Interrupted => TurnStatus::Interrupted,
        _ if live => last_status.clone(),
        ClaudeEnd::Completed => TurnStatus::Completed,
        ClaudeEnd::Open => turn.status.clone(),
    };
    turn.completed_at = match turn.status {
        TurnStatus::Running | TurnStatus::WaitingApproval => None,
        _ => stamp(marker.completed_at).or(turn.completed_at),
    };
}

fn claude_edit_tool(name: &str) -> bool {
    matches!(name, "Edit" | "MultiEdit" | "Write" | "NotebookEdit")
}

fn grok_exec_tool(name: &str) -> bool {
    matches!(name, "execute" | "run_terminal_command")
}

fn grok_file_tool(name: &str) -> bool {
    matches!(name, "edit" | "search_replace" | "write")
}

fn grok_plan_tool(name: &str) -> bool {
    matches!(name, "plan" | "todo_write" | "think")
}

/// 同じツール名の OtherTool と、ツール名だけの AssistantMessage を `count` 件外す。
fn drop_claude_tool_dupes(items: &mut Vec<(u64, TurnItem)>, count: usize, is_name: impl Fn(&str) -> bool) {
    if count == 0 {
        return;
    }
    let mut tools = count;
    let mut names = count;
    items.retain(|item| {
        if tools > 0 && matches!(&item.1, TurnItem::OtherTool { name } if is_name(name)) {
            tools -= 1;
            return false;
        }
        if names > 0 && matches!(&item.1, TurnItem::AssistantMessage { text } if is_name(text)) {
            names -= 1;
            return false;
        }
        true
    });
}

fn set_timed_items_except(turn: &mut Turn, timed: Vec<(u64, TurnItem)>, excluded: Option<u64>) {
    turn.items.clear(); turn.item_times.clear();
    for (at, item) in timed { let slot = turn.items.len(); turn.items.push(item); if excluded != Some(at) { turn.record_item_time(slot, at); } }
}

fn native_codex_turns(agent: &Agent) -> Vec<Turn> {
    let markers = &agent.codex.markers;
    let utterances = timed_items(agent);
    let starts: Vec<u64> = markers.iter().map(|marker| marker.started_at.unwrap_or(marker.at)).collect();
    let last = markers.len().saturating_sub(1);
    let permit = !agent.permit.kind.is_empty();
    markers
        .iter()
        .enumerate()
        .map(|(index, marker)| {
            let in_span = |at: u64| {
                let before_next = starts.get(index + 1).map(|next| at < *next).unwrap_or(true);
                (index == 0 || at >= starts[index]) && before_next
            };
            let mut timed: Vec<(u64, TurnItem)> = utterances
                .iter()
                .filter(|(at, _)| in_span(*at))
                .cloned()
                .collect();
            timed.extend(agent.codex.extras.iter().filter(|(at, _)| in_span(*at)).cloned());
            timed.sort_by_key(|(at, _)| *at);
            let usage = sum_usage(&agent.codex.usages, in_span);
            let items: Vec<TurnItem> = timed.iter().map(|(_, item)| item.clone()).collect();
            let item_times = timed.iter().enumerate().filter(|(_, (at, _))| *at > 0)
                .map(|(slot, (at, _))| (slot, ItemTime { started_at: *at, updated_at: *at })).collect();
            let status = codex_status(
                &marker.end,
                &items,
                index == last && permit,
                index == last && agent.status == "running",
            );
            let completed_at = match status {
                TurnStatus::Running | TurnStatus::WaitingApproval => None,
                _ => marker.completed_at.and_then(stamp),
            };
            Turn {
                index: index as u32,
                status,
                started_at: stamp(starts[index]),
                completed_at,
                items,
                item_times,
                usage,
                user_message_sends: Default::default(),
                tool_updates: Default::default(),
                event_ids: Default::default(),
                reported_usage: Vec::new(),
                checkpoint: None,
            }
        })
        .collect()
}

fn codex_status(end: &CodexEnd, items: &[TurnItem], permit: bool, running: bool) -> TurnStatus {
    if let Some(class) = items.iter().rev().find_map(|item| match item {
        TurnItem::Error { class, .. } => Some(class.clone()),
        _ => None,
    }) {
        return TurnStatus::Failed(class);
    }
    match end {
        CodexEnd::Failed(class) => TurnStatus::Failed(class.clone()),
        CodexEnd::Interrupted => TurnStatus::Interrupted,
        CodexEnd::Completed => TurnStatus::Completed,
        CodexEnd::Open if permit => TurnStatus::WaitingApproval,
        CodexEnd::Open if running => TurnStatus::Running,
        CodexEnd::Open => TurnStatus::Interrupted,
    }
}

fn sum_usage(events: &[(u64, TokenUsage)], in_span: impl Fn(u64) -> bool) -> Option<TokenUsage> {
    let mut total = TokenUsage {
        input: 0,
        cached_input: 0,
        cache_write: 0,
        output: 0,
        reasoning: 0,
    };
    let mut saw = false;
    for (at, usage) in events {
        if !in_span(*at) {
            continue;
        }
        saw = true;
        total.input = total.input.saturating_add(usage.input);
        total.cached_input = total.cached_input.saturating_add(usage.cached_input);
        total.cache_write = total.cache_write.saturating_add(usage.cache_write);
        total.output = total.output.saturating_add(usage.output);
        total.reasoning = total.reasoning.saturating_add(usage.reasoning);
    }
    if saw { Some(total) } else { None }
}

/// user より前の項目は UserMessage 無しの turn 0。
fn utterance_turns(agent: &Agent) -> Vec<Turn> {
    let items = timed_items(agent);
    let mut turns = if items.is_empty() {
        if agent.status.is_empty() {
            Vec::new()
        } else {
            let mut turn = synthetic_turn(0, agent.started_at, Vec::new());
            turn.status = turn_status(&agent.status);
            vec![turn]
        }
    } else {
        let groups = group_by_utterance(items);
        let last = groups.len().saturating_sub(1);
        let last_status = turn_status(&agent.status);
        groups
            .into_iter()
            .enumerate()
            .map(|(index, group)| turn_from_group(index as u32, group, index == last, &last_status))
            .collect()
    };
    // Devin の message 合計は token_stats に既にある。発話が一つのときだけ turn に載せる。
    if agent.runtime.eq_ignore_ascii_case("devin") && turns.len() == 1 {
        let usage = usage_of(agent);
        if usage.input > 0 || usage.cached_input > 0 || usage.output > 0 || usage.reasoning > 0 {
            turns[0].usage = Some(usage);
        }
    }
    turns
}

fn utterance_groups(agent: &Agent) -> Vec<Vec<(u64, TurnItem)>> {
    group_by_utterance(timed_items(agent))
}

fn group_by_utterance(items: Vec<(u64, TurnItem)>) -> Vec<Vec<(u64, TurnItem)>> {
    let mut groups: Vec<Vec<(u64, TurnItem)>> = Vec::new();
    let mut cur: Vec<(u64, TurnItem)> = Vec::new();
    for (at, item) in items {
        if matches!(item, TurnItem::UserMessage { .. }) && !cur.is_empty() {
            groups.push(std::mem::take(&mut cur));
        }
        cur.push((at, item));
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    groups
}

fn timed_items(agent: &Agent) -> Vec<(u64, TurnItem)> {
    let mut items = Vec::new();
    for turn in &agent.turns {
        for item in items_of_turn(turn) {
            items.push((turn.at, item));
        }
    }
    for log in &agent.logs {
        if is_tool_log(agent, log) {
            items.push((
                log.at,
                TurnItem::OtherTool {
                    name: tool_name(&log.text),
                },
            ));
        } else if log.role == "reasoning" {
            if log.text.is_empty() || reasoning_kept(&agent.turns, &log.text) {
                continue;
            }
            items.push((
                log.at,
                TurnItem::Reasoning {
                    text: log.text.clone(),
                },
            ));
        }
    }
    // Cursor Desktop はヘッダーの並びを会話順として保存する。
    if !crate::scan::is_cursor_desktop(agent) {
        items.sort_by_key(|(at, _)| *at);
    }
    items
}

fn turn_from_group(
    index: u32,
    group: Vec<(u64, TurnItem)>,
    is_last: bool,
    last_status: &TurnStatus,
) -> Turn {
    let mut status = if is_last {
        last_status.clone()
    } else {
        TurnStatus::Completed
    };
    let started_at = group
        .iter()
        .find(|(_, item)| matches!(item, TurnItem::UserMessage { .. }))
        .or(group.first())
        .and_then(|(at, _)| stamp(*at));
    let completed_at = match status {
        TurnStatus::Running => None,
        _ => group.last().and_then(|(at, _)| stamp(*at)),
    };
    let item_times = group.iter().enumerate().filter(|(_, (at, _))| *at > 0)
        .map(|(slot, (at, _))| (slot, ItemTime { started_at: *at, updated_at: *at })).collect();
    let items: Vec<TurnItem> = group.into_iter().map(|(_, item)| item).collect();
    // failed の Error 項目があるとき、Unknown をその種別に置き換える。
    if is_last && matches!(status, TurnStatus::Failed(_)) {
        if let Some(class) = items.iter().rev().find_map(|item| match item {
            TurnItem::Error { class, .. } => Some(class.clone()),
            _ => None,
        }) {
            status = TurnStatus::Failed(class);
        }
    }
    Turn {
        index,
        status,
        started_at,
        completed_at,
        items,
        item_times,
        usage: None,
        user_message_sends: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        checkpoint: None,
    }
}

fn items_of_turn(turn: &ScanTurn) -> Vec<TurnItem> {
    let mut items = Vec::new();
    match turn.role.as_str() {
        "user" if !turn.text.is_empty() => items.push(TurnItem::UserMessage {
            text: turn.text.clone(),
        }),
        "assistant" if !turn.text.is_empty() => items.push(TurnItem::AssistantMessage {
            text: turn.text.clone(),
        }),
        "tool" => items.push(TurnItem::OtherTool {
            name: tool_name(&turn.text),
        }),
        "error" if !turn.text.is_empty() => items.push(TurnItem::Error {
            class: crate::scan::classify_error(&turn.text),
            message: turn.text.clone(),
        }),
        "reasoning" => {
            let text = if turn.reasoning.is_empty() {
                &turn.text
            } else {
                &turn.reasoning
            };
            if !text.is_empty() {
                items.push(TurnItem::Reasoning { text: text.clone() });
            }
        }
        _ => {}
    }
    if turn.role != "reasoning" && !turn.reasoning.is_empty() {
        items.push(TurnItem::Reasoning {
            text: turn.reasoning.clone(),
        });
    }
    items
}

fn tool_name(text: &str) -> String {
    if text.is_empty() {
        "tool".into()
    } else {
        text.to_string()
    }
}

/// role が tool の行と、本文の turn に入っていない stream tool の行。
fn is_tool_log(agent: &Agent, log: &LogLine) -> bool {
    if log.text.is_empty() {
        return false;
    }
    let marked = log.role == "tool" || log.stream == "tool";
    marked && !agent.turns.iter().any(|turn| turn.text == log.text)
}

fn reasoning_kept(turns: &[ScanTurn], text: &str) -> bool {
    turns.iter().any(|turn| turn.reasoning.contains(text))
}

fn synthetic_turn(index: u32, at: u64, items: Vec<TurnItem>) -> Turn {
    Turn {
        index,
        status: TurnStatus::Completed,
        started_at: stamp(at),
        completed_at: None,
        items,
        usage: None,
        user_message_sends: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::parsers;
    use std::fs;
    use std::path::{Path, PathBuf};

    const T0: u64 = 1_700_000_000_000;

    fn hook_run(event: &str, status: crate::agent::HookStatus, output: &str) -> HookRun {
        HookRun {
            event: event.into(), label: event.into(), status, exit_code: None,
            output: output.into(), at: None, source: None, duration_ms: None,
        }
    }

    #[test]
    fn stop_hook_continuation_extracts_only_a_blocked_stop_reason() {
        use crate::agent::HookStatus::{Blocked, Failed, Succeeded};

        assert_eq!(
            hook_run("Stop", Blocked, r#"{"decision":"block","reason":"  指示文  "}"#).continuation().as_deref(),
            Some("指示文"),
        );
        assert_eq!(hook_run("Stop", Blocked, "  stderr の指示  ").continuation().as_deref(), Some("stderr の指示"));
        assert_eq!(hook_run("Stop", Blocked, r#"{"decision":"block","reason":"途中""#).continuation().as_deref(), Some(""));
        assert_eq!(hook_run("UserPromptSubmit", Blocked, "指示").continuation(), None);
        assert_eq!(hook_run("Stop", Succeeded, "指示").continuation(), None);
        assert_eq!(hook_run("Stop", Failed, "指示").continuation(), None);
    }

    #[test]
    fn auto_review_action_text_is_human_readable_and_bounded() {
        let review = |action| ApprovalReview {
            id: "r".into(), thread_id: "t".into(), decision: ApprovalReviewDecision::Denied,
            reason: None, risk_level: None, action, denied_event: Some(serde_json::json!({"action":{"original":true}})),
        };
        let command = review(serde_json::json!({"type":"command","source":"unifiedExec","command":"cargo test","cwd":"/work"}));
        assert_eq!(command.action_text(), "コマンド: cargo test\n作業フォルダ: /work");
        let execve = review(serde_json::json!({"type":"execve","program":"/bin/rm","argv":["/bin/rm","-rf","/data"],"cwd":"/tmp"}));
        let text = execve.action_text();
        assert!(text.contains("/bin/rm") && text.contains("-rf") && text.contains("/data"));
        let read_only = review(serde_json::json!({"type":"requestPermissions","permissions":{"fileSystem":{"read":["/etc/hosts"],"write":null,"entries":null}}}));
        assert!(read_only.action_text().contains("/etc/hosts"));
        assert!(!read_only.action_text().contains("書き込み"));
        let entry = review(serde_json::json!({"type":"requestPermissions","permissions":{"fileSystem":{"entries":[{"path":"/tmp/a","access":"write"}]}}}));
        assert!(entry.action_text().contains("write: /tmp/a"));
        for (path, expected) in [
            (serde_json::json!({"type":"path","path":"/tmp/a"}), "/tmp/a"),
            (serde_json::json!({"type":"glob_pattern","pattern":"/tmp/**/*.rs"}), "/tmp/**/*.rs"),
            (serde_json::json!({"type":"special","value":{"kind":"project_roots","subpath":"src"}}), "project_roots / subpath: src"),
        ] {
            let review = review(serde_json::json!({"type":"requestPermissions","permissions":{"fileSystem":{"entries":[{"path":path,"access":"write"}]}}}));
            assert!(review.action_text().contains(expected), "{}", review.action_text());
        }
        let execve = review(serde_json::json!({"type":"execve","program":"/usr/bin/rm","argv":["rm","-rf","/data"]}));
        assert!(execve.action_text().contains("/usr/bin/rm -rf /data"));
        let network = review(serde_json::json!({"type":"requestPermissions","permissions":{"fileSystem":null,"network":{"enabled":true}}}));
        assert!(network.action_text().contains("ネットワーク"));
        let reason = ApprovalReview { reason: Some("必要な理由".into()), ..review(serde_json::json!({"type":"requestPermissions","permissions":{"network":{"enabled":true}}})) };
        assert!(reason.action_text().contains("ネットワーク") && reason.action_text().contains("必要な理由"));
        let patch = review(serde_json::json!({"type":"applyPatch","files":["a.rs","b.rs","c.rs","d.rs","e.rs","f.rs"]}));
        assert!(patch.action_text().contains("ほか 1 件"));
        let network = review(serde_json::json!({"type":"networkAccess","protocol":"https","host":"example.test","port":443}));
        assert!(network.action_text().contains("https://example.test:443"));
        let mcp = review(serde_json::json!({"type":"mcpToolCall","server":"docs","toolTitle":"Search"}));
        assert!(mcp.action_text().contains("docs / Search"));
        let stdin = review(serde_json::json!({"type":"writeStdin","stdin":"x".repeat(5000)}));
        let text = stdin.action_text();
        assert!(text.len() <= 1500);
        assert!(text.contains('…'));
        assert!(!text.contains("\"type\""));
        assert_eq!(stdin.denied_event.as_ref().unwrap()["action"]["original"], true);
    }

    struct Tmp(PathBuf);

    impl Tmp {
        fn file(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hisyocode-session-{name}-{}-{}.jsonl",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            Self(path)
        }

        fn dir(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hisyocode-session-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            if self.0.is_dir() {
                let _ = fs::remove_dir_all(&self.0);
            } else {
                let _ = fs::remove_file(&self.0);
            }
        }
    }

    fn roles(items: &[TurnItem]) -> Vec<&'static str> {
        items
            .iter()
            .map(|item| match item {
                TurnItem::UserMessage { .. } => "user",
                TurnItem::AssistantMessage { .. } => "assistant",
                TurnItem::Reasoning { .. } => "reasoning",
                TurnItem::Command { .. } => "command",
                TurnItem::OtherTool { .. } => "tool",
                _ => "other",
            })
            .collect()
    }

    fn parse(label: &str, runtime: &str, body: &str, now: u128) -> Agent {
        let file = Tmp::file(label);
        fs::write(file.path(), body).unwrap();
        parsers::parse_jsonl(file.path(), runtime, T0 as u128, now).expect("agent")
    }

    fn scan_turn(at: u64, role: &str, text: &str) -> ScanTurn {
        ScanTurn {
            id: format!("{role}-{at}"),
            at,
            role: role.into(),
            text: text.into(),
            reasoning: String::new(),
            images: vec![],
        }
    }

    #[test]
    fn claude_import_keeps_hook_attachments_in_their_turn() {
        let input = include_str!("../tests/fixtures/claude/injected-prompts.jsonl");
        let session = from_agent(&parse("claude-hook-context", "claude", input, T0 as u128));
        let contexts = session.turns[0].items.iter().filter_map(|item| match item {
            TurnItem::HookContext(context) => Some((context.event.as_str(), context.text.as_str())),
            _ => None,
        }).collect::<Vec<_>>();
        assert_eq!(contexts, [("SessionStart", "startup context"), ("UserPromptSubmit", "before answering")]);
    }

    #[test]
    fn codex_import_keeps_recorded_hook_prompts_in_their_turn() {
        let input = include_str!("../tests/fixtures/codex/hook-prompt.jsonl");
        let session = from_agent(&parse("codex-hook-context", "codex", input, T0 as u128));
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item, TurnItem::HookContext(context)
                if context.event == "UserPromptSubmit" && context.text == "追加の指示"
        )));
    }

    #[test]
    fn turns_group_two_user_utterances() {
        let mut agent = Agent::default();
        agent.status = "idle".into();
        agent.runtime = "codex".into();
        agent.turns = vec![
            scan_turn(T0, "user", "first"),
            scan_turn(T0 + 10, "assistant", "a1"),
            scan_turn(T0 + 20, "tool", "bash"),
            scan_turn(T0 + 30, "reasoning", "r1"),
            scan_turn(T0 + 40, "user", "second"),
            scan_turn(T0 + 50, "assistant", "a2"),
            scan_turn(T0 + 60, "tool", "ls"),
            scan_turn(T0 + 70, "reasoning", "r2"),
        ];
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 2);
        assert_eq!(session.turns[0].index, 0);
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        assert_eq!(session.turns[0].started_at, Some(T0));
        assert_eq!(session.turns[0].completed_at, Some(T0 + 30));
        assert_eq!(
            roles(&session.turns[0].items),
            ["user", "assistant", "tool", "reasoning"]
        );
        assert_eq!(
            session.turns[0].items,
            [
                TurnItem::UserMessage {
                    text: "first".into()
                },
                TurnItem::AssistantMessage { text: "a1".into() },
                TurnItem::OtherTool {
                    name: "bash".into()
                },
                TurnItem::Reasoning { text: "r1".into() },
            ]
        );
        assert_eq!(session.turns[1].index, 1);
        assert_eq!(session.turns[1].status, TurnStatus::Completed);
        assert_eq!(session.turns[1].started_at, Some(T0 + 40));
        assert_eq!(session.turns[1].completed_at, Some(T0 + 70));
        assert_eq!(
            roles(&session.turns[1].items),
            ["user", "assistant", "tool", "reasoning"]
        );
        assert_eq!(
            session.turns[1].items,
            [
                TurnItem::UserMessage {
                    text: "second".into()
                },
                TurnItem::AssistantMessage { text: "a2".into() },
                TurnItem::OtherTool { name: "ls".into() },
                TurnItem::Reasoning { text: "r2".into() },
            ]
        );

        agent.status = "running".into();
        let running = from_agent(&agent);
        assert_eq!(running.turns.len(), 2);
        assert_eq!(running.turns[0].status, TurnStatus::Completed);
        assert_eq!(running.turns[0].completed_at, Some(T0 + 30));
        assert_eq!(running.turns[1].status, TurnStatus::Running);
        assert_eq!(running.turns[1].completed_at, None);
        assert_eq!(running.turns[1].started_at, Some(T0 + 40));
    }

    #[test]
    fn codex_session_maps_meta_usage_and_turns() {
        let now = (T0 + 4_000) as u128;
        let agent = parse(
            "codex",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-codex","cwd":"/proj/app","title":"市況ボード","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"user_message","message":"銘柄を足す"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"agent_reasoning","text":"まず一覧を見る"}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"agent_message","message":"足します"}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":120,"cached_input_tokens":40,"output_tokens":15,"reasoning_output_tokens":7}}}}
"#,
            now,
        );
        let session = from_agent(&agent);
        assert_eq!(session.id, SessionId("sess-codex".into()));
        assert_eq!(session.agent, AgentKind::Codex);
        assert_eq!(session.title.as_deref(), Some("市況ボード"));
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/proj/app")));
        assert_eq!(session.parent, None);
        assert_eq!(session.model.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(session.model.effort, None);
        assert_eq!(session.model.service_tier, None);
        assert_eq!(session.git, None);
        assert_eq!(session.context, None);
        assert!(session.pending_approvals.is_empty());
        assert_eq!(
            session.usage,
            TokenUsage {
                input: 120,
                cached_input: 40,
                cache_write: 0,
                output: 15,
                reasoning: 7,
            }
        );
        assert_eq!(session.started_at, Some(T0));
        assert_eq!(session.updated_at, Some(T0 + 4_000));
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].index, 0);
        assert_eq!(session.turns[0].status, TurnStatus::Running);
        assert_eq!(session.turns[0].started_at, Some(T0 + 1_000));
        assert_eq!(session.turns[0].completed_at, None);
        assert_eq!(
            roles(&session.turns[0].items),
            ["user", "assistant", "reasoning"]
        );
        assert_eq!(
            session.turns[0].items[0],
            TurnItem::UserMessage {
                text: "銘柄を足す".into()
            }
        );
        assert_eq!(
            session.turns[0].items[2],
            TurnItem::Reasoning {
                text: "まず一覧を見る".into()
            }
        );
        assert!(session.turns.iter().all(|turn| turn.usage.is_none()));
        assert!(session.turns.iter().all(|turn| turn.checkpoint.is_none()));

        let json = serde_json::to_string(&session).unwrap();
        let back: Session = serde_json::from_str(&json).unwrap();
        assert_eq!(back, session);
        assert!(json.contains("\"sess-codex\""));

        let mut idle = agent.clone();
        idle.status = "idle".into();
        let idle_session = from_agent(&idle);
        assert_eq!(
            idle_session.turns.last().unwrap().status,
            TurnStatus::Completed
        );
        assert_eq!(
            idle_session.turns.last().unwrap().completed_at,
            Some(T0 + 3_000)
        );
        let mut failed = agent.clone();
        failed.status = "error".into();
        assert_eq!(
            from_agent(&failed).turns.last().unwrap().status,
            TurnStatus::Failed(ErrorClass::Unknown)
        );
        let mut unknown = agent;
        unknown.status = "bogus".into();
        assert_eq!(
            from_agent(&unknown).turns.last().unwrap().status,
            TurnStatus::Unknown
        );
    }

    #[test]
    fn codex_subagent_and_pending_approvals() {
        let now = (T0 + 9_000) as u128;
        let child = parse(
            "codex-sub",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"child-1","cwd":"/proj/app","parent_thread_id":"main-9","model":"codex-auto-review"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"agent_message","message":"レビューします"}}
"#,
            now,
        );
        let session = from_agent(&child);
        assert_eq!(session.id, SessionId("child-1".into()));
        assert_eq!(session.agent, AgentKind::Codex);
        assert_eq!(session.parent, Some(SessionId("main-9".into())));
        assert_eq!(session.model.model.as_deref(), Some("codex-auto-review"));

        let cases = [
            (
                "exec_approval_request",
                r#""command":"cargo test""#,
                ApprovalKind::Command,
                "cargo test",
            ),
            (
                "apply_patch_approval_request",
                r#""command":"diff a b""#,
                ApprovalKind::FilePatch,
                "diff a b",
            ),
            (
                "request_permissions",
                r#""reason":"network""#,
                ApprovalKind::Permissions,
                "network",
            ),
            (
                "request_user_input",
                r#""prompt":"which file""#,
                ApprovalKind::UserInput,
                "which file",
            ),
        ];
        for (kind, extra, expect, detail) in cases {
            let body = format!(
                r#"{{"timestamp":1700000000000,"type":"session_meta","payload":{{"id":"apr","cwd":"/proj"}}}}
{{"timestamp":1700000001000,"type":"event_msg","payload":{{"type":"user_message","message":"進めて"}}}}
{{"timestamp":1700000002000,"type":"event_msg","payload":{{"type":"{kind}",{extra}}}}}
"#
            );
            let agent = parse(kind, "codex", &body, now);
            let session = from_agent(&agent);
            assert_eq!(session.pending_approvals.len(), 1, "{kind}");
            assert_eq!(session.pending_approvals[0].kind, expect, "{kind}");
            assert_eq!(session.pending_approvals[0].detail, detail, "{kind}");
            assert_eq!(session.pending_approvals[0].requested_at, None);
            assert_eq!(
                session.turns.last().unwrap().status,
                TurnStatus::WaitingApproval,
                "{kind}"
            );
        }
    }

    #[test]
    fn claude_session_maps_usage_parent_and_reasoning() {
        let now = (T0 + 2_000) as u128;
        let agent = parse(
            "claude",
            "claude",
            r#"{"timestamp":1700000000000,"type":"user","isSidechain":true,"sessionId":"child-c","parentSessionId":"parent-c","cwd":"/work","message":{"role":"user","content":[{"type":"text","text":"子タスク"}]}}
{"timestamp":1700000001000,"type":"assistant","message":{"model":"claude-sonnet-4","usage":{"input_tokens":10,"cache_read_input_tokens":4,"cache_creation_input_tokens":1,"output_tokens":6},"content":[{"type":"thinking","thinking":"見る"},{"type":"text","text":"完了"}]}}
"#,
            now,
        );
        let session = from_agent(&agent);
        assert_eq!(session.id, SessionId("child-c".into()));
        assert_eq!(session.agent, AgentKind::Claude);
        assert_eq!(session.title.as_deref(), Some("子タスク"));
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/work")));
        assert_eq!(session.parent, Some(SessionId("parent-c".into())));
        assert_eq!(session.model.model.as_deref(), Some("claude-sonnet-4"));
        assert_eq!(session.model.effort, None);
        // この行の message.usage が context used になる。上限フィールドは無い。
        assert_eq!(
            session.context,
            Some(ContextWindow {
                used: 15,
                max: None,
                auto_compact_threshold: None,
            })
        );
        assert_eq!(
            session.usage,
            TokenUsage {
                input: 10,
                cached_input: 5,
                cache_write: 0,
                output: 6,
                reasoning: 0,
            }
        );
        assert_eq!(session.turns.len(), 1);
        assert_eq!(
            roles(&session.turns[0].items),
            ["user", "assistant", "reasoning"]
        );
        assert_eq!(session.turns[0].status, TurnStatus::Running);
        assert_eq!(session.turns[0].started_at, Some(T0));
        assert_eq!(session.turns[0].completed_at, None);
        assert_eq!(session.git, None);
    }

    fn claude_line(at: u64, role: &str, extra: &str, content: &str) -> String {
        format!(
            r#"{{"timestamp":{at},"type":"{role}"{extra},"sessionId":"sess-claude","cwd":"/tmp/proj","message":{{"role":"{role}","content":{content}}}}}"#
        )
    }

    fn claude_text(text: &str) -> String {
        format!(r#"[{{"type":"text","text":"{text}"}}]"#)
    }

    fn claude_body(lines: &[String]) -> String {
        let mut body = lines.join("\n");
        body.push('\n');
        body
    }

    #[test]
    fn claude_assistant_markdown_keeps_breaks() {
        let now = (T0 + 2_000) as u128;
        let markdown = concat!(
            "## 方針\n\n既存コードを確認します。\n\n",
            "- ミドルウェアを追加\n- テストを書く\n\n",
            "```rust\nfn limit() {}\n```",
        );
        let escaped = markdown.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
        let body = claude_body(&[
            claude_line(T0, "user", "", &claude_text("README のセットアップ手順を更新")),
            claude_line(
                T0 + 1_000,
                "assistant",
                "",
                &format!(r#"[{{"type":"text","text":"{escaped}"}}]"#),
            ),
        ]);
        let session = from_agent(&parse("claude-md", "claude", &body, now));
        let text = session
            .turns
            .iter()
            .flat_map(|turn| turn.items.iter())
            .find_map(|item| match item {
                TurnItem::AssistantMessage { text } => Some(text.as_str()),
                _ => None,
            })
            .expect("assistant text");
        assert!(text.contains("## 方針\n"), "{text}");
        assert!(text.contains("- ミドルウェアを追加\n"), "{text}");
        assert!(text.contains("```rust\nfn limit() {}\n```"), "{text}");
        let blocks = crate::markdown::parse(text);
        assert!(
            matches!(
                blocks.first(),
                Some(crate::markdown::Block::Heading { level: 2, text }) if text == "方針"
            ),
            "{blocks:?}"
        );
        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, crate::markdown::Block::List(_))),
            "{blocks:?}"
        );
        assert!(
            blocks.iter().any(|block| matches!(
                block,
                crate::markdown::Block::Code { lang, text }
                    if lang.as_deref() == Some("rust") && text.contains("fn limit()")
            )),
            "{blocks:?}"
        );
    }

    #[test]
    fn claude_turn_status_and_duration() {
        let now = (T0 + 86_400_000) as u128;
        let body = claude_body(&[
            claude_line(T0, "user", "", &claude_text("hello")),
            claude_line(T0 + 1_000, "assistant", "", r#"[{"type":"thinking","thinking":"plan"}]"#),
            claude_line(T0 + 5_000, "assistant", "", &claude_text("done")),
            claude_line(T0 + 10_000, "user", "", &claude_text("again")),
            claude_line(T0 + 12_000, "assistant", "", &claude_text("ok")),
        ]);
        let session = from_agent(&parse("claude-status", "claude", &body, now));
        assert_eq!(session.turns.len(), 2);
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        assert_eq!(session.turns[0].started_at, Some(T0));
        assert_eq!(session.turns[0].completed_at, Some(T0 + 5_000));
        assert_eq!(session.turns[1].status, TurnStatus::Completed);
        assert_eq!(session.turns[1].started_at, Some(T0 + 10_000));
        assert_eq!(session.turns[1].completed_at, Some(T0 + 12_000));
    }

    #[test]
    fn claude_interrupt_marks_previous_turn() {
        let now = (T0 + 86_400_000) as u128;
        let body = claude_body(&[
            claude_line(T0, "user", "", &claude_text("hello")),
            claude_line(T0 + 1_000, "assistant", "", &claude_text("working")),
            claude_line(T0 + 2_000, "user", "", &claude_text("[Request interrupted by user]")),
            claude_line(T0 + 4_000, "user", "", &claude_text("next")),
            claude_line(T0 + 5_000, "assistant", "", &claude_text("ok")),
        ]);
        let session = from_agent(&parse("claude-interrupt", "claude", &body, now));
        let statuses: Vec<TurnStatus> = session.turns.iter().map(|turn| turn.status.clone()).collect();
        assert_eq!(
            statuses,
            [TurnStatus::Interrupted, TurnStatus::Interrupted, TurnStatus::Completed]
        );
        assert_eq!(session.turns[0].completed_at, Some(T0 + 1_000));
    }

    #[test]
    fn claude_api_error_fails_turn() {
        let now = (T0 + 86_400_000) as u128;
        let body = claude_body(&[
            claude_line(T0, "user", "", &claude_text("hello")),
            claude_line(
                T0 + 2_000,
                "assistant",
                r#","isApiErrorMessage":true"#,
                &claude_text("API Error: rate limit reached"),
            ),
        ]);
        let session = from_agent(&parse("claude-error", "claude", &body, now));
        assert_eq!(session.turns.len(), 1);
        let turn = &session.turns[0];
        assert_eq!(turn.status, TurnStatus::Failed(ErrorClass::UsageLimit));
        assert_eq!(turn.completed_at, Some(T0 + 2_000));
        assert!(turn.items.iter().any(|item| matches!(
            item,
            TurnItem::Error { class: ErrorClass::UsageLimit, message } if message.contains("rate limit")
        )));
    }

    #[test]
    fn claude_error_classes() {
        let now = (T0 + 86_400_000) as u128;
        let cases = [
            (r#","isApiErrorMessage":true,"error":"authentication_failed""#, "Please run /login", ErrorClass::Permission),
            (r#","isApiErrorMessage":true,"error":"rate_limit""#, "slow down", ErrorClass::UsageLimit),
            (r#","isApiErrorMessage":true,"error":"server_error""#, "API Error: 500", ErrorClass::Provider),
            (r#","isApiErrorMessage":true"#, "API Error: Connection error.", ErrorClass::Transport),
            (r#","isApiErrorMessage":true"#, "Claude usage limit reached", ErrorClass::UsageLimit),
            (r#","isApiErrorMessage":true"#, "You've hit your session limit · resets 12:30am (Asia/Tokyo)", ErrorClass::UsageLimit),
            (r#","isApiErrorMessage":true"#, "You've hit your 5-hour limit · resets 12:30am (Asia/Tokyo)", ErrorClass::UsageLimit),
            (r#","isApiErrorMessage":true"#, "You've hit your weekly limit · resets Oct 22, 2:50am (Asia/Tokyo)", ErrorClass::UsageLimit),
            (r#","isApiErrorMessage":true,"error":"unknown""#, "API Error: overloaded", ErrorClass::Provider),
        ];
        for (index, (extra, text, want)) in cases.into_iter().enumerate() {
            let body = claude_body(&[
                claude_line(T0, "user", "", &claude_text("hello")),
                claude_line(T0 + 1_000, "assistant", extra, &claude_text(text)),
            ]);
            let session = from_agent(&parse(&format!("claude-class-{index}"), "claude", &body, now));
            assert_eq!(session.turns[0].status, TurnStatus::Failed(want.clone()), "{text}");
            assert!(session.turns[0].items.iter().any(|item| matches!(
                item,
                TurnItem::Error { class, message } if *class == want && message == text
            )), "{text}");
        }
    }

    #[test]
    fn claude_bash_command_with_result() {
        let now = (T0 + 86_400_000) as u128;
        let bash = |id: &str| {
            format!(
                r#"[{{"type":"tool_use","name":"Bash","id":"{id}","input":{{"command":"ls /tmp/proj"}}}}]"#
            )
        };
        let result = |id: &str, content: &str, is_error: bool| {
            format!(
                r#"[{{"type":"tool_result","tool_use_id":"{id}","content":"{content}","is_error":{is_error}}}]"#
            )
        };
        let ok = claude_body(&[
            claude_line(T0, "user", "", &claude_text("hello")),
            claude_line(T0 + 1_000, "assistant", "", &bash("tu1")),
            claude_line(T0 + 2_000, "user", "", &result("tu1", "a.txt", false)),
            claude_line(T0 + 3_000, "assistant", "", &claude_text("done")),
        ]);
        let session = from_agent(&parse("claude-bash", "claude", &ok, now));
        assert_eq!(session.turns.len(), 1);
        assert_eq!(
            session.turns[0].items,
            [
                TurnItem::UserMessage {
                    text: "hello".into()
                },
                TurnItem::Command {
                    context: CommandContext { started_at: Some(T0 + 1_000), cwd: Some("/tmp/proj".into()) },
                    command: "ls /tmp/proj".into(),
                    exit_code: None,
                    output: Some("a.txt".into()),
                    end: CommandEnd::Succeeded,
                },
                TurnItem::AssistantMessage {
                    text: "done".into()
                },
            ]
        );
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } if name == "Bash"
        )));

        let err = claude_body(&[
            claude_line(T0, "user", "", &claude_text("hello")),
            claude_line(T0 + 1_000, "assistant", "", &bash("tu2")),
            claude_line(T0 + 2_000, "user", "", &result("tu2", "nope", true)),
            claude_line(T0 + 3_000, "assistant", "", &claude_text("done")),
        ]);
        let session = from_agent(&parse("claude-bash-err", "claude", &err, now));
        assert_eq!(session.turns.len(), 1);
        assert_eq!(
            session.turns[0]
                .items
                .iter()
                .find(|item| matches!(item, TurnItem::Command { .. })),
            Some(&TurnItem::Command {
                context: CommandContext { started_at: Some(T0 + 1_000), cwd: Some("/tmp/proj".into()) },
                command: "ls /tmp/proj".into(),
                exit_code: None,
                output: Some("nope".into()),
                end: CommandEnd::Failed,
            })
        );
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } if name == "Bash"
        )));
    }

    #[test]
    fn claude_file_changes_from_edit_tools() {
        let now = (T0 + 86_400_000) as u128;
        let edit = r#"[{"type":"tool_use","name":"Edit","id":"e1","input":{"file_path":"/tmp/proj/a.txt","old_string":"a","new_string":"b\nc"}}]"#;
        let multi = r#"[{"type":"tool_use","name":"MultiEdit","id":"e2","input":{"file_path":"/tmp/proj/b.txt","edits":[{"old_string":"a","new_string":"b"},{"old_string":"c\nd","new_string":"e\nf\ng"}]}}]"#;
        let write = r#"[{"type":"tool_use","name":"Write","id":"e3","input":{"file_path":"/tmp/proj/c.txt","content":"x\ny\nz"}}]"#;
        let bad = r#"[{"type":"tool_use","name":"Edit","id":"e4","input":{"file_path":"/tmp/proj/d.txt","old_string":"z","new_string":"qq"}}]"#;
        let err = r#"[{"type":"tool_result","tool_use_id":"e4","content":"failed","is_error":true}]"#;
        let body = claude_body(&[
            claude_line(T0, "user", "", &claude_text("hello")),
            claude_line(T0 + 1_000, "assistant", "", edit),
            claude_line(T0 + 2_000, "assistant", "", multi),
            claude_line(T0 + 3_000, "assistant", "", write),
            claude_line(T0 + 4_000, "assistant", "", bad),
            claude_line(T0 + 5_000, "user", "", err),
            claude_line(T0 + 6_000, "assistant", "", &claude_text("done")),
        ]);
        let session = from_agent(&parse("claude-file", "claude", &body, now));
        assert_eq!(session.turns.len(), 1);
        let files: Vec<_> = session.turns[0]
            .items
            .iter()
            .filter(|item| matches!(item, TurnItem::FileChange { .. }))
            .cloned()
            .collect();
        assert_eq!(
            files,
            [
                TurnItem::FileChange {
                    path: PathBuf::from("/tmp/proj/a.txt"),
                    additions: Some(2),
                    deletions: Some(1),
                },
                TurnItem::FileChange {
                    path: PathBuf::from("/tmp/proj/b.txt"),
                    additions: Some(4),
                    deletions: Some(3),
                },
                TurnItem::FileChange {
                    path: PathBuf::from("/tmp/proj/c.txt"),
                    additions: Some(3),
                    deletions: None,
                },
            ]
        );
        assert!(files.iter().all(|item| !matches!(
            item,
            TurnItem::FileChange { path, .. } if path.ends_with("d.txt")
        )));
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::AssistantMessage { text } if claude_edit_tool(text)
        )));
        let tool_names: Vec<&str> = session.turns[0]
            .items
            .iter()
            .filter_map(|item| match item {
                TurnItem::OtherTool { name } if claude_edit_tool(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(tool_names, ["Edit"]);
    }

    #[test]
    fn claude_tool_names_stay_separate_from_assistant_messages() {
        let calls = r#"[{"type":"text","text":"調べます"},{"type":"tool_use","name":"Read","id":"r1","input":{}},{"type":"tool_use","name":"Glob","id":"g1","input":{}}]"#;
        let body = claude_body(&[
            claude_line(T0, "user", "", &claude_text("hello")),
            claude_line(T0 + 1_000, "assistant", "", calls),
        ]);
        let session = from_agent(&parse("claude-tools", "claude", &body, (T0 + 10_000) as u128));
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item, TurnItem::AssistantMessage { text } if text == "調べます"
        )));
        let tools: Vec<_> = session.turns[0].items.iter().filter_map(|item| match item {
            TurnItem::OtherTool { name } => Some(name.as_str()),
            _ => None,
        }).collect();
        assert_eq!(tools, ["Read", "Glob"]);
        let times = &session.turns[0].item_times;
        assert_eq!(times.len(), session.turns[0].items.len());
        assert!(times.keys().all(|&index| index < session.turns[0].items.len()));
        assert!(times.values().all(|time| time.started_at > 0 && time.updated_at >= time.started_at));
    }

    #[test]
    fn claude_todowrite_plan() {
        let now = (T0 + 86_400_000) as u128;
        let todo = r#"[{"type":"tool_use","name":"TodoWrite","id":"t1","input":{"todos":[{"content":"read","status":"completed"},{"content":"edit","status":"in_progress"},{"content":"test","status":"pending"}]}}]"#;
        let body = claude_body(&[
            claude_line(T0, "user", "", &claude_text("hello")),
            claude_line(T0 + 1_000, "assistant", "", todo),
            claude_line(T0 + 2_000, "assistant", "", &claude_text("done")),
        ]);
        let session = from_agent(&parse("claude-todo", "claude", &body, now));
        assert_eq!(session.turns.len(), 1);
        let plans: Vec<_> = session.turns[0]
            .items
            .iter()
            .filter(|item| matches!(item, TurnItem::Plan { .. }))
            .cloned()
            .collect();
        assert_eq!(
            plans,
            [TurnItem::Plan {
                steps: vec![
                    PlanStep {
                        text: "read".into(),
                        status: PlanStepStatus::Completed,
                    },
                    PlanStep {
                        text: "edit".into(),
                        status: PlanStepStatus::InProgress,
                    },
                    PlanStep {
                        text: "test".into(),
                        status: PlanStepStatus::Pending,
                    },
                ],
            }]
        );
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } if name == "TodoWrite"
        )));
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::AssistantMessage { text } if text == "TodoWrite"
        )));
    }

    #[test]
    fn claude_turn_usage_and_effort() {
        let now = (T0 + 86_400_000) as u128;
        let usage_m1 = r#"{"input_tokens":10,"cache_read_input_tokens":4,"cache_creation_input_tokens":1,"output_tokens":6,"output_tokens_details":{"thinking_tokens":2}}"#;
        let usage_m2 = r#"{"input_tokens":5,"cache_read_input_tokens":2,"cache_creation_input_tokens":3,"output_tokens":1}"#;
        let usage_m3 = r#"{"input_tokens":8,"cache_read_input_tokens":1,"cache_creation_input_tokens":1,"output_tokens":3,"output_tokens_details":{"thinking_tokens":4}}"#;
        let assistant = |at: u64, id: &str, usage: &str, text: &str, extra: &str| {
            format!(
                r#"{{"timestamp":{at},"type":"assistant"{extra},"sessionId":"sess-claude","cwd":"/tmp/proj","message":{{"id":"{id}","role":"assistant","usage":{usage},"content":[{{"type":"text","text":"{text}"}}]}}}}"#
            )
        };
        let body = claude_body(&[
            claude_line(T0, "user", "", &claude_text("hello")),
            assistant(T0 + 1_000, "m1", usage_m1, "one", r#","effort":"low""#),
            assistant(T0 + 1_100, "m1", usage_m1, "one", ""),
            assistant(T0 + 2_000, "m2", usage_m2, "two", r#","perTurnEffort":"high""#),
            claude_line(T0 + 3_000, "user", "", &claude_text("again")),
            assistant(T0 + 4_000, "m3", usage_m3, "three", r#","effort":"medium""#),
        ]);
        let session = from_agent(&parse("claude-usage", "claude", &body, now));
        assert_eq!(session.turns.len(), 2);
        assert_eq!(
            session.turns[0].usage,
            Some(TokenUsage {
                input: 15,
                cached_input: 6,
                cache_write: 4,
                output: 7,
                reasoning: 2,
            })
        );
        assert_eq!(
            session.turns[1].usage,
            Some(TokenUsage {
                input: 8,
                cached_input: 1,
                cache_write: 1,
                output: 3,
                reasoning: 4,
            })
        );
        assert_eq!(session.model.effort, Some(ReasoningEffort::High));
        assert_eq!(
            session.context,
            Some(ContextWindow {
                used: 10,
                max: None,
                auto_compact_threshold: None,
            })
        );
    }

    #[test]
    fn grok_session_maps_summary_and_chat() {
        let dir = Tmp::dir("grok");
        let updates = dir.path().join("updates.jsonl");
        fs::write(
            &updates,
            r#"{"timestamp":1700000000000,"cwd":"/proj/clock","model":"grok-4","params":{"update":{"sessionUpdate":"user_message_chunk","content":{"text":"時計に秒を出して"}}}}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("chat_history.jsonl"),
            r#"{"type":"user","content":"時計に秒を出して"}
{"type":"assistant","content":"クリックで秒のオンオフにした。"}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("summary.json"),
            r#"{"session_summary":"時計の秒表示","info":{"id":"abc-1"}}"#,
        )
        .unwrap();
        let now = (T0 + 1_000) as u128;
        let agent = parsers::parse_jsonl(&updates, "grok", T0 as u128, now).expect("grok");
        let session = from_agent(&agent);
        assert_eq!(session.id, SessionId("abc-1".into()));
        assert_eq!(session.agent, AgentKind::Grok);
        assert_eq!(session.title.as_deref(), Some("時計の秒表示"));
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/proj/clock")));
        assert_eq!(session.model.model.as_deref(), Some("grok-4"));
        assert_eq!(session.parent, None);
        assert!(session.pending_approvals.is_empty());
        assert_eq!(session.turns.len(), 1);
        assert_eq!(roles(&session.turns[0].items), ["user", "assistant"]);
        assert_eq!(
            session.turns[0].items[1],
            TurnItem::AssistantMessage {
                text: "クリックで秒のオンオフにした。".into()
            }
        );
        assert_eq!(session.model.effort, None);
        assert_eq!(session.context, None);
    }

    #[test]
    fn grok_turn_status_and_duration() {
        let dir = Tmp::dir("grok-turns");
        let updates = dir.path().join("updates.jsonl");
        fs::write(
            &updates,
            r#"{"timestamp":1700000100,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s1","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000105,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","elapsed_ms":4800,"prompt_id":"p1"}}}
{"timestamp":1700000200,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"user_message_chunk","content":{"text":"next"}}}}
{"timestamp":1700000212,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","elapsed_ms":11000,"prompt_id":"p2"}}}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("chat_history.jsonl"),
            r#"{"type":"user","content":"hello"}
{"type":"assistant","content":"reply one"}
{"type":"user","content":"next"}
{"type":"assistant","content":"reply two"}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("summary.json"),
            r#"{"session_summary":"hello","info":{"id":"s1"}}"#,
        )
        .unwrap();
        let now = (1_700_000_212_000u64 + 120_000) as u128;
        let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_100_000, now).expect("grok");
        let session = from_agent(&agent);
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
        assert_eq!(session.turns.len(), 2);
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        assert_eq!(session.turns[1].status, TurnStatus::Completed);
        assert_eq!(session.turns[0].started_at, Some(1_700_000_100_000));
        assert_eq!(session.turns[0].completed_at, Some(1_700_000_105_000));
        assert_eq!(session.turns[1].started_at, Some(1_700_000_200_000));
        assert_eq!(session.turns[1].completed_at, Some(1_700_000_212_000));
        assert_eq!(
            session.turns[0].completed_at.unwrap() - session.turns[0].started_at.unwrap(),
            5_000
        );
        assert_eq!(
            session.turns[1].completed_at.unwrap() - session.turns[1].started_at.unwrap(),
            12_000
        );
        assert_eq!(roles(&session.turns[0].items), ["user", "assistant"]);
        assert_eq!(roles(&session.turns[1].items), ["user", "assistant"]);
    }

    #[test]
    fn grok_cancelled_turn_is_interrupted() {
        let dir = Tmp::dir("grok-cancel");
        let updates = dir.path().join("updates.jsonl");
        fs::write(
            &updates,
            r#"{"timestamp":1700000300,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s2","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000310,"method":"_x.ai/session/update","params":{"sessionId":"s2","update":{"sessionUpdate":"turn_completed","stop_reason":"cancelled","elapsed_ms":9000,"prompt_id":"p1"}}}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("chat_history.jsonl"),
            r#"{"type":"user","content":"hello"}
{"type":"assistant","content":"stopped"}
"#,
        )
        .unwrap();
        let now = (1_700_000_310_000u64 + 120_000) as u128;
        let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_300_000, now).expect("grok");
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].status, TurnStatus::Interrupted);
        assert_eq!(session.turns[0].completed_at, Some(1_700_000_310_000));
        assert_eq!(session.turns[0].started_at, Some(1_700_000_300_000));
    }

    #[test]
    fn grok_stop_reason_error_fails_turn() {
        let dir = Tmp::dir("grok-stop-error");
        let updates = dir.path().join("updates.jsonl");
        fs::write(
            &updates,
            r#"{"timestamp":1700000900,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s7","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000908,"method":"session/update","params":{"sessionId":"s7","update":{"sessionUpdate":"turn_completed","stop_reason":"error","agent_result":"API Error: rate limit reached"}}}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("chat_history.jsonl"),
            r#"{"type":"user","content":"hello"}
{"type":"assistant","content":"stopped"}
"#,
        )
        .unwrap();
        let now = (1_700_000_908_000u64 + 120_000) as u128;
        let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_900_000, now).expect("grok");
        let session = from_agent(&agent);
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].status, TurnStatus::Failed(ErrorClass::UsageLimit));
        assert_eq!(session.turns[0].completed_at, Some(1_700_000_908_000));
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::Error { class: ErrorClass::UsageLimit, message }
                if message == "API Error: rate limit reached"
        )));
    }

    #[test]
    fn grok_retry_state_does_not_fail_completed_turn() {
        let dir = Tmp::dir("grok-retry");
        let updates = dir.path().join("updates.jsonl");
        fs::write(
            &updates,
            r#"{"timestamp":1700001000,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s8","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700001004,"method":"session/update","params":{"sessionId":"s8","update":{"sessionUpdate":"retry_state","error_type":"http","reason":"Transport error: error decoding response body","attempt":1,"max_retries":3}}}
{"timestamp":1700001008,"method":"session/update","params":{"sessionId":"s8","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn"}}}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("chat_history.jsonl"),
            r#"{"type":"user","content":"hello"}
{"type":"assistant","content":"done"}
"#,
        )
        .unwrap();
        let now = (1_700_001_008_000u64 + 120_000) as u128;
        let agent = parsers::parse_jsonl(&updates, "grok", 1_700_001_000_000, now).expect("grok");
        let session = from_agent(&agent);
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        assert_eq!(session.turns[0].completed_at, Some(1_700_001_008_000));
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::Error { class: ErrorClass::Transport, message }
                if message == "Transport error: error decoding response body"
        )));
    }

    #[test]
    fn grok_turn_usage_and_context() {
        let dir = Tmp::dir("grok-usage");
        let updates = dir.path().join("updates.jsonl");
        fs::write(
            &updates,
            r#"{"timestamp":1700000400,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s3","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000408,"method":"session/update","params":{"sessionId":"s3","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","elapsed_ms":7000,"usage":{"inputTokens":100,"outputTokens":20,"cachedReadTokens":40,"cacheCreationTokens":10,"reasoningTokens":5,"totalTokens":175,"costUsdTicks":12345}}}}
{"timestamp":1700000500,"method":"session/update","params":{"sessionId":"s3","update":{"sessionUpdate":"user_message_chunk","content":{"text":"next"}}}}
{"timestamp":1700000512,"method":"session/update","params":{"sessionId":"s3","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","elapsed_ms":11000,"usage":{"inputTokens":200,"outputTokens":11,"cachedReadTokens":50,"cacheCreationTokens":7,"reasoningTokens":3,"totalTokens":271,"costUsdTicks":99}}}}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("chat_history.jsonl"),
            r#"{"type":"user","content":"hello"}
{"type":"assistant","content":"one"}
{"type":"user","content":"next"}
{"type":"assistant","content":"two"}
"#,
        )
        .unwrap();
        let now = (1_700_000_512_000u64 + 120_000) as u128;
        let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_400_000, now).expect("grok");
        let session = from_agent(&agent);
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
        assert_eq!(session.model.effort, None);
        assert_eq!(session.turns.len(), 2);
        assert_eq!(
            session.turns[0].usage,
            Some(TokenUsage {
                input: 100,
                cached_input: 40,
                cache_write: 10,
                output: 20,
                reasoning: 5,
            })
        );
        assert_eq!(
            session.turns[1].usage,
            Some(TokenUsage {
                input: 200,
                cached_input: 50,
                cache_write: 7,
                output: 11,
                reasoning: 3,
            })
        );
        assert_eq!(
            session.context,
            Some(ContextWindow {
                used: 257,
                max: None,
                auto_compact_threshold: None,
            })
        );
    }

    #[test]
    fn grok_execute_command() {
        let dir = Tmp::dir("grok-exec");
        let updates = dir.path().join("updates.jsonl");
        fs::write(
            &updates,
            r#"{"timestamp":1700000600,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s4","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000602,"method":"session/update","params":{"sessionId":"s4","update":{"sessionUpdate":"tool_call","toolCallId":"c1","title":"execute","rawInput":{"command":"ls /tmp/proj"},"_meta":{"x.ai/tool":{"name":"run_terminal_command"}}}}}
{"timestamp":1700000603,"method":"session/update","params":{"sessionId":"s4","update":{"sessionUpdate":"tool_call_update","toolCallId":"c1","kind":"execute","status":"completed","content":[{"type":"content","content":{"type":"text","text":"a.txt"}}]}}}
{"timestamp":1700000604,"method":"session/update","params":{"sessionId":"s4","update":{"sessionUpdate":"tool_call","toolCallId":"c2","title":"run_terminal_command","rawInput":{"command":"false"},"_meta":{"x.ai/tool":{"name":"run_terminal_command"}}}}}
{"timestamp":1700000605,"method":"session/update","params":{"sessionId":"s4","update":{"sessionUpdate":"tool_call_update","toolCallId":"c2","kind":"execute","status":"failed","content":[{"type":"content","content":{"type":"text","text":"nope"}}]}}}
{"timestamp":1700000608,"method":"session/update","params":{"sessionId":"s4","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn"}}}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("chat_history.jsonl"),
            r#"{"type":"user","timestamp":1700000600,"content":"hello"}
{"type":"assistant","timestamp":1700000607,"content":"done"}
"#,
        )
        .unwrap();
        let now = (1_700_000_608_000u64 + 120_000) as u128;
        let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_600_000, now).expect("grok");
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
        let commands: Vec<_> = session.turns[0]
            .items
            .iter()
            .filter(|item| matches!(item, TurnItem::Command { .. }))
            .cloned()
            .collect();
        assert_eq!(
            commands,
            [
                TurnItem::Command {
                    context: CommandContext { started_at: Some(1_700_000_602_000), cwd: None },
                    command: "ls /tmp/proj".into(),
                    exit_code: None,
                    output: Some("a.txt".into()),
                    end: CommandEnd::Succeeded,
                },
                TurnItem::Command {
                    context: CommandContext { started_at: Some(1_700_000_604_000), cwd: None },
                    command: "false".into(),
                    exit_code: Some(1),
                    output: Some("nope".into()),
                    end: CommandEnd::Failed,
                },
            ]
        );
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::UserMessage { text } if text == "hello"
        )));
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } if name == "execute" || name == "run_terminal_command"
        )));
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::AssistantMessage { text } if text == "execute" || text == "run_terminal_command"
        )));
    }

    #[test]
    fn grok_file_changes_from_edits() {
        let dir = Tmp::dir("grok-file");
        let updates = dir.path().join("updates.jsonl");
        fs::write(
            &updates,
            r#"{"timestamp":1700000700,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s5","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000702,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call","toolCallId":"e1","title":"search_replace","rawInput":{"file_path":"/tmp/proj/a.txt","old_string":"a","new_string":"b\nc"},"_meta":{"x.ai/tool":{"name":"search_replace"}}}}}
{"timestamp":1700000703,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call_update","toolCallId":"e1","kind":"edit","status":"completed","locations":[{"path":"/tmp/proj/a.txt"}]}}}
{"timestamp":1700000704,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call","toolCallId":"e2","title":"write","rawInput":{"file_path":"/tmp/proj/c.txt","content":"x\ny\nz"},"_meta":{"x.ai/tool":{"name":"write"}}}}}
{"timestamp":1700000705,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call_update","toolCallId":"e2","kind":"edit","status":"completed","locations":[{"path":"/tmp/proj/c.txt"}]}}}
{"timestamp":1700000706,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call","toolCallId":"e3","title":"search_replace","kind":"edit","rawInput":{"file_path":"/tmp/proj/d.txt","old_string":"z","new_string":"qq"},"_meta":{"x.ai/tool":{"name":"search_replace"}}}}}
{"timestamp":1700000707,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call_update","toolCallId":"e3","kind":"edit","status":"failed","locations":[{"path":"/tmp/proj/d.txt"}]}}}
{"timestamp":1700000708,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn"}}}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("chat_history.jsonl"),
            r#"{"type":"user","timestamp":1700000700,"content":"hello"}
{"type":"assistant","timestamp":1700000702,"content":"search_replace"}
{"type":"assistant","timestamp":1700000704,"content":"write"}
{"type":"assistant","timestamp":1700000707,"content":"done"}
"#,
        )
        .unwrap();
        let now = (1_700_000_708_000u64 + 120_000) as u128;
        let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_700_000, now).expect("grok");
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
        let files: Vec<_> = session.turns[0]
            .items
            .iter()
            .filter(|item| matches!(item, TurnItem::FileChange { .. }))
            .cloned()
            .collect();
        assert_eq!(
            files,
            [
                TurnItem::FileChange {
                    path: PathBuf::from("/tmp/proj/a.txt"),
                    additions: Some(2),
                    deletions: Some(1),
                },
                TurnItem::FileChange {
                    path: PathBuf::from("/tmp/proj/c.txt"),
                    additions: Some(3),
                    deletions: None,
                },
            ]
        );
        assert!(files.iter().all(|item| !matches!(
            item,
            TurnItem::FileChange { path, .. } if path.ends_with("d.txt")
        )));
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } if grok_file_tool(name)
        )));
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::AssistantMessage { text } if grok_file_tool(text)
        )));
    }

    #[test]
    fn grok_plan_steps() {
        let dir = Tmp::dir("grok-plan");
        let updates = dir.path().join("updates.jsonl");
        fs::write(
            &updates,
            r#"{"timestamp":1700000800,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s6","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000802,"method":"session/update","params":{"sessionId":"s6","update":{"sessionUpdate":"plan","entries":[{"content":"read","priority":"high","status":"completed"},{"content":"edit","priority":"medium","status":"in_progress"},{"content":"test","priority":"low","status":"pending"}]}}}
{"timestamp":1700000804,"method":"session/update","params":{"sessionId":"s6","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"todo_write","kind":"think","content":{"text":"todo_write"},"rawInput":{"merge":true,"todos":[{"content":"read","status":"completed","id":"1"},{"content":"edit","status":"in_progress","id":"2"},{"content":"test","status":"pending","id":"3"}]},"_meta":{"x.ai/tool":{"name":"todo_write"}}}}}
{"timestamp":1700000805,"method":"session/update","params":{"sessionId":"s6","update":{"sessionUpdate":"tool_call_update","toolCallId":"t1","kind":"think","rawInput":{"merge":false,"todos":[{"content":"read","status":"completed","id":"1"},{"content":"edit","status":"in_progress","id":"2"},{"content":"test","status":"pending","id":"3"}]}}}}
{"timestamp":1700000808,"method":"session/update","params":{"sessionId":"s6","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn"}}}
"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("chat_history.jsonl"),
            r#"{"type":"user","timestamp":1700000800,"content":"hello"}
{"type":"assistant","timestamp":1700000802,"content":"plan"}
{"type":"assistant","timestamp":1700000803,"content":"think"}
{"type":"assistant","timestamp":1700000807,"content":"done"}
"#,
        )
        .unwrap();
        let now = (1_700_000_808_000u64 + 120_000) as u128;
        let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_800_000, now).expect("grok");
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
        let steps = vec![
            PlanStep {
                text: "read".into(),
                status: PlanStepStatus::Completed,
            },
            PlanStep {
                text: "edit".into(),
                status: PlanStepStatus::InProgress,
            },
            PlanStep {
                text: "test".into(),
                status: PlanStepStatus::Pending,
            },
        ];
        let plans: Vec<_> = session.turns[0]
            .items
            .iter()
            .filter(|item| matches!(item, TurnItem::Plan { .. }))
            .cloned()
            .collect();
        assert_eq!(
            plans,
            [
                TurnItem::Plan {
                    steps: steps.clone(),
                },
                TurnItem::Plan { steps },
            ]
        );
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::UserMessage { text } if text == "hello"
        )));
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } if grok_plan_tool(name)
        )));
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::AssistantMessage { text } if grok_plan_tool(text)
        )));
    }

    #[test]
    fn opencode_session_maps_db_row_and_tool() {
        let dir = Tmp::dir("opencode");
        let db = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (
              id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT,
              directory TEXT, title TEXT, version TEXT,
              time_created INTEGER, time_updated INTEGER, time_archived INTEGER,
              model TEXT, tokens_input INTEGER, tokens_output INTEGER,
              tokens_reasoning INTEGER, tokens_cache_read INTEGER, tokens_cache_write INTEGER);
             CREATE TABLE message (
              id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
              time_updated INTEGER, data TEXT);
             CREATE TABLE part (
              id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
              time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
        let created = T0 as i64;
        conn.execute(
            "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model,tokens_input,tokens_output,tokens_cache_read)
             VALUES ('ses_main','p','neon','/proj/x','SEO改善','1',?1,?1,?2,1000,200,300)",
            rusqlite::params![created, r#"{"id":"deepseek-v4-flash","providerID":"opencode"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session (id,project_id,parent_id,slug,directory,title,version,time_created,time_updated,model,tokens_input,tokens_output,tokens_cache_read)
             VALUES ('ses_sub','p','ses_main','otter','/proj/x','調査','1',?1,?1,?2,10,5,0)",
            rusqlite::params![created, r#"{"id":"kimi-k2","providerID":"opencode-go"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1','ses_main',?1,?1,?2)",
            rusqlite::params![created + 1, r#"{"role":"user"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m2','ses_main',?1,?1,?2)",
            rusqlite::params![created + 4, r#"{"role":"assistant"}"#],
        )
        .unwrap();
        for (id, message, at, data) in [
            ("p1", "m1", created + 1, r#"{"type":"text","text":"調べて"}"#),
            ("p2", "m2", created + 2, r#"{"type":"reasoning","text":"まず考える"}"#),
            (
                "p3",
                "m2",
                created + 3,
                r#"{"type":"tool","tool":"bash","state":{"input":{"command":"ls -la"}}}"#,
            ),
            ("p4", "m2", created + 4, r#"{"type":"text","text":"結果です"}"#),
        ] {
            conn.execute(
                "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,?2,'ses_main',?3,?3,?4)",
                rusqlite::params![id, message, at, data],
            )
            .unwrap();
        }
        drop(conn);

        let now = T0 as u128;
        let agents = parsers::scan_opencode_db(&db, now).unwrap();
        let sub = agents.iter().find(|agent| agent.session_id == "ses_sub").unwrap();
        let sub_session = from_agent(sub);
        assert_eq!(sub_session.id, SessionId("ses_sub".into()));
        assert_eq!(sub_session.agent, AgentKind::OpenCode);
        assert_eq!(sub_session.parent, Some(SessionId("ses_main".into())));
        assert_eq!(sub_session.model.model.as_deref(), Some("kimi-k2"));
        assert_eq!(sub_session.model.provider.as_deref(), Some("opencode-go"));
        assert_eq!(sub_session.turns.len(), 1);
        assert!(sub_session.turns[0].items.is_empty());
        assert_eq!(sub_session.turns[0].status, TurnStatus::Completed);

        let mut main = agents
            .into_iter()
            .find(|agent| agent.session_id == "ses_main")
            .unwrap();
        parsers::opencode_detail(&mut main);
        let session = from_agent(&main);
        assert_eq!(session.id, SessionId("ses_main".into()));
        assert_eq!(session.agent, AgentKind::OpenCode);
        assert_eq!(session.title.as_deref(), Some("SEO改善"));
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/proj/x")));
        assert_eq!(session.parent, None);
        assert_eq!(session.model.model.as_deref(), Some("deepseek-v4-flash"));
        assert_eq!(session.model.effort, None);
        assert_eq!(session.model.service_tier, None);
        assert_eq!(
            session.usage,
            TokenUsage {
                input: 1000,
                cached_input: 300,
                cache_write: 0,
                output: 200,
                reasoning: 0,
            }
        );
        assert_eq!(session.started_at, Some(T0));
        assert_eq!(session.turns.len(), 1);
        assert_eq!(
            roles(&session.turns[0].items),
            ["user", "command", "assistant", "reasoning"]
        );
        assert_eq!(
            session.turns[0].items[0],
            TurnItem::UserMessage {
                text: "調べて".into()
            }
        );
        assert_eq!(
            session.turns[0].items[1],
            TurnItem::Command {
                context: CommandContext { started_at: Some(T0 + 3), cwd: None },
                command: "ls -la".into(),
                exit_code: None,
                output: None,
            end: CommandEnd::Unspecified,
        }
        );
        assert!(!session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } if opencode_shell_name(name)
        )));
        assert_eq!(session.turns[0].status, TurnStatus::Running);
        assert_eq!(session.turns[0].started_at, Some(T0 + 1));
        assert_eq!(session.turns[0].completed_at, None);
        assert_eq!(session.context, None);
        assert_eq!(session.git, None);
        assert!(session.turns.iter().all(|turn| turn.checkpoint.is_none()));
    }

    #[test]
    fn opencode_bash_command() {
        let dir = Tmp::dir("opencode-bash");
        let db = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (
              id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT,
              directory TEXT, title TEXT, version TEXT,
              time_created INTEGER, time_updated INTEGER, time_archived INTEGER,
              model TEXT, tokens_input INTEGER, tokens_output INTEGER,
              tokens_reasoning INTEGER, tokens_cache_read INTEGER, tokens_cache_write INTEGER);
             CREATE TABLE message (
              id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
              time_updated INTEGER, data TEXT);
             CREATE TABLE part (
              id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
              time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
        let created = T0 as i64;
        conn.execute(
            "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model)
             VALUES ('ses_bash','p','shell','/tmp/proj','hello','1',?1,?1,'kimi')",
            [created],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1','ses_bash',?1,?1,?2)",
            rusqlite::params![created + 1, r#"{"role":"user"}"#],
        )
        .unwrap();
        for (id, at, data) in [
            ("p1", created + 1, r#"{"type":"text","text":"hello"}"#),
            (
                "p2",
                created + 2,
                r#"{"type":"tool","tool":"bash","state":{"input":{"command":"ls /tmp/proj"},"output":"a.txt"}}"#,
            ),
            (
                "p3",
                created + 3,
                r#"{"type":"tool","tool":"bash","state":{"status":"error","input":{"command":"false"},"output":"nope"}}"#,
            ),
        ] {
            conn.execute(
                "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,'m1','ses_bash',?2,?2,?3)",
                rusqlite::params![id, at, data],
            )
            .unwrap();
        }
        drop(conn);

        let mut agent = parsers::scan_opencode_db(&db, T0 as u128)
            .unwrap()
            .into_iter()
            .find(|agent| agent.session_id == "ses_bash")
            .unwrap();
        parsers::opencode_detail(&mut agent);
        let session = from_agent(&agent);
        let commands: Vec<_> = session
            .turns
            .iter()
            .flat_map(|turn| &turn.items)
            .filter(|item| matches!(item, TurnItem::Command { .. }))
            .cloned()
            .collect();
        assert_eq!(
            commands,
            [
                TurnItem::Command {
                    context: CommandContext { started_at: Some(T0 + 2), cwd: None },
                    command: "ls /tmp/proj".into(),
                    exit_code: None,
                    output: Some("a.txt".into()),
            end: CommandEnd::Unspecified,
        },
                TurnItem::Command {
                    context: CommandContext { started_at: Some(T0 + 3), cwd: None },
                    command: "false".into(),
                    exit_code: Some(1),
                    output: Some("nope".into()),
                    end: CommandEnd::Failed,
                },
            ]
        );
        assert!(!session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } if opencode_shell_name(name)
        ))));
    }

    #[test]
    fn opencode_file_changes() {
        let dir = Tmp::dir("opencode-file");
        let db = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (
              id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT,
              directory TEXT, title TEXT, version TEXT,
              time_created INTEGER, time_updated INTEGER, time_archived INTEGER,
              model TEXT, tokens_input INTEGER, tokens_output INTEGER,
              tokens_reasoning INTEGER, tokens_cache_read INTEGER, tokens_cache_write INTEGER);
             CREATE TABLE message (
              id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
              time_updated INTEGER, data TEXT);
             CREATE TABLE part (
              id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
              time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
        let created = T0 as i64;
        conn.execute(
            "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model)
             VALUES ('ses_file','p','edit','/tmp/proj','hello','1',?1,?1,'kimi')",
            [created],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1','ses_file',?1,?1,?2)",
            rusqlite::params![created + 1, r#"{"role":"user"}"#],
        )
        .unwrap();
        for (id, at, data) in [
            ("p1", created + 1, r#"{"type":"text","text":"hello"}"#),
            (
                "p2",
                created + 2,
                r#"{"type":"tool","tool":"edit","state":{"status":"completed","input":{"filePath":"/tmp/proj/a.txt","oldString":"a","newString":"b\nc"}}}"#,
            ),
            (
                "p3",
                created + 3,
                r#"{"type":"tool","tool":"write","state":{"input":{"filePath":"/tmp/proj/c.txt","content":"x\ny\nz"}}}"#,
            ),
            (
                "p4",
                created + 4,
                r#"{"type":"tool","tool":"edit","state":{"status":"error","input":{"filePath":"/tmp/proj/d.txt","oldString":"z","newString":"qq"}}}"#,
            ),
        ] {
            conn.execute(
                "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,'m1','ses_file',?2,?2,?3)",
                rusqlite::params![id, at, data],
            )
            .unwrap();
        }
        drop(conn);

        let mut agent = parsers::scan_opencode_db(&db, T0 as u128)
            .unwrap()
            .into_iter()
            .find(|agent| agent.session_id == "ses_file")
            .unwrap();
        parsers::opencode_detail(&mut agent);
        let session = from_agent(&agent);
        let files: Vec<_> = session
            .turns
            .iter()
            .flat_map(|turn| &turn.items)
            .filter(|item| matches!(item, TurnItem::FileChange { .. }))
            .cloned()
            .collect();
        assert_eq!(
            files,
            [
                TurnItem::FileChange {
                    path: PathBuf::from("/tmp/proj/a.txt"),
                    additions: Some(2),
                    deletions: Some(1),
                },
                TurnItem::FileChange {
                    path: PathBuf::from("/tmp/proj/c.txt"),
                    additions: Some(3),
                    deletions: None,
                },
            ]
        );
        assert!(files.iter().all(|item| !matches!(
            item,
            TurnItem::FileChange { path, .. } if path.ends_with("d.txt")
        )));
        assert!(!session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } | TurnItem::AssistantMessage { text: name }
                if opencode_file_name(name) && !name.contains("d.txt")
        ))));
        assert!(session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } if name.contains("/d.txt")
        ))));
    }

    #[test]
    fn opencode_todowrite_plan() {
        let dir = Tmp::dir("opencode-todo");
        let db = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (
              id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT,
              directory TEXT, title TEXT, version TEXT,
              time_created INTEGER, time_updated INTEGER, time_archived INTEGER,
              model TEXT, tokens_input INTEGER, tokens_output INTEGER,
              tokens_reasoning INTEGER, tokens_cache_read INTEGER, tokens_cache_write INTEGER);
             CREATE TABLE message (
              id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
              time_updated INTEGER, data TEXT);
             CREATE TABLE part (
              id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
              time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
        let created = T0 as i64;
        conn.execute(
            "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model)
             VALUES ('ses_todo','p','plan','/tmp/proj','hello','1',?1,?1,'kimi')",
            [created],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1','ses_todo',?1,?1,?2)",
            rusqlite::params![created + 1, r#"{"role":"user"}"#],
        )
        .unwrap();
        for (id, at, data) in [
            ("p1", created + 1, r#"{"type":"text","text":"hello"}"#),
            (
                "p2",
                created + 2,
                r#"{"type":"tool","tool":"todowrite","state":{"input":{"todos":[{"content":"read","status":"completed"},{"content":"edit","status":"in_progress"},{"content":"test","status":"pending"},{"content":"skip-me","status":"cancelled"}]}}}"#,
            ),
        ] {
            conn.execute(
                "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,'m1','ses_todo',?2,?2,?3)",
                rusqlite::params![id, at, data],
            )
            .unwrap();
        }
        drop(conn);

        let mut agent = parsers::scan_opencode_db(&db, T0 as u128)
            .unwrap()
            .into_iter()
            .find(|agent| agent.session_id == "ses_todo")
            .unwrap();
        parsers::opencode_detail(&mut agent);
        assert!(agent.logs.iter().any(|log| log.role == "tool" && log.text.eq_ignore_ascii_case("todowrite")));
        let session = from_agent(&agent);
        let plans: Vec<_> = session
            .turns
            .iter()
            .flat_map(|turn| &turn.items)
            .filter(|item| matches!(item, TurnItem::Plan { .. }))
            .cloned()
            .collect();
        assert_eq!(
            plans,
            [TurnItem::Plan {
                steps: vec![
                    PlanStep {
                        text: "read".into(),
                        status: PlanStepStatus::Completed,
                    },
                    PlanStep {
                        text: "edit".into(),
                        status: PlanStepStatus::InProgress,
                    },
                    PlanStep {
                        text: "test".into(),
                        status: PlanStepStatus::Pending,
                    },
                ],
            }]
        );
        assert!(session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
            item,
            TurnItem::UserMessage { text } if text == "hello"
        ))));
        assert!(!session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
            item,
            TurnItem::OtherTool { name } if opencode_plan_name(name)
        ))));
        assert!(!session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
            item,
            TurnItem::AssistantMessage { text } if opencode_plan_name(text)
        ))));
        assert!(!session.turns.iter().any(|turn| turn.items.iter().any(|item| matches!(
            item,
            TurnItem::FileChange { .. }
        ))));
    }

    fn opencode_fixture(name: &str, session_id: &str) -> (Tmp, rusqlite::Connection) {
        let dir = Tmp::dir(name);
        let db = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (
              id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT,
              directory TEXT, title TEXT, version TEXT,
              time_created INTEGER, time_updated INTEGER, time_archived INTEGER,
              model TEXT, tokens_input INTEGER, tokens_output INTEGER,
              tokens_reasoning INTEGER, tokens_cache_read INTEGER, tokens_cache_write INTEGER);
             CREATE TABLE message (
              id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
              time_updated INTEGER, data TEXT);
             CREATE TABLE part (
              id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
              time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
        let created = T0 as i64;
        conn.execute(
            "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model)
             VALUES (?1,'p','err','/tmp/proj','hello','1',?2,?2,'kimi')",
            rusqlite::params![session_id, created],
        )
        .unwrap();
        (dir, conn)
    }

    fn load_opencode(dir: &Tmp, session_id: &str) -> Agent {
        let db = dir.path().join("opencode.db");
        let mut agent = parsers::scan_opencode_db(&db, T0 as u128)
            .unwrap()
            .into_iter()
            .find(|agent| agent.session_id == session_id)
            .unwrap();
        parsers::opencode_detail(&mut agent);
        agent
    }

    #[test]
    fn opencode_message_error_fails_turn() {
        let session_id = "ses_msg_err";
        let (dir, conn) = opencode_fixture("opencode-msg-err", session_id);
        let created = T0 as i64;
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1',?1,?2,?2,?3)",
            rusqlite::params![session_id, created + 1, r#"{"role":"user"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m2',?1,?2,?2,?3)",
            rusqlite::params![
                session_id,
                created + 2,
                r#"{"role":"assistant","finish":"error","error":"API Error: rate limit reached"}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p1','m1',?1,?2,?2,?3)",
            rusqlite::params![session_id, created + 1, r#"{"type":"text","text":"hello"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p2','m2',?1,?2,?2,?3)",
            rusqlite::params![session_id, created + 2, r#"{"type":"text","text":"stopped"}"#],
        )
        .unwrap();
        drop(conn);

        let agent = load_opencode(&dir, session_id);
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].status, TurnStatus::Failed(ErrorClass::UsageLimit));
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::AssistantMessage { text } if text == "stopped"
        )));
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::Error { class: ErrorClass::UsageLimit, message }
                if message == "API Error: rate limit reached"
        )));
    }

    #[test]
    fn opencode_tool_error_does_not_fail_turn() {
        let session_id = "ses_tool_err";
        let (dir, conn) = opencode_fixture("opencode-tool-err", session_id);
        let created = T0 as i64;
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1',?1,?2,?2,?3)",
            rusqlite::params![session_id, created + 1, r#"{"role":"user"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m2',?1,?2,?2,?3)",
            rusqlite::params![session_id, created + 2, r#"{"role":"assistant","finish":"stop"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p1','m1',?1,?2,?2,?3)",
            rusqlite::params![session_id, created + 1, r#"{"type":"text","text":"hello"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p2','m2',?1,?2,?2,?3)",
            rusqlite::params![
                session_id,
                created + 2,
                r#"{"type":"tool","tool":"bash","state":{"status":"error","input":{"command":"false"},"output":"nope","error":"nope"}}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p3','m2',?1,?2,?2,?3)",
            rusqlite::params![session_id, created + 3, r#"{"type":"text","text":"done"}"#],
        )
        .unwrap();
        drop(conn);

        let agent = load_opencode(&dir, session_id);
        assert!(agent.logs.iter().any(|log| log.role == "tool" && log.text.contains("bash")));
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 1);
        // 最終更新が scan の now と同じなので、失敗印が無い最後の turn は Running のまま。
        assert_eq!(session.turns[0].status, TurnStatus::Running);
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::AssistantMessage { text } if text == "done"
        )));
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::Command { command, exit_code: Some(1), .. } if command == "false"
        )));
        // "nope" は rate limit ではなく空でもないので Provider。
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::Error { class: ErrorClass::Provider, message } if message == "nope"
        )));
    }

    #[test]
    fn opencode_turn_status_and_duration() {
        let session_id = "ses_dur";
        let (dir, conn) = opencode_fixture("opencode-dur", session_id);
        let created = T0 as i64;
        for (id, at, data) in [
            ("m1", created + 1_000, r#"{"role":"user"}"#.to_string()),
            (
                "m2",
                created + 1_000,
                format!(
                    r#"{{"role":"assistant","finish":"stop","time":{{"created":{},"completed":{}}}}}"#,
                    T0 + 1_000,
                    T0 + 5_000
                ),
            ),
            ("m3", created + 10_000, r#"{"role":"user"}"#.to_string()),
            (
                "m4",
                created + 10_000,
                format!(
                    r#"{{"role":"assistant","finish":"stop","time":{{"created":{},"completed":{}}}}}"#,
                    T0 + 10_000,
                    T0 + 12_000
                ),
            ),
        ] {
            conn.execute(
                "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES (?1,?2,?3,?3,?4)",
                rusqlite::params![id, session_id, at, data],
            )
            .unwrap();
        }
        for (id, message, at, data) in [
            ("p1", "m1", created + 1_000, r#"{"type":"text","text":"hello"}"#),
            ("p2", "m2", created + 2_000, r#"{"type":"text","text":"one"}"#),
            ("p3", "m3", created + 10_000, r#"{"type":"text","text":"hello"}"#),
            ("p4", "m4", created + 11_000, r#"{"type":"text","text":"two"}"#),
        ] {
            conn.execute(
                "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,?2,?3,?4,?4,?5)",
                rusqlite::params![id, message, session_id, at, data],
            )
            .unwrap();
        }
        drop(conn);

        let session = from_agent(&load_opencode(&dir, session_id));
        assert_eq!(session.turns.len(), 2);
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        assert_eq!(session.turns[1].status, TurnStatus::Completed);
        assert_eq!(session.turns[0].started_at, Some(T0 + 1_000));
        assert_eq!(session.turns[0].completed_at, Some(T0 + 5_000));
        assert_eq!(session.turns[1].started_at, Some(T0 + 10_000));
        assert_eq!(session.turns[1].completed_at, Some(T0 + 12_000));
    }

    #[test]
    fn opencode_interrupted_turn() {
        let session_id = "ses_intr";
        let (dir, conn) = opencode_fixture("opencode-intr", session_id);
        let created = T0 as i64;
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m1',?1,?2,?2,?3)",
            rusqlite::params![session_id, created + 1_000, r#"{"role":"user"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES ('m2',?1,?2,?2,?3)",
            rusqlite::params![
                session_id,
                created + 2_000,
                format!(
                    r#"{{"role":"assistant","finish":"abort","time":{{"created":{},"completed":{}}}}}"#,
                    T0 + 1_000,
                    T0 + 5_000
                )
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p1','m1',?1,?2,?2,?3)",
            rusqlite::params![session_id, created + 1_000, r#"{"type":"text","text":"hello"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES ('p2','m2',?1,?2,?2,?3)",
            rusqlite::params![session_id, created + 2_000, r#"{"type":"text","text":"stopped"}"#],
        )
        .unwrap();
        drop(conn);

        let session = from_agent(&load_opencode(&dir, session_id));
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].status, TurnStatus::Interrupted);
        assert_eq!(session.turns[0].completed_at, Some(T0 + 5_000));
    }

    #[test]
    fn opencode_turn_usage_and_context() {
        let session_id = "ses_usage";
        let (dir, conn) = opencode_fixture("opencode-usage", session_id);
        let created = T0 as i64;
        conn.execute(
            "UPDATE session SET tokens_input=1000, tokens_output=200, tokens_cache_read=300 WHERE id=?1",
            [session_id],
        )
        .unwrap();
        let assistant = |completed: u64, input: u64, output: u64, reasoning: u64, read: u64, write: u64| {
            format!(
                r#"{{"role":"assistant","finish":"stop","cost":1.25,"time":{{"created":{},"completed":{}}},"tokens":{{"input":{},"output":{},"reasoning":{},"cache":{{"read":{},"write":{}}}}}}}"#,
                completed - 1,
                completed,
                input,
                output,
                reasoning,
                read,
                write
            )
        };
        for (id, at, data) in [
            ("m1", created + 1_000, r#"{"role":"user"}"#.to_string()),
            ("m2", created + 2_000, assistant(T0 + 5_000, 10, 4, 1, 2, 1)),
            ("m2b", created + 3_000, assistant(T0 + 6_000, 5, 6, 1, 1, 1)),
            ("m3", created + 10_000, r#"{"role":"user"}"#.to_string()),
            ("m4", created + 11_000, assistant(T0 + 12_000, 20, 7, 2, 4, 3)),
        ] {
            conn.execute(
                "INSERT INTO message (id,session_id,time_created,time_updated,data) VALUES (?1,?2,?3,?3,?4)",
                rusqlite::params![id, session_id, at, data],
            )
            .unwrap();
        }
        for (id, message, at, data) in [
            ("p1", "m1", created + 1_000, r#"{"type":"text","text":"hello"}"#),
            ("p2", "m2", created + 2_000, r#"{"type":"text","text":"one"}"#),
            ("p2b", "m2b", created + 3_000, r#"{"type":"text","text":"more"}"#),
            ("p3", "m3", created + 10_000, r#"{"type":"text","text":"hello"}"#),
            ("p4", "m4", created + 11_000, r#"{"type":"text","text":"two"}"#),
        ] {
            conn.execute(
                "INSERT INTO part (id,message_id,session_id,time_created,time_updated,data) VALUES (?1,?2,?3,?4,?4,?5)",
                rusqlite::params![id, message, session_id, at, data],
            )
            .unwrap();
        }
        drop(conn);

        let session = from_agent(&load_opencode(&dir, session_id));
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
        assert_eq!(session.turns.len(), 2);
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        assert_eq!(session.turns[1].status, TurnStatus::Completed);
        assert_eq!(
            session.usage,
            TokenUsage {
                input: 1000,
                cached_input: 300,
                cache_write: 0,
                output: 200,
                reasoning: 0,
            }
        );
        assert_eq!(
            session.turns[0].usage,
            Some(TokenUsage {
                input: 15,
                cached_input: 3,
                cache_write: 2,
                output: 10,
                reasoning: 2,
            })
        );
        assert_eq!(
            session.turns[1].usage,
            Some(TokenUsage {
                input: 20,
                cached_input: 4,
                cache_write: 3,
                output: 7,
                reasoning: 2,
            })
        );
        assert_eq!(
            session.context,
            Some(ContextWindow {
                used: 20 + 4 + 3,
                max: None,
                auto_compact_threshold: None,
            })
        );
        assert_eq!(session.model.effort, None);
    }

    #[test]
    fn devin_session_maps_db_and_tool_log() {
        let dir = Tmp::dir("devin");
        let db = dir.path().join("sessions.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
              id TEXT PRIMARY KEY, working_directory TEXT NOT NULL, backend_type TEXT NOT NULL,
              model TEXT NOT NULL, agent_mode TEXT NOT NULL, created_at INTEGER NOT NULL,
              last_activity_at INTEGER NOT NULL, title TEXT, hidden INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE message_nodes (
              row_id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
              node_id INTEGER NOT NULL, parent_node_id INTEGER, chat_message TEXT NOT NULL,
              created_at INTEGER NOT NULL);",
        )
        .unwrap();
        let sec = (T0 / 1000) as i64;
        conn.execute(
            "INSERT INTO sessions VALUES ('s-main','/proj/hisyocode','windsurf','swe-2-high','bypass',?1,?1,'エージェントを増やす',0)",
            [sec],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_nodes (session_id,node_id,chat_message,created_at) VALUES \
             ('s-main',1,'{\"role\":\"user\",\"content\":\"エージェントを増やして\"}',?1),\
             ('s-main',2,'{\"role\":\"assistant\",\"content\":\"\",\"metadata\":{\"metrics\":{\"input_tokens\":100,\"output_tokens\":20,\"cache_read_tokens\":50},\"extensions\":{\"chisel/tool_call_content\":{\"a\":{\"title\":\"Ran cargo test\"}}}}}',?1)",
            [sec],
        )
        .unwrap();
        drop(conn);

        let agents = parsers::scan_devin_db(&db, T0 as u128).unwrap();
        let mut main = agents
            .into_iter()
            .find(|agent| agent.session_id == "s-main")
            .expect("devin main");
        parsers::devin_detail(&mut main);
        let session = from_agent(&main);
        assert_eq!(session.id, SessionId("s-main".into()));
        assert_eq!(session.agent, AgentKind::Devin);
        assert_eq!(session.title.as_deref(), Some("エージェントを増やす"));
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/proj/hisyocode")));
        assert_eq!(session.model.model.as_deref(), Some("swe-2-high"));
        assert_eq!(session.parent, None);
        assert_eq!(
            session.usage,
            TokenUsage {
                input: 100,
                cached_input: 50,
                cache_write: 0,
                output: 20,
                reasoning: 0,
            }
        );
        assert_eq!(session.turns.len(), 1);
        assert_eq!(roles(&session.turns[0].items), ["user", "tool"]);
        assert_eq!(
            session.turns[0].items[1],
            TurnItem::OtherTool {
                name: "Ran cargo test".into()
            }
        );
        assert_eq!(session.turns[0].status, TurnStatus::Running);
        assert_eq!(
            session.turns[0].usage,
            Some(TokenUsage {
                input: 100,
                cached_input: 50,
                cache_write: 0,
                output: 20,
                reasoning: 0,
            })
        );
        assert_eq!(session.model.effort, None);
        assert_eq!(session.context, None);
        assert_eq!(session.git, None);
    }

    #[test]
    fn cursor_store_maps_meta() {
        let dir = Tmp::dir("cursor");
        let composer = "composer-1";
        let store = dir.path().join("myproj").join(composer);
        fs::create_dir_all(&store).unwrap();
        let db = store.join("store.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE meta (key TEXT, value TEXT);
             INSERT INTO meta (key, value) VALUES ('name', '時計の修正');
             INSERT INTO meta (key, value) VALUES ('lastUsedModel', 'gpt-5');
             INSERT INTO meta (key, value) VALUES ('createdAt', '{T0}');"
        ))
        .unwrap();
        drop(conn);

        let agent = parsers::scan_cursor_store(&db, "cursor", (T0 + 50) as u128, (T0 + 90_000) as u128)
            .expect("cursor");
        let session = from_agent(&agent);
        assert_eq!(session.agent, AgentKind::Cursor);
        assert_eq!(session.title.as_deref(), Some("時計の修正"));
        assert_eq!(session.model.model.as_deref(), Some("gpt-5"));
        assert_eq!(session.id, SessionId(composer.into()));
        assert_eq!(session.started_at, Some(T0));
        assert_eq!(session.cwd, None);
        // meta に本文は無い。idle なので空の完了 turn が一つ残る。
        assert_eq!(session.turns.len(), 1);
        assert!(session.turns[0].items.is_empty());
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        assert_eq!(session.turns[0].started_at, Some(T0));
        assert_eq!(session.turns[0].completed_at, None);
        assert_eq!(session.turns[0].usage, None);
    }

    #[test]
    fn sai_done_maps_to_completed() {
        let file = Tmp::file("sai");
        fs::write(
            file.path(),
            r#"{"id":"20260917-abc123","status":"completed","task":"認証まわりを直して","cwd":"/work/repo","pid":1,"model":"gpt-5","createdAt":"2026-09-17T10:00:00Z","updatedAt":"2026-09-17T10:05:00Z","result":"直しました"}"#,
        )
        .unwrap();
        let agent = parsers::parse_sai_run(file.path(), T0 as u128, (T0 + 60_000) as u128).expect("sai");
        let session = from_agent(&agent);
        assert_eq!(session.agent, AgentKind::Other("sai".into()));
        assert_eq!(session.id, SessionId("/work/repo:20260917-abc123".into()));
        assert_eq!(session.title.as_deref(), Some("認証まわりを直して"));
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/work/repo")));
        assert_eq!(session.model.model.as_deref(), Some("gpt-5"));
        assert_eq!(session.turns.len(), 1);
        assert_eq!(
            session.turns[0].items,
            [
                TurnItem::UserMessage {
                    text: "認証まわりを直して".into()
                },
                TurnItem::AssistantMessage {
                    text: "直しました".into()
                },
            ]
        );
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        assert_eq!(session.turns[0].started_at, Some(1_789_639_200_000));
        assert_eq!(session.turns[0].completed_at, Some(1_789_639_500_000));
        assert_eq!(session.git, None);
        assert_eq!(session.context, None);
    }

    #[test]
    fn sai_failed_and_cancelled_status() {
        let failed = Tmp::file("sai-failed");
        fs::write(
            failed.path(),
            r#"{"id":"fail-1","status":"failed","task":"直して","cwd":"/tmp/proj","model":"gpt-5","createdAt":"2026-09-17T10:00:00Z","updatedAt":"2026-09-17T10:05:00Z","error":"API Error: rate limit reached"}"#,
        )
        .unwrap();
        let agent = parsers::parse_sai_run(failed.path(), T0 as u128, (T0 + 60_000) as u128).expect("sai");
        assert_eq!(agent.status, "error");
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 1);
        assert_eq!(
            session.turns[0].status,
            TurnStatus::Failed(ErrorClass::UsageLimit)
        );
        assert!(session.turns[0].items.contains(&TurnItem::Error {
            class: ErrorClass::UsageLimit,
            message: "API Error: rate limit reached".into(),
        }));

        let cancelled = Tmp::file("sai-cancel");
        fs::write(
            cancelled.path(),
            r#"{"id":"cancel-1","status":"cancelled","task":"直して","cwd":"/tmp/proj","model":"gpt-5","createdAt":"2026-09-17T10:00:00Z","updatedAt":"2026-09-17T10:05:00Z","result":"途中"}"#,
        )
        .unwrap();
        let agent = parsers::parse_sai_run(cancelled.path(), T0 as u128, (T0 + 60_000) as u128).expect("sai");
        assert_eq!(agent.status, "interrupted");
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].status, TurnStatus::Interrupted);
    }

    #[test]
    fn codex_native_turn_boundaries() {
        let now = (T0 + 86_400_000) as u128;
        let agent = parse(
            "codex-turns",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-turns","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001,"turn_id":"t1"}}
{"timestamp":1700000001500,"type":"event_msg","payload":{"type":"user_message","message":"add a line"}}
{"timestamp":1700000001800,"type":"event_msg","payload":{"type":"agent_message","message":"first"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"add another"}}
{"timestamp":1700000002500,"type":"event_msg","payload":{"type":"agent_message","message":"second"}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"task_complete","started_at":1700000001,"completed_at":1700000003,"turn_id":"t1"}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000004,"turn_id":"t2"}}
{"timestamp":1700000004500,"type":"event_msg","payload":{"type":"user_message","message":"stop here"}}
{"timestamp":1700000005000,"type":"event_msg","payload":{"type":"turn_aborted","turn_id":"t2","reason":"interrupted"}}
{"timestamp":1700000006000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000006,"turn_id":"t3"}}
{"timestamp":1700000006500,"type":"event_msg","payload":{"type":"user_message","message":"keep going"}}
"#,
            now,
        );
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 3);
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        assert_eq!(session.turns[0].started_at, Some(1_700_000_001_000));
        assert_eq!(session.turns[0].completed_at, Some(1_700_000_003_000));
        assert_eq!(
            roles(&session.turns[0].items),
            ["user", "assistant", "user", "assistant"]
        );
        assert_eq!(session.turns[1].status, TurnStatus::Interrupted);
        assert_eq!(session.turns[1].started_at, Some(1_700_000_004_000));
        assert_eq!(session.turns[1].completed_at, Some(1_700_000_005_000));
        assert_eq!(
            session.turns[1].items,
            [TurnItem::UserMessage {
                text: "stop here".into()
            }]
        );
        assert_eq!(session.turns[2].status, TurnStatus::Interrupted);
        assert_eq!(session.turns[2].started_at, Some(1_700_000_006_000));
        assert_eq!(session.turns[2].completed_at, None);
        assert_eq!(agent.status, "idle");

        let waiting = parse(
            "codex-wait",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-wait","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001}}
{"timestamp":1700000001500,"type":"event_msg","payload":{"type":"user_message","message":"run it"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"exec_approval_request","command":"cargo test"}}
"#,
            now,
        );
        let waiting = from_agent(&waiting);
        assert_eq!(waiting.turns.len(), 1);
        assert_eq!(waiting.turns[0].status, TurnStatus::WaitingApproval);
        assert_eq!(waiting.turns[0].completed_at, None);
        assert_eq!(waiting.pending_approvals[0].kind, ApprovalKind::Command);
    }

    #[test]
    fn codex_turn_context_effort() {
        let now = (T0 + 2_000) as u128;
        let cases = [
            ("minimal", ReasoningEffort::Minimal),
            ("low", ReasoningEffort::Low),
            ("medium", ReasoningEffort::Medium),
            ("high", ReasoningEffort::High),
            ("xhigh", ReasoningEffort::XHigh),
            ("HIGH", ReasoningEffort::High),
            ("turbo", ReasoningEffort::Other("turbo".into())),
        ];
        for (word, expect) in cases {
            let body = format!(
                r#"{{"timestamp":1700000000000,"type":"session_meta","payload":{{"id":"sess-effort","cwd":"/tmp/proj"}}}}
{{"timestamp":1700000001000,"type":"turn_context","payload":{{"effort":"{word}","model":"gpt-5.4"}}}}
{{"timestamp":1700000002000,"type":"event_msg","payload":{{"type":"user_message","message":"hello"}}}}
"#
            );
            let agent = parse(&format!("effort-{word}"), "codex", &body, now);
            let session = from_agent(&agent);
            assert_eq!(session.model.effort, Some(expect), "{word}");
            assert_eq!(session.model.model.as_deref(), Some("gpt-5.4"), "{word}");
        }

        let nested = parse(
            "effort-nested",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-effort","cwd":"/tmp/proj"}}
{"timestamp":1700000001000,"type":"turn_context","payload":{"model":"gpt-5.4","collaboration_mode":{"settings":{"reasoning_effort":"xhigh"}}}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"hello"}}
"#,
            now,
        );
        assert_eq!(from_agent(&nested).model.effort, Some(ReasoningEffort::XHigh));

        let field = parse(
            "effort-field",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-effort","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"turn_context","payload":{"reasoning_effort":"low"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"hello"}}
"#,
            now,
        );
        assert_eq!(from_agent(&field).model.effort, Some(ReasoningEffort::Low));

        let prefer = parse(
            "effort-prefer",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-effort","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"turn_context","payload":{"effort":"minimal","collaboration_mode":{"settings":{"reasoning_effort":"high"}}}}
{"timestamp":1700000001500,"type":"turn_context","payload":{"effort":"high"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"hello"}}
"#,
            now,
        );
        let session = from_agent(&prefer);
        assert_eq!(session.model.effort, Some(ReasoningEffort::High));
        let raw = serde_json::to_string(&prefer).unwrap();
        assert!(!raw.contains("saw_window"));
        assert!(!raw.contains("context_max"));
    }

    #[test]
    fn codex_context_window_uses_last_total_tokens() {
        let now = (T0 + 5_000) as u128;
        let agent = parse(
            "codex-window",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-window","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"hello"}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":200000,"last_token_usage":{"input_tokens":100,"cached_input_tokens":10,"cache_write_input_tokens":3,"output_tokens":8,"reasoning_output_tokens":2,"total_tokens":110},"total_token_usage":{"input_tokens":100,"cached_input_tokens":10,"output_tokens":8,"reasoning_output_tokens":2,"total_tokens":110}}}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000004000}}
"#,
            now,
        );
        let session = from_agent(&agent);
        assert_eq!(
            session.context,
            Some(ContextWindow {
                used: 110,
                max: Some(200_000),
                auto_compact_threshold: None,
            })
        );
        assert_eq!(
            session.usage,
            TokenUsage {
                input: 100,
                cached_input: 10,
                cache_write: 0,
                output: 8,
                reasoning: 2,
            }
        );

        let input_only = parse(
            "codex-window-input",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-window","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":8000,"last_token_usage":{"input_tokens":42,"output_tokens":1}}}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000004000}}
"#,
            now,
        );
        assert_eq!(
            from_agent(&input_only).context,
            Some(ContextWindow {
                used: 42,
                max: Some(8_000),
                auto_compact_threshold: None,
            })
        );
    }

    #[test]
    fn codex_turn_usage_sums_last_token_usage() {
        let now = (T0 + 9_000) as u128;
        let agent = parse(
            "codex-usage",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-usage","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"user_message","message":"first"}}
{"timestamp":1700000002500,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":10,"cached_input_tokens":4,"cache_write_input_tokens":2,"output_tokens":1,"reasoning_output_tokens":3,"total_tokens":14},"total_token_usage":{"input_tokens":999,"cached_input_tokens":1,"output_tokens":2,"reasoning_output_tokens":3,"total_tokens":1004}}}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":5,"cached_input_tokens":0,"cache_write_input_tokens":1,"output_tokens":2,"reasoning_output_tokens":0,"total_tokens":7},"total_token_usage":{"input_tokens":999,"cached_input_tokens":1,"output_tokens":2,"reasoning_output_tokens":3,"total_tokens":1004}}}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000004000}}
{"timestamp":1700000005000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000005000}}
{"timestamp":1700000006000,"type":"event_msg","payload":{"type":"user_message","message":"second"}}
{"timestamp":1700000007000,"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":7,"cached_input_tokens":1,"cache_write_input_tokens":0,"output_tokens":1,"reasoning_output_tokens":0,"total_tokens":8},"total_token_usage":{"input_tokens":999,"cached_input_tokens":1,"output_tokens":2,"reasoning_output_tokens":3,"total_tokens":1004}}}}
{"timestamp":1700000008000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000008000}}
"#,
            now,
        );
        let session = from_agent(&agent);
        assert_eq!(
            session.usage,
            TokenUsage {
                input: 999,
                cached_input: 1,
                cache_write: 0,
                output: 2,
                reasoning: 3,
            }
        );
        assert_eq!(session.turns.len(), 2);
        assert_eq!(
            session.turns[0].usage,
            Some(TokenUsage {
                input: 15,
                cached_input: 4,
                cache_write: 3,
                output: 3,
                reasoning: 3,
            })
        );
        assert_eq!(
            session.turns[1].usage,
            Some(TokenUsage {
                input: 7,
                cached_input: 1,
                cache_write: 0,
                output: 1,
                reasoning: 0,
            })
        );
    }

    #[test]
    fn codex_errors_fail_the_turn() {
        let now = (T0 + 20_000) as u128;
        let agent = parse(
            "codex-errors",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-err","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000001500,"type":"event_msg","payload":{"type":"user_message","message":"hello"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"error","message":"rate limit exceeded"}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000003000}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000004000}}
{"timestamp":1700000004500,"type":"event_msg","payload":{"type":"user_message","message":"again"}}
{"timestamp":1700000005000,"type":"event_msg","payload":{"type":"stream_error","message":"upstream closed"}}
{"timestamp":1700000006000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000006000}}
{"timestamp":1700000007000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000007000}}
{"timestamp":1700000007500,"type":"event_msg","payload":{"type":"user_message","message":"third"}}
{"timestamp":1700000008000,"type":"event_msg","payload":{"type":"error"}}
{"timestamp":1700000009000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000009000}}
{"timestamp":1700000010000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000010000}}
{"timestamp":1700000010500,"type":"event_msg","payload":{"type":"user_message","message":"fourth"}}
{"timestamp":1700000011000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000011000,"error":{"message":"usage limit reached","codex_error_info":"other"}}}
"#,
            now,
        );
        let session = from_agent(&agent);
        assert_eq!(session.turns.len(), 4);
        assert_eq!(session.turns[0].status, TurnStatus::Failed(ErrorClass::UsageLimit));
        assert_eq!(
            session.turns[0].items.last(),
            Some(&TurnItem::Error {
                class: ErrorClass::UsageLimit,
                message: "rate limit exceeded".into(),
            })
        );
        assert_eq!(session.turns[0].completed_at, Some(1_700_000_003_000));
        assert_eq!(session.turns[1].status, TurnStatus::Failed(ErrorClass::Provider));
        assert_eq!(
            session.turns[1].items.last(),
            Some(&TurnItem::Error {
                class: ErrorClass::Provider,
                message: "upstream closed".into(),
            })
        );
        assert_eq!(session.turns[2].status, TurnStatus::Failed(ErrorClass::Unknown));
        assert_eq!(
            session.turns[2].items.last(),
            Some(&TurnItem::Error {
                class: ErrorClass::Unknown,
                message: String::new(),
            })
        );
        assert_eq!(session.turns[3].status, TurnStatus::Failed(ErrorClass::UsageLimit));
        assert_eq!(
            session.turns[3].items.last(),
            Some(&TurnItem::Error {
                class: ErrorClass::UsageLimit,
                message: "usage limit reached".into(),
            })
        );
    }

    #[test]
    fn codex_shell_and_exec_commands() {
        let now = (T0 + 8_000) as u128;
        let big = "x".repeat(3000);
        let body = format!(
            r#"{{"timestamp":1700000000000,"type":"session_meta","payload":{{"id":"sess-cmd","cwd":"/tmp/proj","model":"gpt-5.4"}}}}
{{"timestamp":1700000001000,"type":"event_msg","payload":{{"type":"task_started","started_at":1700000001000}}}}
{{"timestamp":1700000001500,"type":"event_msg","payload":{{"type":"user_message","message":"run it"}}}}
{{"timestamp":1700000002000,"type":"response_item","payload":{{"type":"function_call","name":"shell","call_id":"c1","arguments":"{{\"command\":\"echo hello\"}}"}}}}
{{"timestamp":1700000002500,"type":"event_msg","payload":{{"type":"exec_command_end","call_id":"c1","exit_code":0,"aggregated_output":"hello\n"}}}}
{{"timestamp":1700000003000,"type":"response_item","payload":{{"type":"function_call","name":"exec_command","call_id":"c2","arguments":{{"command":["cargo","test","--","--lib"]}}}}}}
{{"timestamp":1700000003500,"type":"response_item","payload":{{"type":"function_call","name":"shell","call_id":"c3","arguments":"{{\"command\":\"echo big\"}}"}}}}
{{"timestamp":1700000004000,"type":"event_msg","payload":{{"type":"exec_command_end","call_id":"c3","exit_code":1,"aggregated_output":"{big}"}}}}
{{"timestamp":1700000005000,"type":"event_msg","payload":{{"type":"task_complete","completed_at":1700000005000}}}}
"#
        );
        let session = from_agent(&parse("codex-cmd", "codex", &body, now));
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        let commands: Vec<_> = session.turns[0]
            .items
            .iter()
            .filter_map(|item| match item {
                TurnItem::Command {
                    command,
                    exit_code,
                    output, .. } => Some((command.as_str(), *exit_code, output.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(commands.len(), 3);
        assert_eq!(commands[0].0, "echo hello");
        assert_eq!(commands[0].1, Some(0));
        assert_eq!(commands[0].2.as_deref(), Some("hello\n"));
        assert_eq!(commands[1].0, "cargo test -- --lib");
        assert_eq!(commands[1].1, None);
        assert_eq!(commands[1].2, None);
        assert_eq!(commands[2].0, "echo big");
        assert_eq!(commands[2].1, Some(1));
        let output = commands[2].2.as_ref().unwrap();
        assert_eq!(output.chars().count(), 2048);
        assert!(output.starts_with('x'));
        assert!(output.ends_with('…'));
    }

    #[test]
    fn codex_file_changes_from_patch() {
        let now = (T0 + 8_000) as u128;
        let agent = parse(
            "codex-patch",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-patch","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000001500,"type":"event_msg","payload":{"type":"user_message","message":"edit files"}}
{"timestamp":1700000002000,"type":"event_msg","payload":{"type":"patch_apply_begin","call_id":"p1","changes":{"/tmp/proj/a.txt":{"type":"update"}}}}
{"timestamp":1700000002500,"type":"event_msg","payload":{"type":"patch_apply_end","call_id":"p1","changes":{"/tmp/proj/a.txt":{"type":"update","unified_diff":"@@ -1 +1 @@\n-old\n+new\n"},"/tmp/proj/b.txt":{"type":"add","content":"one\ntwo\n"},"/tmp/proj/c.txt":{"type":"delete","content":"gone\n"},"/tmp/proj/d.txt":{"type":"update"}}}}
{"timestamp":1700000003000,"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"p2","input":"*** Begin Patch\n*** Update File: /tmp/proj/e.txt\n@@\n-a\n+b\n+c\n*** Add File: /tmp/proj/f.txt\n+hello\n*** End Patch\n"}}
{"timestamp":1700000004000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000004000}}
"#,
            now,
        );
        let session = from_agent(&agent);
        let files: Vec<_> = session.turns[0]
            .items
            .iter()
            .filter_map(|item| match item {
                TurnItem::FileChange {
                    path,
                    additions,
                    deletions,
                } => Some((path.as_path(), *additions, *deletions)),
                _ => None,
            })
            .collect();
        assert_eq!(
            files,
            [
                (Path::new("/tmp/proj/a.txt"), Some(1), Some(1)),
                (Path::new("/tmp/proj/b.txt"), Some(2), Some(0)),
                (Path::new("/tmp/proj/c.txt"), Some(0), Some(1)),
                (Path::new("/tmp/proj/d.txt"), None, None),
                (Path::new("/tmp/proj/e.txt"), Some(2), Some(1)),
                (Path::new("/tmp/proj/f.txt"), Some(1), Some(0)),
            ]
        );
    }

    #[test]
    fn codex_update_plan_steps() {
        let now = (T0 + 4_000) as u128;
        let agent = parse(
            "codex-plan",
            "codex",
            r#"{"timestamp":1700000000000,"type":"session_meta","payload":{"id":"sess-plan","cwd":"/tmp/proj","model":"gpt-5.4"}}
{"timestamp":1700000001000,"type":"event_msg","payload":{"type":"task_started","started_at":1700000001000}}
{"timestamp":1700000001500,"type":"event_msg","payload":{"type":"user_message","message":"plan it"}}
{"timestamp":1700000002000,"type":"response_item","payload":{"type":"function_call","name":"update_plan","call_id":"plan-1","arguments":"{\"plan\":[{\"step\":\"read the file\",\"status\":\"completed\"},{\"step\":\"edit it\",\"status\":\"in_progress\"},{\"step\":\"check\",\"status\":\"blocked\"}]}"}}
{"timestamp":1700000003000,"type":"event_msg","payload":{"type":"task_complete","completed_at":1700000003000}}
"#,
            now,
        );
        let session = from_agent(&agent);
        assert_eq!(
            session.turns[0].items.iter().find(|item| matches!(item, TurnItem::Plan { .. })),
            Some(&TurnItem::Plan {
                steps: vec![
                    PlanStep {
                        text: "read the file".into(),
                        status: PlanStepStatus::Completed,
                    },
                    PlanStep {
                        text: "edit it".into(),
                        status: PlanStepStatus::InProgress,
                    },
                    PlanStep {
                        text: "check".into(),
                        status: PlanStepStatus::Pending,
                    },
                ],
            })
        );
    }
}
