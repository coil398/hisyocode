//! プロバイダプロセスを所有するための境界。
//!
//! 使用量とレート制限は、この Supervisor が所有するプロバイダプロセス自身が
//! 発したイベントを記録する。OpenCode Go と Cursor の利用枠だけは、CLI が保存した
//! ログイン情報を読み取り専用で使い、各社の公開 API から取る（`limit_probe`）。

mod fake;
pub mod delegate;
pub mod launch;
pub mod location;
pub mod proc;
mod session_lease;
pub const HISTORY_IN_USE: &str = "別のプロセスがこの会話を使用中です";
pub fn history_writer_active(home: &std::path::Path, thread_id: &str, provider: &str, location: &location::Location, native_id: &str) -> bool {
    session_lease::SessionLease::history_writer_active(home, thread_id, provider, location, native_id)
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use session_lease::native_start as process_start;
#[cfg(windows)]
pub(crate) use windows_job::process_start;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn process_start(_: u32) -> std::io::Result<Option<String>> {
    Ok(None)
}
#[cfg(windows)]
pub(crate) mod windows_job;
pub mod rpc;
pub mod prompt;
mod supervisor;
mod limit_probe;
pub mod codex;
pub mod claude;
mod claude_commands;
mod approval_diff;
pub mod acp;
mod acp_config;
mod command_approval;
pub mod opencode;
pub mod agy;
pub mod grok;
pub mod sakana;
pub mod deepseek;

pub use codex::CodexAdapter;
pub use claude::ClaudeAdapter;
pub use opencode::OpenCodeAdapter;
pub use agy::AgyAdapter;
pub use grok::GrokAdapter;
pub use sakana::SakanaAdapter;
pub use deepseek::DeepSeekAdapter;
#[cfg(test)]
pub(crate) use fake::FakeOp;
pub use fake::{FakeAdapter, FakeRule, FakeScript};
pub use prompt::{mime_of, parse_slash, PromptPart, SlashOp, IMAGE_UNSUPPORTED};
pub use supervisor::{probe_limit_at, EventWindow, LimitEvent, LimitEvents, LocatedLimit, ProviderInfo, QueuedTurnAction, QueuedTurnOutcome, SubscriptionGap, SubscriptionId, Supervisor, ThreadInfo};
pub use supervisor::rpc as supervisor_rpc;
pub(crate) use supervisor::WeakSupervisor;

use std::sync::{Arc, mpsc::Sender};

use serde::{Deserialize, Serialize};

use crate::session::{PermissionMode, Timestamp, TokenUsage};

/// アイテム本文と差分テキストの上限。超えた分は `bound` が切る。
pub const ITEM_TEXT_MAX_BYTES: usize = 16 * 1024;
/// 承認詳細の上限。
pub const DETAIL_MAX_BYTES: usize = 4 * 1024;
/// `bound` が切り捨てた末尾に付ける印。
pub const BOUND_MARKER: &str = "…[truncated]";
/// スレッドごとの再生リングの既定件数。
pub const EVENT_RING: usize = 2000;

/// 組み込みプロバイダ。実行ファイルやログイン状態の確認は probe で行う。
pub fn builtin_adapters() -> Vec<Arc<dyn Adapter>> {
    vec![
        Arc::new(CodexAdapter::new()),
        Arc::new(ClaudeAdapter::new()),
        Arc::new(OpenCodeAdapter::new()),
        Arc::new(AgyAdapter::new()),
        Arc::new(GrokAdapter::new()),
        Arc::new(DeepSeekAdapter::new()),
        Arc::new(SakanaAdapter),
        Arc::new(acp::AcpAdapter::cursor()),
        Arc::new(acp::AcpAdapter::devin()),
    ]
}

/// プロバイダの識別子。`"codex"` `"claude"` `"opencode"` `"agy"` `"grok"` `"fake"`。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderId(pub String);

impl ProviderId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// hisyocode 側のスレッド id。`"h-"` と 16 桁の十六進。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadId(pub String);

impl ThreadId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// アダプタが本当に実装している操作だけを true にする。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub resume: bool,
    pub fork: bool,
    pub steer: bool,
    pub interrupt: bool,
    pub rollback: bool,
    pub subagents: bool,
    pub approvals: bool,
    pub rate_limits: bool,
    pub models: bool,
    #[serde(default)]
    pub images: bool,
    /// 作業中に送った文をアダプタが預かり、止めずに作業中のターンへ取り込む。
    #[serde(default)]
    pub mid_turn_prompt: bool,
    #[serde(default)]
    pub goal_pause: bool,
}

impl Capabilities {
    pub fn all() -> Self {
        Self {
            resume: true,
            fork: true,
            steer: true,
            interrupt: true,
            rollback: true,
            subagents: true,
            approvals: true,
            rate_limits: true,
            models: true,
            images: true,
            mid_turn_prompt: true,
            goal_pause: false,
        }
    }

    pub fn none() -> Self {
        Self {
            resume: false,
            fork: false,
            steer: false,
            interrupt: false,
            rollback: false,
            subagents: false,
            approvals: false,
            rate_limits: false,
            models: false,
            images: false,
            mid_turn_prompt: false,
            goal_pause: false,
        }
    }
}

/// 実行ファイルの有無。実アダプタはホストの PATH を見て、無ければ Windows 上の WSL を見る。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Availability {
    Ready { version: String },
    Missing,
    Broken { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectLaunch {
    pub id: String,
    #[serde(default)]
    pub coordinator: bool,
    #[serde(skip)]
    pub instructions: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectLaunch>,
    /// Set by the local side-session launcher or restored from its thread history.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub side_session: bool,
    #[serde(default, alias = "codex_profile", skip_serializing_if = "Option::is_none")]
    pub account_profile: Option<String>,
    pub cwd: std::path::PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_folders: Vec<String>,
    pub model: Option<String>,
    pub permission_mode: PermissionMode,
    pub initial_prompt: Option<String>,
    pub resume_native_id: Option<String>,
    pub fork_from_native_id: Option<String>,
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<CodexSpeed>,
    /// 子プロセスの場所。JSON から省いたときは `Native`。
    /// `cwd` はその場所自身のパス形式で表す。WSL なら Linux の絶対パス。
    #[serde(default)]
    pub location: location::Location,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Idle,
    Running,
    WaitingApproval,
}

/// Codex の速度。通常を明示した場合は app-server の serviceTier を null にする。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexSpeed {
    Normal,
    Priority,
    Ultrafast,
}

impl CodexSpeed {
    pub fn tier_id(self) -> Option<&'static str> {
        match self {
            Self::Normal => None,
            Self::Priority => Some("priority"),
            Self::Ultrafast => Some("ultrafast"),
        }
    }

    pub fn from_tier_id(id: &str) -> Option<Self> {
        match id {
            "priority" => Some(Self::Priority),
            "ultrafast" => Some(Self::Ultrafast),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "通常",
            Self::Priority => "高速",
            Self::Ultrafast => "超高速",
        }
    }
}

/// ターン単位の上書き。指定が無い項目はセッションの設定を使う。
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_mode: Option<bool>,
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<CodexSpeed>,
    /// Claude の ultracode。思考量とは別のオン・オフで、指定が無ければ今の状態を保つ。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ultracode: Option<bool>,
    pub permission_mode: Option<PermissionMode>,
    /// CLI の自動圧縮。`Some(false)` で止める。対応しないプロバイダーは無視する。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_id: Option<String>,
}

pub(crate) const SEND_ITEM_PREFIX: &str = "hisyocode-send:";

/// A prompt handed to a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SentPrompt {
    /// The text as sent, including any project instructions or handoff around it.
    pub text: String,
    pub images: Vec<std::path::PathBuf>,
    pub send_id: Option<String>,
}

/// The text the user wrote, without the instructions the app adds around it.
fn shown_prompt_text(text: &str) -> String {
    let text = crate::providers::provider_switch::strip_handoff_prompt(crate::agent_projects::strip_prompt(text));
    prompt::side_input(&text).to_owned()
}

impl SentPrompt {
    /// The text the user wrote.
    pub fn shown_text(&self) -> String {
        shown_prompt_text(&self.text)
    }

    /// The prompt as the transcript shows it. Replay associates images with the user item that follows them.
    fn user_events(&self, turn_id: &str, own_turn: &str) -> Vec<AgentEvent> {
        let mut events: Vec<_> = self.images.iter().map(|path| AgentEvent::Attachment { path: path.clone() }).collect();
        events.push(AgentEvent::Item {
            turn_id: turn_id.to_owned(),
            item_id: self.send_id.as_ref().map_or_else(
                || format!("{own_turn}-user"), |send_id| format!("{SEND_ITEM_PREFIX}{send_id}"),
            ),
            phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage,
            text: bound(&self.shown_text(), ITEM_TEXT_MAX_BYTES),
            exit_code: None,
            outcome: None,
        });
        events
    }

    /// A turn of its own that says the prompt was not delivered.
    fn failed_turn(&self, turn_id: &str, message: &str) -> Vec<AgentEvent> {
        let mut events = vec![AgentEvent::TurnStarted { turn_id: turn_id.to_owned() }];
        events.extend(self.user_events(turn_id, turn_id));
        events.push(AgentEvent::TurnCompleted {
            turn_id: turn_id.to_owned(), outcome: TurnOutcome::Failed { message: message.into() },
        });
        events
    }
}

/// `list` が返す状態。終了は実行状態ではない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionStatus {
    Idle,
    Running,
    WaitingApproval,
    Exited { code: Option<i32> },
}

impl SessionStatus {
    pub fn from_run(status: RunStatus) -> Self {
        match status {
            RunStatus::Idle => Self::Idle,
            RunStatus::Running => Self::Running,
            RunStatus::WaitingApproval => Self::WaitingApproval,
        }
    }

    pub fn is_exited(self) -> bool {
        matches!(self, Self::Exited { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemPhase {
    Started,
    Updated,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemKind {
    UserMessage,
    AgentMessage,
    Reasoning,
    Command,
    CommandIn { cwd: std::path::PathBuf },
    FileChange,
    FileRead,
    FileTool { action: FileToolAction, arguments: String },
    ToolCall,
    Hook {
        event: String,
        label: String,
        status: HookStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<std::path::PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    HookContext { event: String },
    Plan,
    Other { name: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileToolAction {
    Read,
    Edit,
    Write,
}

impl ItemKind {
    fn command(cwd: Option<&str>) -> Self {
        cwd.filter(|cwd| !cwd.is_empty()).map_or(Self::Command, |cwd| {
            Self::CommandIn { cwd: cwd.strip_prefix("file://").unwrap_or(cwd).into() }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookStatus {
    Running,
    Succeeded,
    Blocked,
    Failed,
    Stopped,
    Unknown,
}

impl crate::session::HookContext {
    pub(super) fn into_event(self, turn_id: &str, item_id: String) -> AgentEvent {
        AgentEvent::Item {
            turn_id: turn_id.to_owned(),
            item_id,
            phase: ItemPhase::Completed,
            kind: ItemKind::HookContext { event: self.event },
            text: self.text,
            exit_code: None,
            outcome: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaStream {
    Message,
    UserMessage,
    Reasoning,
    CommandOutput,
}

/// 項目の終わり方。無い（古い履歴）のは「まだ分からない」であり、成功とは限らない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemOutcome {
    Failed,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Interrupted,
    Failed { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApprovalKind {
    Command { command: String, cwd: String },
    FileChange { summary: String, paths: Vec<String> },
    Permissions { summary: String },
    UserInput {
        prompt: String,
        #[serde(default)]
        questions: Vec<InputQuestion>,
    },
    Other { summary: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<InputOption>,
    #[serde(default)]
    pub is_secret: bool,
    #[serde(default)]
    pub is_other: bool,
    /// 複数の選択肢を選べる質問。
    #[serde(default)]
    pub multi_select: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: String,
    pub turn_id: String,
    pub item_id: Option<String>,
    pub kind: ApprovalKind,
    pub detail: Option<String>,
    /// 提供元が示した理由。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 変更内容。`@@` の見出しと `+` `-` ` ` で始まる行。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Accept,
    AcceptForSession,
    Decline,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateWindow {
    pub label: String,
    pub used_percent: f32,
    pub window_minutes: Option<u32>,
    pub resets_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitSnapshot {
    pub windows: Vec<RateWindow>,
    pub plan: Option<String>,
}

/// そのプロバイダが一度も `RateLimits` を出していないときの値は `Unknown`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UsageState {
    Unknown,
    Known {
        snapshot: RateLimitSnapshot,
        at_ms: Timestamp,
    },
}

impl UsageState {
    /// Codex sessions may report the previous weekly window after an early reset.
    /// The same deadline can vary by a second between observations.
    pub fn older_codex_week_than(&self, current: &Self) -> bool {
        let (Self::Known { snapshot: next, .. }, Self::Known { snapshot: before, .. }) = (self, current) else {
            return false;
        };
        let weekly = |snapshot: &RateLimitSnapshot| snapshot.windows.iter()
            .find(|window| window.window_minutes == Some(10_080))
            .and_then(|window| window.resets_at_ms);
        matches!((weekly(next), weekly(before)), (Some(new), Some(old)) if old.saturating_sub(new) > 1000)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    GoalUpdated { goal: crate::session::ThreadGoal },
    GoalCleared,
    Started {
        native_session_id: String,
        model: String,
    },
    AvailableCommands {
        commands: Vec<SlashCommand>,
    },
    Status {
        status: RunStatus,
    },
    TurnStarted {
        turn_id: String,
    },
    TurnCompleted {
        turn_id: String,
        outcome: TurnOutcome,
    },
    TurnReverted {
        before_turn_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_session_id: Option<String>,
    },
    Item {
        turn_id: String,
        item_id: String,
        phase: ItemPhase,
        kind: ItemKind,
        text: String,
        /// コマンドなどの終了コード。古い履歴には無い。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// 拒否や失敗。古い履歴には無い。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<ItemOutcome>,
    },
    Subagent {
        id: String,
        title: Option<String>,
        status: crate::subagents::Status,
        summary: String,
        started: bool,
    },
    OutputPreviews {
        turn_id: String,
        item_id: String,
        previews: Vec<crate::session::conversation_preview::Preview>,
    },
    OutputImages {
        turn_id: String,
        item_id: String,
        images: Vec<crate::session::conversation_image::ConversationImage>,
        tool: bool,
    },
    Attachment {
        path: std::path::PathBuf,
    },
    Delta {
        turn_id: String,
        item_id: String,
        stream: DeltaStream,
        text: String,
    },
    ApprovalReview {
        turn_id: String,
        review: crate::session::ApprovalReview,
    },
    GuardianWarning {
        message: String,
    },
    Approval {
        request: ApprovalRequest,
    },
    ApprovalResolved {
        approval_id: String,
        /// こちらが決めたときだけ。古い履歴や先方からの通知には無い。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<ApprovalDecision>,
    },
    Usage {
        usage: TokenUsage,
    },
    ReportedUsage {
        records: Vec<crate::session::ReportedUsage>,
    },
    ContextWindow {
        #[serde(flatten)]
        context: crate::session::ContextWindow,
    },
    ContextCompacted {
        context: Option<crate::session::ContextWindow>,
    },
    AutoCompactionStarted {
        used_percent: f64,
        threshold_percent: u8,
    },
    AutoCompacted {
        pre_tokens: Option<u64>,
        post_tokens: Option<u64>,
    },
    /// 利用者が質問に答えた。質問文と答えの組。
    QuestionsAnswered { answers: Vec<QuestionAnswer> },
    CacheCompactionStarted,
    /// エージェント自身の圧縮の開始と終了。
    Compacting { active: bool },
    RateLimits {
        snapshot: RateLimitSnapshot,
    },
    Title {
        title: String,
    },
    Warning {
        message: String,
    },
    Error {
        message: String,
        fatal: bool,
    },
    Exited {
        code: Option<i32>,
    },
}

/// プロバイダ出力をイベントへ入れる前に通す。UTF-8 の文字境界で切り、印を足す。
pub fn bound(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let keep = max_bytes.saturating_sub(BOUND_MARKER.len());
    let mut end = keep.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + BOUND_MARKER.len());
    out.push_str(&text[..end]);
    out.push_str(BOUND_MARKER);
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub question: String,
    pub answer: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentError {
    Unsupported { op: String },
    NotFound { what: String },
    NotRunning,
    Io { message: String },
    Launch { message: String, detail: String },
    Protocol { message: String },
    SupervisorUnavailable { message: String },
    SupervisorOutcomeUnknown { message: String },
    Rejected { message: String },
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported { op } if op == "image" => f.write_str(IMAGE_UNSUPPORTED),
            Self::Unsupported { .. } => f.write_str("この操作に未対応"),
            Self::NotFound { what } => write!(f, "見つかりません（{what}）"),
            Self::NotRunning => f.write_str("エージェントが停止中"),
            Self::Io { message } => f.write_str(message),
            Self::Launch { message, detail } => write!(f, "{message}\n{detail}"),
            Self::Protocol { message } => write!(f, "通信エラー（{message}）"),
            Self::SupervisorOutcomeUnknown { message } => write!(f, "操作の結果を確認できませんでした（{message}）"),
            Self::SupervisorUnavailable { message } => write!(f, "Supervisor と通信できませんでした（{message}）"),
            Self::Rejected { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for AgentError {}

impl AgentError {
    pub fn is_wsl_launch_timeout(&self) -> bool {
        matches!(self, Self::Launch { detail, .. } if detail == "wsl.exe timed out"
            || detail.starts_with("wsl.exe timed out (") || location::wsl_service_timed_out(detail))
    }

    pub(crate) fn for_launch(self, provider: &ProviderId, params: &StartParams) -> Self {
        use location::Location;

        let detail = self.to_string();
        let raw = detail.to_lowercase();
        let place = match &params.location {
            Location::Native => "この PC".to_owned(),
            Location::Wsl { distro } => format!("WSL2 {distro}"),
        };
        let wsl = matches!(params.location, Location::Wsl { .. });
        let missing = raw.contains("os error 2)") || raw.contains("os error 3)")
            || raw.contains("no such file or directory");
        let cwd = params.cwd.display();
        let message = if wsl && raw.contains("wsl.exe timed out") {
            format!("WSL が応答しません（{place}）")
        } else if wsl && (raw.contains("wsl/service/") || raw.contains("wsl/launchinstance/")
            || raw.contains("wsl_e_") || raw.contains("hcs_e_")
            || raw.contains("wsl location needs a windows host") || raw.contains("os error 2)"))
        {
            format!("WSL が起動していません（{place}）")
        } else if raw.contains("os error 267)") || raw.contains("not a directory")
            || (missing && (raw.contains("chdir") || (!wsl && !params.cwd.is_dir())))
        {
            format!("フォルダが見つかりません: {cwd}（{place}）")
        } else if matches!(self, Self::NotFound { .. }) || missing || raw.contains("command not found")
            || raw.contains("not installed") || (wsl && raw.lines().any(|line| line.trim_end().ends_with(": not found")))
        {
            if let Location::Wsl { distro } = &params.location { location::invalidate_failed_wsl_paths(distro); }
            format!("プロバイダーが入っていません: {}（{place}）", provider.0)
        } else if matches!(self, Self::Io { .. } | Self::NotRunning | Self::Protocol { .. }) {
            format!("{} を起動できません: {cwd}（{place}）", provider.0)
        } else {
            return self;
        };
        Self::Launch { message, detail }
    }
}


impl StartParams {
    pub(super) fn project_instructions(&self) -> Option<&str> {
        self.project.as_ref()?.instructions.as_deref()
    }
}

/// 一つのプロバイダ実装。`start` は子の寿命を `Live` に渡す。
///
/// 子プロセスは `location::build_launch` が返す `LaunchSpec` だけから作る。
/// `probe` はホストの PATH を見て、無ければ Windows 上の WSL ディストロを見る。
pub trait Adapter: Send + Sync {
    fn native_instructions(&self) -> bool { false }
    fn id(&self) -> ProviderId;
    fn capabilities(&self) -> Capabilities;
    fn probe(&self) -> Availability;
    fn start(
        &self,
        params: StartParams,
        events: Sender<AgentEvent>,
    ) -> Result<Box<dyn Live>, AgentError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpConnection {
    Pending, Connected, Failed, NeedsAuth, Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerStatus {
    pub name: String,
    pub connection: Option<McpConnection>,
    pub error: Option<String>,
    pub server: Option<crate::mcp_selection::Server>,
}

/// 起動済みのセッション。`Sync` なのは、呼び出し元とポンプが同じハンドルを共有するため。
///
/// 子プロセスを持つ実装は `Drop` でそのプロセスを止める。`stop` 済みなら `Drop` は重ねて止めない。
pub trait Live: Send + Sync {
    /// Work accepted by the adapter that may not yet have reached the event pump.
    fn has_active_work(&self) -> bool { false }

    fn mcp_status(&self) -> Result<Vec<McpServerStatus>, AgentError> {
        Err(AgentError::Unsupported { op: "mcp status".into() })
    }
    fn reconnect_mcp(&self, _name: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "mcp reconnect".into() })
    }
    /// Returns the login URL to open in a browser, or `None` when no URL is needed.
    fn authenticate_mcp(&self, _name: &str) -> Result<Option<String>, AgentError> {
        Err(AgentError::Unsupported { op: "mcp authenticate".into() })
    }

    /// The owned child PID and, for a WSL launch, its Linux PID once available.
    fn process_ids(&self) -> Option<(u32, Option<u32>)> { None }
    fn native_session_id(&self) -> Option<String>;
    fn supports_images(&self) -> bool { false }
    /// The provider publishes prompt attachments together with the corresponding user item.
    fn publishes_prompt_attachments(&self) -> bool { false }
    /// ターンを始める。
    fn send(&self, text: &str) -> Result<(), AgentError>;
    /// 本文とローカル画像。未対応の画像は `Unsupported`。
    fn send_prompt(&self, parts: &[crate::agent::prompt::PromptPart]) -> Result<(), AgentError> {
        if parts.iter().any(|part| matches!(part, crate::agent::prompt::PromptPart::LocalImage { .. })) {
            return Err(AgentError::Unsupported { op: "image".into() });
        }
        let text = parts
            .iter()
            .filter_map(|part| match part {
                crate::agent::prompt::PromptPart::Text(text) => Some(text.as_str()),
                crate::agent::prompt::PromptPart::LocalImage { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("");
        self.send(&text)
    }
    fn send_prompt_with_options(
        &self,
        parts: &[PromptPart],
        options: &TurnOptions,
    ) -> Result<(), AgentError> {
        if options.model.is_some() || options.effort.is_some() || options.permission_mode.is_some() {
            return Err(AgentError::Unsupported { op: "turn options".into() });
        }
        self.send_prompt(parts)
    }
    fn retry_approval_review(&self, _review: &crate::session::ApprovalReview) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "retry approval review".into() })
    }
    fn set_goal(&self, _objective: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "goal".into() })
    }
    fn pause_goal(&self) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "pause goal".into() })
    }
    fn resume_goal(&self) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "resume goal".into() })
    }
    fn clear_goal(&self) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "clear goal".into() })
    }
    fn set_permission_mode(&self, _mode: &PermissionMode) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "permission mode".into() })
    }
    fn compact(&self) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "compact".into() })
    }
    fn revert(&self, _before_turn_id: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "revert".into() })
    }
    fn set_name(&self, _name: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "set_name".into() })
    }
    fn answer_input(
        &self,
        _approval_id: &str,
        _answers: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<(), AgentError> {
        Err(AgentError::Unsupported { op: "answer_input".into() })
    }
    fn steer(&self, text: &str) -> Result<(), AgentError>;
    fn steer_prompt(&self, parts: &[PromptPart]) -> Result<(), AgentError> {
        match parts {
            [PromptPart::Text(text)] => self.steer(text),
            _ => Err(AgentError::Unsupported { op: "steer".into() }),
        }
    }
    fn interrupt(&self) -> Result<(), AgentError>;
    fn interrupt_thread(&self, _thread: &ThreadId) -> Result<(), AgentError> {
        self.interrupt()
    }
    fn respond(&self, approval_id: &str, decision: ApprovalDecision) -> Result<(), AgentError>;
    /// 正常終了を試し、残っていれば止める。繰り返しても結果は同じ。
    fn stop(&self) -> Result<(), AgentError>;
    /// Stop, leaving the prompts the provider had not taken in for `take_undelivered`
    /// instead of recording them as failed.
    fn stop_keeping_undelivered(&self) -> Result<(), AgentError> { self.stop() }
    /// The prompts kept by `stop_keeping_undelivered`, once the event pump has finished.
    fn take_undelivered(&self) -> Vec<SentPrompt> { Vec::new() }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadEvent {
    pub thread_id: ThreadId,
    pub seq: u64,
    pub at_ms: Timestamp,
    pub event: AgentEvent,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_keeps_short_text_and_cuts_on_a_char_boundary() {
        assert_eq!(bound("あ", 3), "あ");
        let text = "あいうえおあいうえお";
        assert!(!text.is_char_boundary(4));
        let out = bound(text, BOUND_MARKER.len() + 4);
        assert_eq!(out, format!("あ{BOUND_MARKER}"));
        assert!(out.is_char_boundary(out.len()));
        assert!(!out.contains('い'));
    }

    #[test]
    fn agent_event_title_json_is_stable() {
        let ev = AgentEvent::Title {
            title: "Hi".to_string(),
        };
        let json = serde_json::to_string(&ev).unwrap();
        assert_eq!(json, r#"{"type":"title","title":"Hi"}"#);
        let back: AgentEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ev);
    }

    #[test]
    fn turn_options_send_id_round_trips_through_json() {
        let defaults = serde_json::to_value(TurnOptions::default()).unwrap();
        assert!(defaults.get("sendId").is_none());
        assert_eq!(serde_json::from_value::<TurnOptions>(defaults).unwrap().send_id, None);

        let options = TurnOptions {
            send_id: Some("send-123".into()),
            ..TurnOptions::default()
        };
        let json = serde_json::to_value(&options).unwrap();
        assert_eq!(json["sendId"], "send-123");
        assert_eq!(serde_json::from_value::<TurnOptions>(json).unwrap(), options);
    }
}
