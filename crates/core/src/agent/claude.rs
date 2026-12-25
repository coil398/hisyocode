//! Claude Code の stream-json アダプタ。
//!
//! 通信は stdio の NDJSON。承認は `control_request` / `control_response` で、
//! JSON-RPC ではない。子プロセスは `location::build_launch` 経由でのみ起動する。
//!
//! 認証は起動した `claude` 自身に任せる。他ツールの認証ファイルは読まない。
//! 利用上限はプロセス自身が出す `rate_limit_event`（`rate_limit_info`）だけから取る。
//! 一度も来なければ Supervisor 側は `UsageState::Unknown` のまま。
//!
//! このプロトコルは安定した公開 API ではない。形は Claude Code 2.1.280 の
//! `--help`、未認証の実起動、および Agent SDK の PermissionResult に合わせた。
//!
//! ## PermissionMode の対応
//!
//! | hisyocode      | CLI フラグ                | 備考 |
//! |------------|---------------------------|------|
//! | Supervised | （省略）                  | 起動後の init は `permissionMode: "default"`。`--help` の選択肢に `default` は無い |
//! | AutoEdits  | `--permission-mode acceptEdits` | |
//! | Auto       | `--permission-mode auto`  | |
//! | FullAccess | `--permission-mode bypassPermissions` | |
//!
//! 承認の受け口は `--permission-prompt-tool stdio`。
//!
//! ## 自動圧縮
//!
//! オフは `--settings '{"autoCompactEnabled":false}'` で起動し、実行中は
//! `apply_flag_settings` で切り替える。どちらも flag settings の層なので、
//! 利用者の `settings.json` や `~/.claude.json` は書き換えない。
//! オンに戻すときは `null` で層から消し、利用者の設定に任せる。
//! 起動時に渡した `--settings` は `null` では消えないので、その場合だけ `true` を送る
//! （Claude Code 2.1.331 の `get_settings` で確認）。
//!
//! ## steer
//!
//! `steer` は未対応のまま。作業中に送った文は CLI が預かり、実行中のターンへ取り込む。
//! フォアグラウンドで動いているツールがあれば `background_tasks` でバックグラウンドへ回し、
//! 待たずに取り込ませる（Claude Code 2.1.336 で確認）。
//!
//! ## 未検証（サインイン済みアカウントが要る）
//!
//! 実ターンの完了、実の `can_use_tool`、実の `rate_limit_event`、interrupt の
//! 実応答。箱では未認証の init / 合成 assistant / 認証失敗の result、および
//! 無効な `--resume` が init 無しの error result になることまでを確認した。

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::approval_diff;
use super::claude_commands::Report as CommandReport;
pub use super::claude_commands::{builtin_commands, discover as discover_commands};
use super::SlashCommand;

use super::location::{build_launch, CommandSpec, HostOs, Location};
use super::proc::{ChildProc, ProcLine};
use super::{
    bound, Adapter, AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest, InputOption, InputQuestion,
    Availability, Capabilities, DeltaStream, DETAIL_MAX_BYTES, HookStatus, ItemKind, ItemPhase,
    ITEM_TEXT_MAX_BYTES, Live, ProviderId, QuestionAnswer, RateLimitSnapshot, RateWindow, RunStatus, StartParams,
    TurnOutcome,
};
use crate::session::{ContextWindow, PermissionMode, ReportedUsage, TokenUsage};
use crate::usage::{
    claude_post_compact_tokens, claude_reported_usage, claude_threshold, context_window_max,
    merge_reported_usage, ClaudeCompactSettings,
};

const STOP_GRACE: Duration = Duration::from_secs(2);
static NEXT_TURN: AtomicU64 = AtomicU64::new(1);

pub struct ClaudeAdapter;

impl Default for ClaudeAdapter {
    fn default() -> Self {
        Self
    }
}

impl ClaudeAdapter {
    pub fn new() -> Self {
        Self
    }
}

impl Adapter for ClaudeAdapter {
    fn native_instructions(&self) -> bool { true }

    fn id(&self) -> ProviderId {
        ProviderId("claude".into())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume: true,
            fork: true,
            steer: false,
            interrupt: true,
            rollback: true,
            subagents: false,
            approvals: true,
            rate_limits: true,
            models: true,
            images: true,
            mid_turn_prompt: true,
            goal_pause: false,
        }
    }

    fn probe(&self) -> Availability {
        #[cfg(windows)]
        if let Some((path, prefix)) = crate::provider_login::native_cli("claude") {
            return match version_of_args(&path, &prefix) {
                Ok(version) => Availability::Ready { version },
                Err(reason) => Availability::Broken { reason },
            };
        }
        match find_in_path("claude") {
            Some(path) => match version_of(&path) {
                Ok(version) => Availability::Ready { version },
                Err(reason) => Availability::Broken { reason },
            },
            None => match super::location::find_program_in_wsl("claude") {
                Some(found) => Availability::Ready {
                    version: found.availability_version(),
                },
                None => Availability::Missing,
            },
        }
    }

    fn start(
        &self,
        params: StartParams,
        events: Sender<AgentEvent>,
    ) -> Result<Box<dyn Live>, AgentError> {
        start_claude(params, events, None, None)
    }
}

struct LiveState {
    account_label: String,
    account_is_default: bool,
    account_host: Option<PathBuf>,
    plan_name: Option<String>,
    plan_requested: bool,
    auth_failed: bool,
    native_id: Option<String>,
    pending: HashMap<String, PendingApproval>,
    control_replies: HashMap<String, ControlReply>,
    model_scoped_limits: Vec<RateWindow>,
    unknown: AtomicU64,
    stopped: bool,
    next_control: AtomicU64,
    started: bool,
    fatal_seen: bool,
    interrupt_requested: bool,
    slash_commands: Vec<SlashCommand>,
    command_report: Option<Arc<CommandReport>>,
    commands_reported: bool,
    command_location: Location,
    command_cwd: Option<PathBuf>,
    command_folders: Vec<String>,
    model_ledger: Option<HashMap<String, (u64, u64)>>,
    context: ClaudeContext,
    reported_usage: Vec<ReportedUsage>,
    turn: Option<SubmittedTurn>,
    queued_turns: VecDeque<SubmittedTurn>,
    stream_messages: HashMap<Option<String>, String>,
    task_ids: HashMap<String, String>,
    foreground_tools: Vec<(String, String)>,
    waiting_prompts: HashSet<String>,
    backgrounded_tools: HashSet<String>,
    agent_tools: HashMap<String, bool>,
    requested_model: Option<String>,
    resolved_model: Option<String>,
    effort: Option<String>,
    ultracode: bool,
    ultracode_applied: Option<bool>,
    auto_compact: AutoCompact,
    /// The last mode acknowledged by Claude, spelled as its wire value.
    permission: Option<&'static str>,
    permission_rejected: Option<&'static str>,
    base_permission: &'static str,
    plan_mode: bool,
    /// Set after putting the mode back once; cleared by the next submit or mode change.
    permission_restored: bool,
    /// Claude reported `command_lifecycle` for our prompts, so it says when each one is taken in.
    lifecycle: bool,
}

struct ControlReply {
    reply: Option<Sender<Result<Value, AgentError>>>,
    on_success: Option<ControlEffect>,
}

enum ControlEffect {
    SetPermission { wire: &'static str, base_permission: &'static str, planning: bool },
    RestorePermission { base: &'static str },
    SetModel { model: String },
    ApplyFlags { effort: Option<String>, ultracode: Option<bool>, compact: Option<bool> },
}

struct SubmittedTurn {
    id: String,
    text: String,
    send_id: Option<String>,
    images: Vec<PathBuf>,
    /// The `uuid` sent with the prompt. Claude echoes it in `command_lifecycle`.
    uuid: String,
}

impl SubmittedTurn {
    fn publish_user(&self, turn_id: &str, events: &Sender<AgentEvent>) {
        // Replay associates images immediately before a user item with that item.
        for path in &self.images {
            let _ = events.send(AgentEvent::Attachment { path: path.clone() });
        }
        let text = crate::provider_switch::strip_handoff_prompt(crate::agent_projects::strip_prompt(&self.text));
        let _ = events.send(AgentEvent::Item {
            turn_id: turn_id.to_owned(),
            item_id: self.send_id.as_ref().map_or_else(
                || format!("{}-user", self.id),
                |send_id| format!("{}{send_id}", super::SEND_ITEM_PREFIX),
            ),
            phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage,
            text: bound(super::prompt::side_input(&text), ITEM_TEXT_MAX_BYTES),
            exit_code: None,
            outcome: None,
        });
    }
}

impl LiveState {
    fn observe_permission(&mut self, reported: &str) {
        if self.permission != Some(reported) {
            self.permission = None;
        }
        if self.permission_rejected == Some(reported) {
            self.permission_rejected = None;
        }
    }

    fn observe_model(&mut self, reported: &str) {
        if self.resolved_model.as_deref().is_some_and(|previous| previous != reported) {
            self.requested_model = None;
            self.effort = None;
            self.ultracode_applied = None;
        }
        self.resolved_model = Some(reported.to_owned());
        self.context.model = reported.to_owned();
    }

    fn publish_turn(&self, events: &Sender<AgentEvent>) {
        if let Some(turn) = &self.turn {
            let _ = events.send(AgentEvent::TurnStarted { turn_id: turn.id.clone() });
            turn.publish_user(&turn.id, events);
        }
    }
}

#[derive(Default)]
struct ClaudeContext {
    settings: ClaudeCompactSettings,
    auto_compact_off: bool,
    model: String,
    reported_max: Option<u64>,
    /// 外側の None は未取得、Some(None) は Claude 側で無効。
    reported_threshold: Option<Option<u64>>,
    used: Option<u64>,
    message_id: Option<String>,
    stream_usage: Option<Value>,
}

impl ClaudeContext {
    fn publish(&mut self, used: u64, events: &Sender<AgentEvent>) {
        self.used = Some(used);
        let max = self.reported_max.or_else(|| context_window_max(&self.model));
        let threshold = if self.auto_compact_off {
            None
        } else {
            self.reported_threshold.unwrap_or_else(|| {
                self.settings.window(&self.model).and_then(|window| claude_threshold(window, max))
            })
        };
        let _ = events.send(AgentEvent::ContextWindow {
            context: ContextWindow { used, max, auto_compact_threshold: Some(threshold.unwrap_or(0)) },
        });
    }

    fn observe(&mut self, message: &Value, streaming: bool, events: &Sender<AgentEvent>) {
        let id = message.get("id").and_then(Value::as_str);
        if !streaming && id.is_some() && id == self.message_id.as_deref() {
            match &self.stream_usage {
                Some(usage) if claude_message_context(usage).is_none() => {}
                _ => return,
            }
        }
        self.message_id = id.map(str::to_owned);
        self.stream_usage = message.get("usage").cloned();
        if let Some(used) = self.stream_usage.as_ref().and_then(claude_message_context) {
            self.publish(used, events);
        }
    }
}

struct PendingApproval {
    request_id: String,
    input: Value,
    suggestions: Option<Value>,
    _tool_use_id: Option<String>,
    exit_plan: bool,
    /// `AskUserQuestion` の質問文（切り詰め前）。`InputQuestion.id` の番号で引く。
    questions: Option<Vec<String>>,
}

struct ClaudeLive {
    proc: Arc<ChildProc>,
    state: Arc<Mutex<LiveState>>,
    prompt_gate: Mutex<()>,
    events: Sender<AgentEvent>,
}

/// 自動圧縮の今の状態と、起動時に止めたか。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AutoCompact {
    applied: Option<bool>,
    launched_off: bool,
}

impl AutoCompact {
    fn launched(on: bool) -> Self {
        Self { applied: Some(on), launched_off: !on }
    }
}

/// 自動圧縮を切り替える `apply_flag_settings`。
fn auto_compact_setting(on: bool, launched_off: bool) -> Value {
    match (on, launched_off) {
        (false, _) => json!(false),
        (true, true) => json!(true),
        (true, false) => Value::Null,
    }
}

/// 自動圧縮を止める起動引数。既にある `--settings` には混ぜる（後の `--settings` が前を消すため）。
fn add_auto_compact_arg(args: &mut Vec<String>, on: bool) {
    if on {
        return;
    }
    let existing = args.windows(2).position(|pair| pair[0] == "--settings")
        .and_then(|index| {
            let value = serde_json::from_str::<Value>(&args[index + 1]).ok()?;
            value.is_object().then_some((index, value))
        });
    match existing {
        Some((index, mut settings)) => {
            settings["autoCompactEnabled"] = json!(false);
            args[index + 1] = settings.to_string();
        }
        None => args.extend(["--settings".into(), json!({"autoCompactEnabled": false}).to_string()]),
    }
}

impl ClaudeLive {
    fn submit(&self, message: Value, text: &str, send_id: Option<String>, images: Vec<PathBuf>) -> Result<(), AgentError> {
        let mut state = lock(&self.state);
        if state.stopped {
            return Err(AgentError::NotRunning);
        }
        // Claude reports `command_lifecycle` for prompts with a uuid: when a prompt sent during a
        // turn is taken into that turn, and when it waits for the next one.
        let uuid = send_id.as_deref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .unwrap_or_else(uuid::Uuid::new_v4)
            .to_string();
        let mut message = message;
        message["uuid"] = json!(uuid);
        // UserPromptSubmit can arrive before the session init or the first model output.
        write_json(&self.proc, &message)?;
        state.permission_restored = false;
        let sequence = NEXT_TURN.fetch_add(1, Ordering::Relaxed);
        let turn = SubmittedTurn {
            id: format!("claude-{}-{sequence}", crate::agent::supervisor::now_ms()),
            text: text.into(),
            send_id,
            images,
            uuid,
        };
        if state.turn.is_some() {
            state.waiting_prompts.insert(turn.uuid.clone());
            state.queued_turns.push_back(turn);
            let foreground = std::mem::take(&mut state.foreground_tools);
            for (_, tool_use_id) in foreground {
                write_background_tasks(&self.proc, &mut state, &tool_use_id);
            }
            return Ok(());
        }
        state.turn = Some(turn);
        if state.started {
            state.publish_turn(&self.events);
        }
        let _ = self.events.send(AgentEvent::Status { status: RunStatus::Running });
        Ok(())
    }

    fn apply_control(&self, request: Value, on_success: Option<ControlEffect>) -> Result<(), AgentError> {
        self.request_control(request, Duration::from_secs(3), on_success).map(|_| ())
    }

    fn request_control(
        &self, request: Value, timeout: Duration, on_success: Option<ControlEffect>,
    ) -> Result<Value, AgentError> {
        let id = next_control_id(&self.state);
        let (reply, result) = mpsc::channel();
        lock(&self.state).control_replies.insert(id.clone(), ControlReply { reply: Some(reply), on_success });
        let command = json!({"type": "control_request", "request_id": id, "request": request});
        let result = write_json(&self.proc, &command).and_then(|()| {
            result.recv_timeout(timeout).map_err(|error| AgentError::Io {
                message: format!("Claude の制御リクエストに応答がありません ({error})"),
            })?
        });
        lock(&self.state).control_replies.remove(&id);
        result
    }

    fn apply_permission(&self, base: Option<&PermissionMode>, plan: Option<bool>) -> Result<(), AgentError> {
        let (base_permission, planning, wire, restored) = {
            let mut state = lock(&self.state);
            if base.is_some() || plan.is_some() {
                state.permission_rejected = None;
            }
            let base_permission = base.map_or(state.base_permission, permission_wire);
            let planning = plan.unwrap_or(state.plan_mode);
            let wire = if planning { "plan" } else { base_permission };
            if state.permission == Some(wire) {
                state.base_permission = base_permission;
                state.plan_mode = planning;
                return Ok(());
            }
            // Do not queue a status-driven restore of the old mode while this change is in flight.
            (base_permission, planning, wire, std::mem::replace(&mut state.permission_restored, true))
        };
        let effect = ControlEffect::SetPermission { wire, base_permission, planning };
        if let Err(error) = self.apply_control(json!({"subtype": "set_permission_mode", "mode": wire}), Some(effect)) {
            let mut state = lock(&self.state);
            if !matches!(error, AgentError::Rejected { .. }) {
                state.base_permission = base_permission;
                state.plan_mode = planning;
                state.permission = None;
            }
            state.permission_restored = restored;
            return Err(error);
        }
        Ok(())
    }

    fn resync_permission(&self) -> Result<(), AgentError> {
        let desired = {
            let state = lock(&self.state);
            let desired = if state.plan_mode { "plan" } else { state.base_permission };
            if state.permission == Some(desired) || state.permission_rejected == Some(desired) {
                return Ok(());
            }
            desired
        };
        match self.apply_permission(None, None) {
            Err(AgentError::Rejected { message }) => {
                crate::dlog::err("claude.permission.resync", &message);
                lock(&self.state).permission_rejected = Some(desired);
                Ok(())
            }
            result => result,
        }
    }

    fn apply_turn_flags(&self, options: &super::TurnOptions) -> Result<(), AgentError> {
        let (effort, ultracode, thinking_changed, mut compact) = {
            let state = lock(&self.state);
            let ultracode = options.ultracode.unwrap_or(state.ultracode);
            let ultracode_changed = state.ultracode_applied != Some(ultracode);
            let effort = options.effort.as_ref().filter(|effort| Some(*effort) != state.effort.as_ref());
            let thinking_changed = effort.is_some() || ultracode_changed;
            let compact = options.auto_compact.filter(|&on| state.auto_compact.applied != Some(on))
                .map(|on| (on, auto_compact_setting(on, state.auto_compact.launched_off)));
            (effort, ultracode, thinking_changed, compact)
        };
        if !thinking_changed && compact.is_none() {
            return Ok(());
        }
        let mut settings = json!({});
        if thinking_changed {
            // effortLevel を設定すると ultracode も上書きされる。
            settings["ultracode"] = json!(ultracode);
            if let Some(effort) = effort {
                settings["effortLevel"] = json!(effort);
            }
        }
        if let Some((_, value)) = &compact {
            settings["autoCompactEnabled"] = value.clone();
        }
        let effect = |compact| ControlEffect::ApplyFlags {
            effort: effort.cloned(),
            ultracode: thinking_changed.then_some(ultracode),
            compact,
        };
        let result = self.apply_control(
            json!({"subtype": "apply_flag_settings", "settings": settings}),
            Some(effect(compact.as_ref().map(|(on, _)| *on))),
        );
        let result = match result {
            Err(error @ AgentError::Rejected { .. }) if thinking_changed && compact.is_some() => {
                // A CLI that rejects the combined update can still accept the thinking flags.
                crate::dlog::err("claude.auto_compact.combine", &error.to_string());
                compact = None;
                settings.as_object_mut().unwrap().remove("autoCompactEnabled");
                self.apply_control(
                    json!({"subtype": "apply_flag_settings", "settings": settings}),
                    Some(effect(None)),
                )
            }
            result => result,
        };
        if let Err(error) = result {
            if !matches!(error, AgentError::Rejected { .. }) {
                let mut state = lock(&self.state);
                if thinking_changed {
                    state.effort = None;
                    state.ultracode_applied = None;
                }
                if compact.is_some() {
                    state.auto_compact.applied = None;
                }
            }
            if thinking_changed {
                return Err(error);
            }
            crate::dlog::err("claude.auto_compact", &error.to_string());
        }
        Ok(())
    }

    fn has_slash(&self, name: &str) -> bool {
        lock(&self.state)
            .slash_commands
            .iter()
            .any(|item| item.name == name)
    }

    fn resolved(&self, approval_id: &str, decision: ApprovalDecision) {
        let _ = self.events.send(AgentEvent::ApprovalResolved {
            approval_id: approval_id.to_string(),
            decision: Some(decision),
        });
        if lock(&self.state).pending.is_empty() {
            let _ = self.events.send(AgentEvent::Status {
                status: RunStatus::Running,
            });
        }
    }
}

fn parse_mcp_status(value: &Value) -> Result<Vec<super::McpServerStatus>, AgentError> {
    use crate::mcp_selection::{Server, Source, HISYOCODE_SERVER};
    use super::{McpConnection, McpServerStatus};

    let rows = value["mcpServers"].as_array().ok_or_else(|| AgentError::Protocol {
        message: "Claude の MCP 一覧を読み取れませんでした".into(),
    })?;
    Ok(rows.iter().filter_map(|row| {
        let name = row["name"].as_str()?;
        let connection = match row["status"].as_str() {
            Some("pending") => Some(McpConnection::Pending),
            Some("connected") => Some(McpConnection::Connected),
            Some("failed") => Some(McpConnection::Failed),
            Some("needs-auth") => Some(McpConnection::NeedsAuth),
            Some("disabled") => Some(McpConnection::Disabled),
            _ => None,
        };
        let scope = row["scope"].as_str().or_else(|| row["config"]["scope"].as_str());
        let source = if name == HISYOCODE_SERVER {
            Some(Source::Hisyocode)
        } else if name.starts_with("claude.ai ") {
            Some(Source::ClaudeAi)
        } else if name.starts_with("plugin:") {
            Some(Source::Plugin)
        } else {
            match scope.or_else(|| row["source"].as_str()) {
                Some("user") => Some(Source::User),
                Some("project" | "local") => Some(Source::Project),
                Some("plugin") => Some(Source::Plugin),
                Some("claude.ai") => Some(Source::ClaudeAi),
                _ => None,
            }
        };
        Some(McpServerStatus {
            name: name.into(), connection,
            server: source.map(|source| Server { source, name: name.into() }),
            error: row["error"].as_str().map(|error| bound(error, DETAIL_MAX_BYTES)),
        })
    }).collect())
}

impl Live for ClaudeLive {
    fn has_active_work(&self) -> bool {
        let state = lock(&self.state);
        state.turn.is_some() || !state.queued_turns.is_empty() || !state.pending.is_empty()
    }

    fn mcp_status(&self) -> Result<Vec<super::McpServerStatus>, AgentError> {
        parse_mcp_status(&self.request_control(json!({"subtype": "mcp_status"}), Duration::from_secs(10), None)?)
    }

    fn reconnect_mcp(&self, name: &str) -> Result<(), AgentError> {
        self.request_control(json!({"subtype": "mcp_reconnect", "serverName": name}), Duration::from_secs(60), None).map(|_| ())
    }

    fn authenticate_mcp(&self, name: &str) -> Result<Option<String>, AgentError> {
        let response = self.request_control(
            json!({"subtype": "mcp_authenticate", "serverName": name}),
            Duration::from_secs(60), None,
        )?;
        Ok(response["authUrl"].as_str().map(str::to_owned))
    }

    fn process_ids(&self) -> Option<(u32, Option<u32>)> {
        Some(self.proc.process_ids())
    }

    fn native_session_id(&self) -> Option<String> {
        lock(&self.state).native_id.clone()
    }

    fn supports_images(&self) -> bool { true }

    fn publishes_prompt_attachments(&self) -> bool { true }

    fn send(&self, text: &str) -> Result<(), AgentError> {
        let _guard = lock(&self.prompt_gate);
        self.resync_permission()?;
        self.submit(user_message(text), text, None, Vec::new())
    }

    fn send_prompt(&self, parts: &[super::PromptPart]) -> Result<(), AgentError> {
        self.send_prompt_with_options(parts, &super::TurnOptions::default())
    }

    fn set_permission_mode(&self, mode: &PermissionMode) -> Result<(), AgentError> {
        let _guard = lock(&self.prompt_gate);
        {
            let mut state = lock(&self.state);
            if state.plan_mode {
                state.base_permission = permission_wire(mode);
                state.permission_rejected = None;
                return Ok(());
            }
        }
        self.apply_permission(Some(mode), None)
    }

    fn send_prompt_with_options(&self, parts: &[super::PromptPart], options: &super::TurnOptions) -> Result<(), AgentError> {
        let (message, text) = user_prompt(parts)?;
        let _guard = lock(&self.prompt_gate);
        if options.permission_mode.is_some() || options.plan_mode.is_some() {
            self.apply_permission(options.permission_mode.as_ref(), options.plan_mode)?;
        } else {
            self.resync_permission()?;
        }
        if let Some(model) = &options.model {
            let changed = {
                let state = lock(&self.state);
                state.requested_model.as_ref() != Some(model) && state.resolved_model.as_ref() != Some(model)
            };
            if changed {
                let effect = ControlEffect::SetModel { model: model.clone() };
                if let Err(error) = self.apply_control(json!({"subtype": "set_model", "model": model}), Some(effect)) {
                    if !matches!(error, AgentError::Rejected { .. }) {
                        let mut state = lock(&self.state);
                        state.requested_model = None;
                        state.resolved_model = None;
                        state.effort = None;
                        state.ultracode_applied = None;
                    }
                    return Err(error);
                }
            }
        }
        self.apply_turn_flags(options)?;
        let images = parts.iter().filter_map(|part| match part {
            super::PromptPart::LocalImage { path } => Some(path.clone()),
            _ => None,
        }).collect();
        self.submit(message, &text, options.send_id.clone(), images)
    }

    fn set_goal(&self, objective: &str) -> Result<(), AgentError> {
        if !self.has_slash("goal") {
            return Err(AgentError::Unsupported { op: "goal".into() });
        }
        let objective = objective.trim();
        if objective.is_empty() {
            return Err(AgentError::Rejected {
                message: "目標を入力してください".into(),
            });
        }
        self.send(&format!("/goal {objective}"))
    }

    fn compact(&self) -> Result<(), AgentError> {
        if !self.has_slash("compact") {
            return Err(AgentError::Unsupported { op: "compact".into() });
        }
        self.send("/compact")
    }

    fn steer(&self, _text: &str) -> Result<(), AgentError> {
        Err(AgentError::Unsupported {
            op: "steer".into(),
        })
    }

    fn interrupt(&self) -> Result<(), AgentError> {
        let id = next_control_id(&self.state);
        {
            if lock(&self.state).stopped {
                return Err(AgentError::NotRunning);
            }
        }
        let mut state = lock(&self.state);
        // With lifecycle reports, prompts waiting behind this turn stay queued and run next
        // (interrupt, then send). Without them we cannot tell what Claude kept, so cancel them.
        let keep_queued = state.lifecycle;
        write_json(&self.proc, &interrupt_request(&id, !keep_queued))?;
        if !keep_queued {
            state.waiting_prompts.clear();
            finish_queued_turns(&mut state, &self.events, "Claude を中断したため、このメッセージは取り消しました。");
        }
        state.interrupt_requested = true;
        Ok(())
    }

    fn respond(&self, approval_id: &str, decision: ApprovalDecision) -> Result<(), AgentError> {
        let pending = {
            let mut state = lock(&self.state);
            state
                .pending
                .remove(approval_id)
                .ok_or_else(|| AgentError::NotFound {
                    what: approval_id.to_string(),
                })?
        };
        if pending.exit_plan && matches!(decision, ApprovalDecision::Accept | ApprovalDecision::AcceptForSession) {
            let _guard = lock(&self.prompt_gate);
            let (base, already_restored) = {
                let mut state = lock(&self.state);
                // Suppress status-driven permission changes until the explicit restore completes.
                (state.base_permission, std::mem::replace(&mut state.permission_restored, true))
            };
            if let Err(error) = write_json(&self.proc, &control_response(&pending, decision)) {
                let mut state = lock(&self.state);
                state.permission_restored = already_restored;
                state.pending.insert(approval_id.to_owned(), pending);
                return Err(error);
            }
            lock(&self.state).plan_mode = false;
            self.resolved(approval_id, decision);
            let effect = ControlEffect::RestorePermission { base };
            if let Err(error) = self.apply_control(json!({"subtype": "set_permission_mode", "mode": base}), Some(effect)) {
                let mut state = lock(&self.state);
                state.permission_restored = true;
                if !matches!(error, AgentError::Rejected { .. }) {
                    state.permission = None;
                }
                drop(state);
                crate::dlog::err("claude.exit_plan.permission", &error.to_string());
            }
            return Ok(());
        }
        write_json(&self.proc, &control_response(&pending, decision))?;
        self.resolved(approval_id, decision);
        Ok(())
    }

    fn answer_input(
        &self,
        approval_id: &str,
        answers: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<(), AgentError> {
        let pending = {
            let mut state = lock(&self.state);
            let pending = state
                .pending
                .remove(approval_id)
                .ok_or_else(|| AgentError::NotFound {
                    what: approval_id.to_string(),
                })?;
            if pending.questions.is_none() {
                state.pending.insert(approval_id.to_string(), pending);
                return Err(AgentError::Rejected {
                    message: "not a user input request".into(),
                });
            }
            pending
        };
        write_json(&self.proc, &answers_response(&pending, answers))?;
        let answers = question_answers(&pending, answers).into_iter().map(|(question, answer)| QuestionAnswer {
            question: bound(&question, ITEM_TEXT_MAX_BYTES),
            answer: bound(&answer, ITEM_TEXT_MAX_BYTES),
        }).collect::<Vec<_>>();
        if !answers.is_empty() {
            let _ = self.events.send(AgentEvent::QuestionsAnswered { answers });
        }
        self.resolved(approval_id, ApprovalDecision::Accept);
        Ok(())
    }

    fn stop(&self) -> Result<(), AgentError> {
        {
            let mut state = lock(&self.state);
            if state.stopped {
                return Ok(());
            }
            state.stopped = true;
        }
        self.proc.stop(STOP_GRACE)
    }
}

impl Drop for ClaudeLive {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

// Named profiles authenticate through their own Claude CLI login. Inherited
// credentials, alternate API endpoints and credential-store overrides belong
// to the launching environment and must not select the account.
pub(crate) const PROFILE_ENV_REMOVE: &[&str] = &[
    "CLAUDE_SECURESTORAGE_CONFIG_DIR", "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_OAUTH_SCOPES", "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL",
    "ANTHROPIC_PROFILE", "ANTHROPIC_FEDERATION_RULE_ID", "ANTHROPIC_ORGANIZATION_ID",
    "ANTHROPIC_IDENTITY_TOKEN", "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY", "CLAUDE_CODE_REMOTE", "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
];

pub(super) fn start_claude(
    params: StartParams,
    events: Sender<AgentEvent>,
    branch_title: Option<&str>,
    resume_at: Option<&str>,
) -> Result<Box<dyn Live>, AgentError> {
    let home = crate::sys::home_dir();
    let profile = crate::account_profiles::selected(&home, &params.location, "claude", params.account_profile.as_deref())?;
    let endpoint = crate::mcp_selection::agent_endpoint(&params);
    let mut mcp = crate::mcp_selection::claude_launch(
        &home, &params.location, &params.cwd, profile.as_ref().map(|profile| profile.host.as_path()),
        endpoint.as_ref(),
    )?;
    let auto_compact = crate::ui_prefs::load(&home).claude_auto_compact;
    add_auto_compact_arg(&mut mcp.args, auto_compact);
    let spec = launch_spec(&params, resume_at, &mcp, profile.as_ref(), HostOs::current())?;
    if let Some(profile) = &profile {
        use crate::provider_status::{cached_account_status, AuthState};
        // 状態確認がタイムアウトしただけ (Unknown) なら起動を止めない。
        if cached_account_status("claude", &params.location, profile) == AuthState::Unauthenticated {
            let name = params.account_profile.as_deref().expect("選択中のアカウント名");
            return Err(AgentError::Rejected {
                message: format!("Claude のアカウント「{name}」にログインしていません。設定の「アカウント」で「{name}」にログインしてから、もう一度送ってください。"),
            });
        }
    }
    let title = branch_title.or_else(|| params.fork_from_native_id.as_ref().map(|_| "分岐"));
    let proc = ChildProc::spawn_for(&spec, "claude", &params)?;
    start_live(proc, params, events, title, mcp.config, auto_compact, profile.map(|profile| profile.host))
}

pub(crate) struct NativeTurn {
    pub prompt: String,
    pub at_ms: Option<crate::session::Timestamp>,
    previous_assistant: Option<String>,
}

pub(crate) fn native_turns(
    home: &std::path::Path,
    location: &Location,
    cwd: &std::path::Path,
    native_id: &str,
    profile: Option<&str>,
) -> Result<Vec<NativeTurn>, String> {
    use std::io::BufReader;

    let path = native_transcript(home, location, Some(cwd), native_id, profile)?;
    let file = std::fs::File::open(path).map_err(|err| format!("Claude の会話を読めない ({err})"))?;
    read_native_turns(BufReader::new(file))
}

pub(crate) fn native_transcript(
    home: &std::path::Path,
    location: &Location,
    cwd: Option<&std::path::Path>,
    native_id: &str,
    profile: Option<&str>,
) -> Result<PathBuf, String> {
    if native_id.len() != 36 || !native_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err("Claude の会話 ID を確認できません".into());
    }
    let projects = match crate::account_profiles::selected(home, location, "claude", profile).map_err(|err| err.to_string())? {
        Some(profile) => profile.host.join("projects"),
        None => crate::provider_paths::ProviderPaths::resolve(home, location)
            .map_err(|err| err.to_string())?.claude().join("projects"),
    };
    let normalized = cwd.map(|cwd| {
        super::location::location_cwd(&cwd.to_string_lossy(), location, HostOs::current())
            .map_err(|err| err.to_string())
    }).transpose()?;
    transcript_path(&projects, normalized.as_deref(), native_id)
        .ok_or_else(|| "Claude の会話ファイルが見つかりません".to_owned())
}

/// Claude はストリームに思考量を出さず、会話ファイルの返信ごとに記録する。
/// 既定のまま起動した会話でも、実際に使われた思考量はここから分かる。
pub(crate) fn native_effort(
    home: &std::path::Path,
    location: &Location,
    cwd: &std::path::Path,
    native_id: &str,
    profile: Option<&str>,
) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(native_transcript(home, location, Some(cwd), native_id, profile).ok()?).ok()?;
    let len = file.metadata().ok()?.len();
    let mut tail = Vec::new();
    // 返信の行は数十 KB に収まる。末尾だけ読み、最後の返信から取る。
    let mut window = 256 * 1024;
    loop {
        let start = len.saturating_sub(window);
        file.seek(SeekFrom::Start(start)).ok()?;
        tail.clear();
        file.by_ref().take(window).read_to_end(&mut tail).ok()?;
        if let Some(effort) = last_effort(&tail, start > 0) {
            return Some(effort);
        }
        if start == 0 || window >= 8 * 1024 * 1024 {
            return None;
        }
        window *= 4;
    }
}

fn last_effort(bytes: &[u8], partial_head: bool) -> Option<String> {
    // 途中から読んだときは、先頭の欠けた行を捨てる。
    let bytes = if partial_head {
        bytes.iter().position(|&b| b == b'\n').map_or(&[][..], |at| &bytes[at + 1..])
    } else {
        bytes
    };
    for line in bytes.split(|&b| b == b'\n').rev() {
        if !line.windows(6).any(|w| w == b"ffort\"") {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(line) else { continue };
        if record["type"] != "assistant" || record["isSidechain"] == true {
            continue;
        }
        let effort = ["perTurnEffort", "effort"].iter()
            .find_map(|key| record[key].as_str().map(str::trim).filter(|value| !value.is_empty()));
        if let Some(effort) = effort {
            return Some(effort.to_ascii_lowercase());
        }
    }
    None
}

pub fn encode_project_dir(cwd: &str) -> String {
    cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

pub fn transcript_path(projects: &std::path::Path, cwd: Option<&str>, id: &str) -> Option<PathBuf> {
    uuid::Uuid::parse_str(id).ok()?;
    let filename = format!("{id}.jsonl");
    if let Some(cwd) = cwd {
        let project = encode_project_dir(cwd);
        let path = projects.join(project).join(&filename);
        if path.is_file() {
            return Some(path);
        }
    }
    std::fs::read_dir(projects).ok()?.filter_map(Result::ok)
        .map(|entry| entry.path().join(&filename))
        .find(|path| path.is_file())
}

fn read_native_turns(reader: impl std::io::BufRead) -> Result<Vec<NativeTurn>, String> {
    let mut turns = Vec::new();
    let mut assistant = None;
    for line in reader.lines() {
        let line = line.map_err(|err| err.to_string())?;
        let Ok(record) = serde_json::from_str::<Value>(&line) else { continue };
        if record["isSidechain"] == true || record["isMeta"] == true {
            continue;
        }
        match record["type"].as_str() {
            Some("assistant") if !turns.is_empty() && record["message"]["model"] != "<synthetic>" => {
                assistant = record["uuid"].as_str().map(str::to_owned);
            }
            Some("user") => {
                let content = &record["message"]["content"];
                let prompt = content.as_str().map(str::to_owned).unwrap_or_else(|| {
                    content.as_array().into_iter().flatten()
                        .filter(|block| block["type"] == "text")
                        .filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n")
                });
                if record.get("toolUseResult").is_some() || record["isCompactSummary"] == true
                    || prompt.trim().is_empty() || prompt.trim_start().starts_with("<local-command")
                    || prompt.trim_start().starts_with("<command-name>")
                {
                    continue;
                }
                let at_ms = record["timestamp"].as_str().and_then(crate::scan::datetime_ms);
                turns.push(NativeTurn { prompt, at_ms, previous_assistant: assistant.take() });
            }
            _ => {}
        }
    }
    Ok(turns)
}

pub(super) fn rewind_claude(
    mut params: StartParams,
    native_id: &str,
    title: &str,
    events: Sender<AgentEvent>,
) -> Result<(Box<dyn Live>, bool), AgentError> {
    let reject = |message: String| AgentError::Rejected { message };
    let turns = native_turns(&crate::sys::home_dir(), &params.location, &params.cwd, native_id, params.account_profile.as_deref())
        .map_err(reject)?;
    let last = turns.last().ok_or_else(|| reject("Claude に巻き戻すターンがありません".into()))?;
    let resume_at = if turns.len() > 1 {
        Some(last.previous_assistant.as_deref()
            .ok_or_else(|| reject("Claude の巻き戻し位置が見つかりません".into()))?)
    } else {
        None
    };
    params.initial_prompt = None;
    params.resume_native_id = None;
    params.fork_from_native_id = resume_at.map(|_| native_id.to_owned());
    let live = start_claude(params, events, Some(title), resume_at)?;
    Ok((live, resume_at.is_none()))
}

fn materialize_branch(
    proc: &ChildProc,
    incoming: &Receiver<ProcLine>,
    title: &str,
    state: &Arc<Mutex<LiveState>>,
    events: &Sender<AgentEvent>,
) -> Result<Value, AgentError> {
    // Claude writes the fork on the first input. /rename is local and invokes no model.
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    write_json(proc, &user_message(&format!("/rename {title}")))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut init = None;
    while let Ok(record) = incoming.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
        match record {
            ProcLine::Line(line) => {
                let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
                match value["type"].as_str() {
                    Some("system") if value["subtype"] == "init" => init = Some(value),
                    Some("system") if matches!(value["subtype"].as_str(),
                        Some("hook_started" | "hook_progress" | "hook_response")) => {
                        handle_system(&value, state, events);
                    }
                    Some("result") if value["is_error"] == true => {
                        return Err(AgentError::Rejected { message: result_message(&value) });
                    }
                    Some("result") => {
                        return init.ok_or_else(|| AgentError::Protocol {
                            message: "Claude が分岐先の会話 ID を返さなかった".into(),
                        });
                    }
                    _ => {}
                }
            }
            ProcLine::Closed { .. } => break,
            ProcLine::Oversize { .. } => {}
        }
    }
    let detail = proc.stderr_tail();
    Err(AgentError::Io {
        message: if detail.is_empty() { "Claude の会話を保存できませんでした".into() } else { detail },
    })
}

fn start_live(
    proc: ChildProc,
    params: StartParams,
    events: Sender<AgentEvent>,
    branch_title: Option<&str>,
    mcp_config: Option<tempfile::TempPath>,
    auto_compact: bool,
    account_host: Option<PathBuf>,
) -> Result<Box<dyn Live>, AgentError> {
    let context = ClaudeContext {
        settings: ClaudeCompactSettings::load(Some(&params.cwd)),
        auto_compact_off: !auto_compact,
        model: params.model.clone().unwrap_or_default(),
        ..ClaudeContext::default()
    };
    let proc = Arc::new(proc);
    let incoming = match proc.take_lines() {
        Some(rx) => rx,
        None => {
            let _ = proc.stop(Duration::ZERO);
            return Err(AgentError::Io {
                message: "stdout receiver missing".into(),
            });
        }
    };
    let state = Arc::new(Mutex::new(LiveState {
        account_label: params.account_profile.clone().unwrap_or_else(|| "既定のアカウント".into()),
        account_is_default: params.account_profile.is_none(),
        account_host,
        plan_name: None,
        plan_requested: false,
        auth_failed: false,
        native_id: None,
        pending: HashMap::new(),
        control_replies: HashMap::new(),
        model_scoped_limits: Vec::new(),
        unknown: AtomicU64::new(0),
        stopped: false,
        next_control: AtomicU64::new(1),
        started: false,
        fatal_seen: false,
        interrupt_requested: false,
        // On resume, init (and its command list) arrives only after the first input.
        slash_commands: params.resume_native_id.is_some().then(|| SlashCommand {
            name: "compact".into(), description: String::new(),
        }).into_iter().collect(),
        command_report: None,
        commands_reported: false,
        command_location: params.location.clone(),
        command_cwd: Some(params.cwd.clone()),
        command_folders: params.additional_folders.clone(),
        model_ledger: None,
        context,
        reported_usage: Vec::new(),
        turn: None,
        queued_turns: VecDeque::new(),
        stream_messages: HashMap::new(),
        task_ids: HashMap::new(),
        foreground_tools: Vec::new(),
        waiting_prompts: HashSet::new(),
        backgrounded_tools: HashSet::new(),
        agent_tools: HashMap::new(),
        requested_model: params.model.clone(),
        resolved_model: None,
        effort: params.effort.clone(),
        ultracode: false,
        ultracode_applied: Some(false),
        auto_compact: AutoCompact::launched(auto_compact),
        permission: Some(permission_wire(&params.permission_mode)),
        permission_rejected: None,
        base_permission: permission_wire(&params.permission_mode),
        plan_mode: false,
        permission_restored: false,
        lifecycle: false,
    }));
    if let Some(title) = branch_title {
        match materialize_branch(&proc, &incoming, title, &state, &events) {
            Ok(init) => {
                track_session(&proc, &init)?;
                handle_system(&init, &state, &events);
            }
            Err(error) => {
                let _ = proc.stop(STOP_GRACE);
                return Err(error);
            }
        }
    }
    let pump_proc = Arc::clone(&proc);
    let pump_state = Arc::clone(&state);
    let pump_events = events.clone();
    let _ = thread::Builder::new()
        .name("claude-pump".into())
        .spawn(move || {
            // 一覧に残る間ではなく、プロセスが動いている間だけ置く。
            let _mcp_config = mcp_config;
            pump(incoming, pump_proc, pump_state, pump_events)
        });

    let live = ClaudeLive {
        proc, state, prompt_gate: Mutex::new(()), events,
    };
    if let Some(prompt) = params.initial_prompt.as_deref() {
        if let Err(err) = live.send(prompt) {
            let _ = live.stop();
            return Err(err);
        }
    }
    Ok(Box::new(live))
}
fn launch_spec(
    params: &StartParams,
    resume_at: Option<&str>,
    mcp: &crate::mcp_selection::ClaudeLaunch,
    profile: Option<&crate::account_profiles::ProfilePaths>,
    host: HostOs,
) -> Result<super::location::LaunchSpec, AgentError> {
    if let (Some(resume), Some(fork)) = (&params.resume_native_id, &params.fork_from_native_id) {
        if resume != fork {
            return Err(AgentError::Protocol {
                message: "resume and fork ids differ".into(),
            });
        }
    }
    let mut args = branch_args(params, resume_at);
    args.extend(mcp.args.iter().cloned());
    if matches!(params.location, Location::Wsl { .. }) {
        let mut idx = 0;
        while idx + 1 < args.len() {
            if args[idx] == "--add-dir" {
                args[idx + 1] = super::location::location_cwd(
                    &args[idx + 1],
                    &params.location,
                    host,
                )
                .unwrap_or_else(|_| args[idx + 1].clone());
                idx += 2;
                continue;
            }
            idx += 1;
        }
    }
    let cwd = super::location::location_cwd(&params.cwd.to_string_lossy(), &params.location, host)
        .map_err(|err| AgentError::Io {
            message: err.to_string(),
        })?;
    let mut env = match &params.location {
        Location::Wsl { distro } => super::location::wsl_login_path(distro)
            .map(|path| vec![("PATH".to_string(), path)])
            .unwrap_or_default(),
        Location::Native => Vec::new(),
    };
    env.extend(mcp.env.iter().cloned());
    let (program, args) = if matches!(params.location, Location::Native) {
        native_claude_command(args)
    } else {
        ("claude".into(), args)
    };
    let mut spec = CommandSpec { program, args, cwd: Some(cwd), env };
    if let Some(profile) = profile {
        profile.configure("claude", &params.location, &mut spec);
    }
    build_launch(&params.location, &spec, host)
        .map_err(|err| AgentError::Io { message: err.to_string() })
}

pub(crate) fn native_claude_command(args: Vec<String>) -> (String, Vec<String>) {
    #[cfg(windows)]
    if let Some((path, mut prefix)) = crate::provider_login::native_cli("claude") {
        prefix.extend(args);
        return (path.to_string_lossy().into_owned(), prefix);
    }
    #[cfg(target_os = "macos")]
    if let Some(path) = mac_claude_executable(
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("HOME").as_deref().map(std::path::Path::new),
    ) {
        return (path.to_string_lossy().into_owned(), args);
    }
    ("claude".into(), args)
}

#[cfg(any(target_os = "macos", all(unix, test)))]
fn mac_claude_executable(
    path: Option<&std::ffi::OsStr>,
    home: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let is_executable = |p: &std::path::Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let found = path
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("claude"))
        .find(|p| is_executable(p));
    found.or_else(|| {
        let installed = home.filter(|p| p.is_absolute())?.join(".local/bin/claude");
        is_executable(&installed).then_some(installed)
    })
}

/// 承認方法は起動時に必ず渡す。Supervised も `--permission-mode default` を付ける
/// （`--help` の一覧には無いが受け付ける）。付けないと settings.json の `defaultMode`
/// （auto など）で始まり、起動直後の制御要求は SessionStart フックが終わるまで返らない。
pub fn cli_args(params: &StartParams) -> Vec<String> {
    let mut args = vec![
        "-p".into(),
        "--input-format".into(),
        "stream-json".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--include-partial-messages".into(),
        "--include-hook-events".into(),
        "--permission-prompt-tool".into(),
        "stdio".into(),
        // 起動後に bypassPermissions へ切り替えられるようにしておく（既定のモードは変えない）。
        "--allow-dangerously-skip-permissions".into(),
    ];
    args.extend(params.additional_folders.iter().flat_map(|dir| ["--add-dir".into(), dir.clone()]));
    let mut instructions = Vec::new();
    #[cfg(target_os = "macos")]
    if matches!(params.location, Location::Native) {
        // macOS can attribute a shell tool or a delegated worker's filesystem reads to hisyocode.
        instructions.push(concat!(
            "Start file searches in the current workspace and explicitly selected folders. ",
            "Do not recursively search the home directory, the entire disk, or other broad roots to find a file. ",
            "If the user asks you to work with a file outside the workspace, use its exact path or the smallest relevant folder. ",
            "Pass the same search scope to delegated Codex workers and other subagents."
        ));
    }
    instructions.extend(params.project_instructions());
    if !instructions.is_empty() {
        args.extend(["--append-system-prompt".into(), instructions.join("\n\n")]);
    }
    args.push("--permission-mode".into());
    args.push(permission_wire(&params.permission_mode).into());
    if let Some(model) = &params.model {
        args.push("--model".into());
        args.push(model.clone());
    }
    if let Some(effort) = &params.effort {
        args.push("--effort".into());
        args.push(effort.clone());
    }
    if let Some(id) = params
        .resume_native_id
        .as_ref()
        .or(params.fork_from_native_id.as_ref())
    {
        args.push("--resume".into());
        args.push(id.clone());
        if params.fork_from_native_id.is_some() {
            args.push("--fork-session".into());
        }
    }
    args
}

fn branch_args(params: &StartParams, resume_at: Option<&str>) -> Vec<String> {
    let mut args = cli_args(params);
    if let Some(uuid) = resume_at {
        args.extend(["--resume-session-at".into(), uuid.into()]);
    }
    args
}

fn permission_wire(mode: &PermissionMode) -> &'static str {
    permission_flag(mode).unwrap_or("default")
}

/// Claude can leave auto mode by itself mid-turn and only says so in a
/// status line. Put the chosen mode back once so the thread keeps the
/// mode the user picked; a second drop in the same turn is left alone.
fn restore_permission(value: &Value, proc: &ChildProc, state: &Arc<Mutex<LiveState>>) {
    if value["subtype"] != "status" {
        return;
    }
    let Some(reported) = value["permissionMode"].as_str() else { return };
    let mut st = lock(state);
    st.observe_permission(reported);
    if reported != "default" {
        return;
    }
    let wire = if st.plan_mode { "plan" } else { st.base_permission };
    if wire == "default" || st.permission_restored || st.permission_rejected == Some(wire) || st.stopped {
        return;
    }
    st.permission_restored = true;
    let id = format!("hisyocode-{}", st.next_control.fetch_add(1, Ordering::Relaxed));
    let request = json!({"type": "control_request", "request_id": id,
        "request": {"subtype": "set_permission_mode", "mode": wire}});
    // Keep only the latest unattended restore if the CLI drops a reply.
    st.control_replies.retain(|_, pending| pending.reply.is_some());
    match write_json(proc, &request) {
        Ok(()) => {
            st.control_replies.insert(id, ControlReply {
                reply: None,
                on_success: Some(ControlEffect::RestorePermission { base: wire }),
            });
        }
        Err(error) => crate::dlog::err("claude.permission.restore", &error.to_string()),
    }
}

fn write_background_tasks(proc: &ChildProc, state: &mut LiveState, tool_use_id: &str) {
    if !state.backgrounded_tools.insert(tool_use_id.into()) {
        return;
    }
    let id = format!("hisyocode-{}", state.next_control.fetch_add(1, Ordering::Relaxed));
    let request = json!({"type": "control_request", "request_id": id,
        "request": {"subtype": "background_tasks", "tool_use_id": tool_use_id}});
    crate::dlog::kv("claude.detach", &[("tool", tool_use_id)]);
    let _ = write_json(proc, &request);
}

fn handle_background_task(value: &Value, proc: &ChildProc, state: &Arc<Mutex<LiveState>>) {
    let Some(subtype) = value["subtype"].as_str() else { return };
    let mut st = lock(state);
    match subtype {
        "task_started" => {
            let (Some(task_id), Some(tool_use_id)) = (value["task_id"].as_str(), value["tool_use_id"].as_str()) else {
                return;
            };
            if value["is_backgrounded"] == true || value["ambient"] == true
                || value["parent_task_id"].is_string()
                || value["spawn_depth"].as_u64().is_some_and(|depth| depth > 1)
            {
                return;
            }
            if !st.waiting_prompts.is_empty() {
                write_background_tasks(proc, &mut st, tool_use_id);
            } else if !st.foreground_tools.iter().any(|(id, _)| id == task_id) {
                st.foreground_tools.push((task_id.into(), tool_use_id.into()));
            }
        }
        "task_notification" => {
            if let Some(tool_use_id) = value["tool_use_id"].as_str() {
                st.foreground_tools.retain(|(_, id)| id != tool_use_id);
            }
        }
        "task_updated" => {
            let remove = value.pointer("/patch/is_backgrounded").and_then(Value::as_bool) == Some(true)
                || value.pointer("/patch/status").and_then(Value::as_str).is_some_and(|status| status != "running");
            if remove {
                if let Some(task_id) = value["task_id"].as_str() {
                    st.foreground_tools.retain(|(id, _)| id != task_id);
                }
            }
        }
        _ => {}
    }
}

pub fn permission_flag(mode: &PermissionMode) -> Option<&'static str> {
    match mode {
        PermissionMode::Supervised | PermissionMode::AutoReview => None,
        PermissionMode::AutoEdits => Some("acceptEdits"),
        PermissionMode::Auto => Some("auto"),
        PermissionMode::FullAccess => Some("bypassPermissions"),
    }
}

fn user_message(text: &str) -> Value {
    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{"type": "text", "text": text}]
        }
    })
}

fn user_prompt(parts: &[super::PromptPart]) -> Result<(Value, String), AgentError> {
    let mut content = Vec::new();
    let mut text = String::new();
    for part in parts {
        match part {
            super::PromptPart::Text(value) => {
                text.push_str(value);
                content.push(json!({"type": "text", "text": value}));
            }
            super::PromptPart::LocalImage { path } => {
                let (media_type, data) = super::prompt::encode_image(path)?;
                if !matches!(media_type, "image/png" | "image/jpeg" | "image/gif" | "image/webp") {
                    return Err(AgentError::Rejected { message: "PNG・JPEG・GIF・WebP 以外の画像は送れません".into() });
                }
                content.push(json!({
                    "type": "image",
                    "source": {"type": "base64", "media_type": media_type, "data": data}
                }));
            }
        }
    }
    if content.is_empty() {
        return Err(AgentError::Rejected { message: "空".into() });
    }
    let mut message = user_message(&text);
    message["message"]["content"] = Value::Array(content);
    Ok((message, text))
}

fn interrupt_request(request_id: &str, cancel_queued: bool) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": {"subtype": "interrupt", "cancel_queued": cancel_queued}
    })
}

/// A prompt sent while Claude works waits in Claude's queue. When Claude takes it in during the
/// running turn (after a tool result), it reports `started` before that turn's result: show the
/// prompt there, in order, instead of holding it until a result that answers it too.
/// When it starts after the result, `handle_result` has already made it the current turn.
fn handle_command_lifecycle(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
    let (Some(uuid), Some(phase)) = (value["command_uuid"].as_str(), value["state"].as_str()) else {
        return;
    };
    let mut st = lock(state);
    st.lifecycle = true;
    if matches!(phase, "started" | "completed" | "cancelled") {
        st.waiting_prompts.remove(uuid);
    }
    if phase != "started" || st.turn.as_ref().is_some_and(|turn| turn.uuid == uuid) {
        return;
    }
    let Some(position) = st.queued_turns.iter().position(|turn| turn.uuid == uuid) else {
        return;
    };
    let Some(taken) = st.queued_turns.remove(position) else { return };
    match &st.turn {
        Some(current) if st.started => {
            taken.publish_user(&current.id, events);
        }
        _ => {
            st.turn = Some(taken);
            if st.started {
                st.publish_turn(events);
            }
        }
    }
}

fn write_json(proc: &ChildProc, value: &Value) -> Result<(), AgentError> {
    let line = serde_json::to_string(value).map_err(|err| AgentError::Protocol {
        message: err.to_string(),
    })?;
    proc.write_line(&line)
}

fn next_control_id(state: &Arc<Mutex<LiveState>>) -> String {
    let n = lock(state).next_control.fetch_add(1, Ordering::Relaxed);
    format!("hisyocode-{n}")
}

fn pump(
    incoming: Receiver<ProcLine>,
    proc: Arc<ChildProc>,
    state: Arc<Mutex<LiveState>>,
    events: Sender<AgentEvent>,
) {
    loop {
        let item = match incoming.recv_timeout(Duration::from_millis(250)) {
            Ok(item) => item,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let Some(code) = proc.reaped_code() else { continue };
                ProcLine::Closed { code }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                ProcLine::Closed { code: proc.reaped_code().flatten() }
            }
        };
        match item {
            ProcLine::Line(line) => match serde_json::from_str::<Value>(&line) {
                Ok(value) => match track_session(&proc, &value) {
                    Ok(()) => handle_line(&value, &proc, &state, &events),
                    Err(error) => {
                        lock(&state).fatal_seen = true;
                        let _ = events.send(AgentEvent::Error { message: error.to_string(), fatal: true });
                        let _ = proc.stop(STOP_GRACE);
                    }
                },
                Err(_) => {
                    lock(&state).unknown.fetch_add(1, Ordering::Relaxed);
                }
            },
            ProcLine::Oversize { .. } => {
                lock(&state).unknown.fetch_add(1, Ordering::Relaxed);
            }
            ProcLine::Closed { code } => {
                let (unexpected, fatal_seen, message) = {
                    let mut st = lock(&state);
                    st.command_report = None;
                    st.control_replies.clear();
                    st.foreground_tools.clear();
                    st.waiting_prompts.clear();
                    st.backgrounded_tools.clear();
                    let unexpected = !st.stopped;
                    let fatal_seen = st.fatal_seen;
                    let message = if unexpected {
                        let tail = proc.stderr_tail();
                        let raw = if tail.is_empty() { "詳細はありません" } else { &tail };
                        if st.auth_failed {
                            auth_failure_message(&st, raw)
                        } else {
                            let detail = bound(raw, ITEM_TEXT_MAX_BYTES);
                            if st.account_is_default {
                                format!("Claude（既定のアカウント）が途中で終了しました（{detail}）。もう一度送ってください。続く場合は設定の「アカウント」でログインを確認してください。")
                            } else {
                                format!("Claude（アカウント「{}」）が途中で終了しました（{detail}）。もう一度送ってください。続く場合は設定の「アカウント」で「{}」のログインを確認してください。", st.account_label, st.account_label)
                            }
                        }
                    } else { String::new() };
                    if unexpected {
                        if let Some(turn_id) = st.turn.as_ref().map(|turn| turn.id.clone()) {
                            if !st.started { st.publish_turn(&events); }
                            let _ = events.send(AgentEvent::TurnCompleted {
                                turn_id, outcome: TurnOutcome::Failed { message: message.clone() },
                            });
                            st.turn = None;
                        }
                        finish_queued_turns(&mut st, &events, UNDELIVERED_ON_EXIT);
                        st.auth_failed = false;
                    }
                    (unexpected, fatal_seen, message)
                };
                if unexpected && !fatal_seen {
                    let _ = events.send(AgentEvent::Error {
                        message,
                        fatal: true,
                    });
                }
                let _ = events.send(AgentEvent::Exited { code });
                break;
            }
        }
    }
}

fn handle_line(
    value: &Value,
    proc: &Arc<ChildProc>,
    state: &Arc<Mutex<LiveState>>,
    events: &Sender<AgentEvent>,
) {
    let typ = value.get("type").and_then(Value::as_str).unwrap_or("");
    match typ {
        "system" => {
            restore_permission(value, proc, state);
            handle_background_task(value, proc, state);
            handle_system(value, state, events)
        }
        "attachment" => emit_hook_contexts(value, &lock(state), events),
        "assistant" => handle_assistant(value, state, events),
        "user" => emit_mapped(map_user_tool_result(value, state), state, events),
        "stream_event" => handle_stream(value, state, events),
        "result" => {
            if handle_result(value, state, events) {
                request_usage(proc, state);
                let n = lock(state).next_control.fetch_add(1, Ordering::Relaxed);
                let command = json!({
                    "type": "control_request",
                    "request_id": format!("{CONTEXT_REQUEST_PREFIX}{n}"),
                    "request": {"subtype": "get_context_usage"},
                });
                let _ = write_json(proc, &command);
            }
        }
        "rate_limit_event" => emit_mapped(with_model_scoped(map_rate_limits(value), state), state, events),
        "command_lifecycle" => handle_command_lifecycle(value, state, events),
        "control_request" => handle_control_request(value, proc, state, events),
        "control_cancel_request" => {
            if let Some(id) = control_cancel_id(value) {
                lock(state).pending.remove(&id);
                let _ = events.send(AgentEvent::ApprovalResolved { approval_id: id,
                    decision: None,
                });
            } else {
                lock(state).unknown.fetch_add(1, Ordering::Relaxed);
            }
        }
        "control_response" => {
            if handle_account_response(value, state) {
                return;
            }
            if handle_usage_response(value, state, events) {
                return;
            }
            if handle_context_response(value, state, events) {
                return;
            }
            if let Some(id) = value.pointer("/response/request_id").and_then(Value::as_str) {
                let mut st = lock(state);
                if let Some(ControlReply { reply, on_success }) = st.control_replies.remove(id) {
                    let response = &value["response"];
                    let result = if response["subtype"] == "success" {
                        // Apply the acknowledgement before the next status or init line can invalidate it.
                        if let Some(effect) = on_success {
                            match effect {
                                ControlEffect::SetPermission { wire, base_permission, planning } => {
                                    st.base_permission = base_permission;
                                    st.plan_mode = planning;
                                    st.permission = Some(wire);
                                    st.permission_rejected = None;
                                    st.permission_restored = false;
                                }
                                ControlEffect::RestorePermission { base } => {
                                    st.permission = Some(base);
                                    st.permission_rejected = None;
                                    if reply.is_some() {
                                        st.permission_restored = false;
                                    }
                                }
                                ControlEffect::SetModel { model } => {
                                    st.requested_model = Some(model.clone());
                                    st.resolved_model = None;
                                    st.context.model = model;
                                    st.context.reported_threshold = None;
                                    st.effort = None;
                                    st.ultracode_applied = None;
                                }
                                ControlEffect::ApplyFlags { effort, ultracode, compact } => {
                                    if let Some(effort) = effort {
                                        st.effort = Some(effort);
                                    }
                                    if let Some(ultracode) = ultracode {
                                        st.ultracode = ultracode;
                                        st.ultracode_applied = Some(ultracode);
                                    }
                                    if let Some(on) = compact {
                                        st.auto_compact.applied = Some(on);
                                        st.context.auto_compact_off = !on;
                                    }
                                }
                            }
                        }
                        Ok(response["response"].clone())
                    } else {
                        Err(AgentError::Rejected { message: bound(
                            response["error"].as_str().unwrap_or("Claude の設定を変更できません"),
                            DETAIL_MAX_BYTES,
                        ) })
                    };
                    if let Some(reply) = reply {
                        let _ = reply.send(result);
                    } else if let Err(error) = result {
                        crate::dlog::err("claude.permission.restore", &error.to_string());
                    }
                }
            }
        }
        "keep_alive" => {}
        _ => {
            lock(state).unknown.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn emit_mapped(mapped: Mapped, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
    match mapped {
        Mapped::Event(event) => {
            let _ = events.send(event);
        }
        Mapped::Events(mapped) => {
            for event in mapped {
                let _ = events.send(event);
            }
        }
        Mapped::Ignore => {
            lock(state).unknown.fetch_add(1, Ordering::Relaxed);
        }
        Mapped::None => {}
    }
}

#[derive(Debug)]
enum Mapped {
    Event(AgentEvent),
    Events(Vec<AgentEvent>),
    Ignore,
    None,
}

fn task_event(value: &Value, subtype: &str, state: &mut LiveState) -> Option<AgentEvent> {
    use crate::subagents::Status;
    let task = value["task_id"].as_str()?;
    if value["ambient"] == true || value["parent_task_id"].is_string()
        || value["spawn_depth"].as_u64().is_some_and(|depth| depth > 1)
    {
        return None;
    }
    let tool_id = value["tool_use_id"].as_str();
    let agent = match value["task_type"].as_str() {
        Some("local_agent" | "remote_agent") => true,
        Some(_) => return None,
        None => tool_id.is_some_and(|id| state.agent_tools.contains_key(id)),
    };
    if subtype == "task_started" && agent {
        let id = tool_id.filter(|id| state.agent_tools.contains_key(*id)).unwrap_or(task);
        state.task_ids.insert(task.into(), id.into());
    }
    let status = if subtype == "task_notification" {
        match value["status"].as_str()? {
            "completed" => Status::Completed,
            "failed" | "stopped" => Status::Attention,
            _ => return None,
        }
    } else {
        Status::Running
    };
    Some(AgentEvent::Subagent {
        id: state.task_ids.get(task).cloned().unwrap_or_else(|| task.into()),
        title: (subtype == "task_started").then(|| value["description"].as_str()).flatten()
            .map(|text| bound(text, DETAIL_MAX_BYTES)),
        status,
        summary: bound(value["summary"].as_str().unwrap_or(""), ITEM_TEXT_MAX_BYTES),
        started: subtype == "task_started" && agent,
    })
}

fn hook_event(value: &Value, subtype: &str, state: &LiveState) -> Option<AgentEvent> {
    if value.get("parent_tool_use_id").is_some_and(|parent| !parent.is_null()) {
        return None;
    }
    let hook_id = value["hook_id"].as_str()?;
    let event = value["hook_event"].as_str()?;
    let label = value["hook_name"].as_str().unwrap_or("");
    let exit_code = value["exit_code"].as_i64().and_then(|code| i32::try_from(code).ok());
    let stdout = value["stdout"].as_str().unwrap_or("");
    let stderr = value["stderr"].as_str().unwrap_or("");
    let (phase, status) = match subtype {
        "hook_started" => (ItemPhase::Started, HookStatus::Running),
        "hook_progress" => (ItemPhase::Updated, HookStatus::Running),
        "hook_response" => {
            let status = match value["outcome"].as_str() {
                Some("cancelled") => HookStatus::Stopped,
                _ if claude_hook_blocked(event, exit_code, stdout, stderr) => HookStatus::Blocked,
                Some("success") => HookStatus::Succeeded,
                Some("error") => HookStatus::Failed,
                _ => HookStatus::Unknown,
            };
            (ItemPhase::Completed, status)
        }
        _ => return None,
    };
    let output = value["output"].as_str().filter(|text| !text.is_empty()).map_or_else(
        || [stdout, stderr].into_iter().filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n"),
        str::to_owned,
    );
    Some(AgentEvent::Item {
        turn_id: state.turn.as_ref().map(|turn| turn.id.clone()).unwrap_or_default(),
        item_id: format!("claude-hook:{hook_id}"),
        phase,
        kind: ItemKind::Hook {
            event: bound(event, DETAIL_MAX_BYTES),
            label: bound(label, DETAIL_MAX_BYTES),
            status,
            source: None,
            duration_ms: None,
        },
        text: bound(&output, DETAIL_MAX_BYTES),
        exit_code,
        outcome: None,
    })
}

fn emit_hook_contexts(value: &Value, state: &LiveState, events: &Sender<AgentEvent>) {
    let turn_id = state.turn.as_ref().map_or("", |turn| turn.id.as_str());
    let id = value["uuid"].as_str().unwrap_or("");
    for (index, context) in crate::session_prompts::claude_hook_contexts(value).into_iter().enumerate() {
        let _ = events.send(context.into_event(turn_id, format!("claude-hook-context:{id}:{index}")));
    }
}

fn claude_hook_blocked(event: &str, exit_code: Option<i32>, stdout: &str, stderr: &str) -> bool {
    // Exit 2 is only blocking for events where Claude can still prevent an action.
    if exit_code == Some(2) {
        let missing_script = stdout.trim().is_empty() && matches!(event,
            "Stop" | "SubagentStop" | "TaskCompleted" | "TeammateIdle" | "UserPromptSubmit")
            && ["no such file", "can't open"].iter().any(|reason| stderr.to_ascii_lowercase().contains(reason));
        return !missing_script && matches!(event,
            "PreToolUse" | "UserPromptSubmit" | "UserPromptExpansion" | "PreSkillShellCommand"
                | "Stop" | "SubagentStop" | "TeammateIdle" | "TaskCreated" | "TaskCompleted"
                | "ConfigChange" | "PostToolBatch" | "PreCompact" | "PreModelSwitch"
                | "Elicitation" | "ElicitationResult" | "WorktreeCreate" | "WorktreeRemove");
    }
    if exit_code != Some(0) || !stdout.trim_start().starts_with('{') {
        return false;
    }
    let Ok(decision) = serde_json::from_str::<Value>(stdout) else { return false };
    match event {
        "PreToolUse" => decision.pointer("/hookSpecificOutput/permissionDecision").and_then(Value::as_str) == Some("deny")
            || decision["decision"] == "block",
        "PermissionRequest" => decision.pointer("/hookSpecificOutput/decision/behavior").and_then(Value::as_str) == Some("deny"),
        "Elicitation" | "ElicitationResult" => decision.pointer("/hookSpecificOutput/action").and_then(Value::as_str) == Some("decline"),
        "UserPromptSubmit" | "Stop" | "SubagentStop" | "TaskCreated" | "TaskCompleted"
            | "TeammateIdle" | "PostToolUse" | "PostToolUseFailure" | "ConfigChange" | "PreCompact" => decision["decision"] == "block",
        _ => false,
    }
}

fn track_session(proc: &ChildProc, value: &Value) -> Result<(), AgentError> {
    if value["type"] == "system" && value["subtype"] == "init" {
        if let Some(id) = value["session_id"].as_str() {
            proc.bind_session(id)?;
        }
    }
    Ok(())
}

fn handle_system(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
    let subtype = value.get("subtype").and_then(Value::as_str).unwrap_or("");
    match subtype {
        "init" => {
            let session_id = value
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let model = value
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            {
                let mut st = lock(state);
                let first = !st.started;
                st.native_id = Some(session_id.clone());
                st.started = true;
                if let Some(reported) = value["permissionMode"].as_str() {
                    st.observe_permission(reported);
                }
                if !model.is_empty() {
                    st.observe_model(&model);
                }
                if first {
                    let _ = events.send(AgentEvent::Started {
                        native_session_id: session_id,
                        model,
                    });
                    st.publish_turn(events);
                }
            }
            if let Some(report) = CommandReport::from_init(value) {
                let report = Arc::new(report);
                let (location, cwd, folders) = {
                    let mut st = lock(state);
                    if st.stopped || st.command_report.as_deref() == Some(report.as_ref()) {
                        return;
                    }
                    let commands = report.command_names(&st.slash_commands);
                    publish_commands(&mut st, commands, events);
                    st.command_report = Some(Arc::clone(&report));
                    (st.command_location.clone(), st.command_cwd.clone(), st.command_folders.clone())
                };
                let state = Arc::clone(state);
                let events = events.clone();
                if let Err(error) = thread::Builder::new().name("claude-commands".into()).spawn(move || {
                    let _timer = crate::dlog::slow("claude.commands");
                    let mut commands = report.commands(&location, cwd.as_deref(), &folders);
                    let mut st = lock(&state);
                    if st.stopped || !st.command_report.as_ref().is_some_and(|current| Arc::ptr_eq(current, &report)) {
                        return;
                    }
                    for command in &mut commands {
                        if command.description.is_empty() {
                            if let Some(previous) = st.slash_commands.iter().find(|previous| previous.name == command.name) {
                                command.description.clone_from(&previous.description);
                            }
                        }
                    }
                    publish_commands(&mut st, commands, &events);
                }) {
                    crate::dlog::err("claude.commands.spawn", &error.to_string());
                }
            }
        }
        "commands_changed" => {
            if let Some(commands) = value["commands"].as_array() {
                let commands = commands.iter().filter_map(|item| {
                    Some(SlashCommand {
                        name: item["name"].as_str()?.to_owned(),
                        description: item["description"].as_str().unwrap_or_default().to_owned(),
                    })
                }).collect();
                let mut st = lock(state);
                st.command_report = None;
                publish_commands(&mut st, commands, events);
            }
        }
        "status" => {
            if let Some(model) = value["model"].as_str().filter(|model| !model.is_empty()) {
                lock(state).observe_model(model);
            }
            let status = value.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "requesting" {
                let _ = events.send(AgentEvent::Status {
                    status: RunStatus::Running,
                });
            } else if status == "compacting" {
                let _ = events.send(AgentEvent::Compacting { active: true });
            } else if value["compact_result"].is_string() {
                let _ = events.send(AgentEvent::Compacting { active: false });
            }
        }
        "hook_started" | "hook_progress" | "hook_response" => {
            let state = lock(state);
            if let Some(event) = hook_event(value, subtype, &state) {
                let _ = events.send(event);
            }
            if subtype == "hook_response" {
                emit_hook_contexts(value, &state, events);
            }
        }
        "task_started" | "task_progress" | "task_notification" => {
            if let Some(event) = task_event(value, subtype, &mut lock(state)) {
                let _ = events.send(event);
            }
        }
        "compact_boundary" => {
            let context = &mut lock(state).context;
            context.stream_usage = None;
            if value.pointer("/compact_metadata/trigger")
                .or_else(|| value.pointer("/compactMetadata/trigger"))
                .and_then(Value::as_str) == Some("auto")
            {
                let pre_tokens = value.pointer("/compact_metadata/pre_tokens")
                    .or_else(|| value.pointer("/compactMetadata/preTokens")).and_then(Value::as_u64);
                let post_tokens = claude_post_compact_tokens(value);
                let _ = events.send(AgentEvent::AutoCompacted { pre_tokens, post_tokens });
            }
            if let Some(used) = claude_post_compact_tokens(value) {
                context.publish(used, events);
            } else {
                context.used = None;
                let _ = events.send(AgentEvent::ContextCompacted { context: None });
            }
        }
        _ => {}
    }
}

fn publish_commands(state: &mut LiveState, commands: Vec<SlashCommand>, events: &Sender<AgentEvent>) {
    if !state.commands_reported || state.slash_commands != commands {
        state.commands_reported = true;
        state.slash_commands = commands.clone();
        let _ = events.send(AgentEvent::AvailableCommands { commands });
    }
}

fn handle_result(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) -> bool {
    if value.pointer("/origin/kind").and_then(Value::as_str) == Some("task-notification")
        && value["num_turns"].as_u64() == Some(0)
    {
        return false;
    }
    let (started, interrupt_requested) = {
        let mut state = lock(state);
        state.foreground_tools.clear();
        state.backgrounded_tools.clear();
        if !state.lifecycle {
            state.waiting_prompts.clear();
        }
        let requested = state.interrupt_requested;
        state.interrupt_requested = false;
        (state.started, requested)
    };
    let is_error = value.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    let subtype = value.get("subtype").and_then(Value::as_str).unwrap_or("");
    let message = result_message(value);
    if !started && is_error {
        let mut state = lock(state);
        state.fatal_seen = true;
        let failed_message = if state.auth_failed { auth_failure_message(&state, &message) } else { bound(&message, ITEM_TEXT_MAX_BYTES) };
        let _ = events.send(AgentEvent::Error {
            message: failed_message.clone(),
            fatal: true,
        });
        let had_open_turn = state.turn.is_some() || !state.queued_turns.is_empty();
        if let Some(turn_id) = state.turn.as_ref().map(|turn| turn.id.clone()) {
            state.publish_turn(events);
            let _ = events.send(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Failed { message: failed_message } });
            state.turn = None;
        }
        finish_queued_turns(&mut state, events, UNDELIVERED_ON_EXIT);
        state.auth_failed = false;
        if had_open_turn { let _ = events.send(AgentEvent::Status { status: RunStatus::Idle }); }
        return true;
    }
    let records = std::mem::take(&mut lock(state).reported_usage);
    if !records.is_empty() {
        let _ = events.send(AgentEvent::ReportedUsage { records });
    }
    if let Some(mut usage) = usage_from_result(value) {
        if let Some(delta) = update_model_ledger(value.get("modelUsage"), state) {
            let main_input = usage.input.saturating_add(usage.cached_input).saturating_add(usage.cache_write);
            if delta.0 >= main_input && delta.1 >= usage.output {
                usage.input = delta.0.saturating_sub(usage.cached_input).saturating_sub(usage.cache_write);
                usage.output = delta.1;
            }
        }
        let _ = events.send(AgentEvent::Usage { usage });
    }
    if let Some(max) = claude_reported_context_max(value) {
        let context = &mut lock(state).context;
        if context.reported_max != Some(max) {
            context.reported_max = Some(max);
            if let Some(used) = context.used {
                context.publish(used, events);
            }
        }
    }
    let auth_failed = lock(state).auth_failed;
    let outcome = if is_interrupted(subtype, value) || (interrupt_requested && is_error) {
        TurnOutcome::Interrupted
    } else if is_error {
        TurnOutcome::Failed {
            message: if auth_failed { auth_failure_message(&lock(state), &message) } else { bound(&message, ITEM_TEXT_MAX_BYTES) },
        }
    } else {
        TurnOutcome::Completed
    };
    let mut state = lock(state);
    if !state.started {
        state.publish_turn(events);
    }
    state.stream_messages.clear();
    let turn_id = state.turn.take().map(|turn| turn.id)
        .unwrap_or_else(|| value["uuid"].as_str().or(value["session_id"].as_str()).unwrap_or("turn").into());
    if let Some(uuids) = value.get("user_message_uuids").and_then(Value::as_array) {
        let completed: std::collections::HashSet<&str> = uuids.iter().filter_map(Value::as_str).collect();
        let mut index = 0;
        while index < state.queued_turns.len() {
            if completed.contains(state.queued_turns[index].uuid.as_str()) {
                let queued = state.queued_turns.remove(index).expect("queued turn exists");
                queued.publish_user(&turn_id, events);
            } else { index += 1; }
        }
    }
    let _ = events.send(AgentEvent::TurnCompleted { turn_id, outcome });
    state.auth_failed = false;
    state.turn = state.queued_turns.pop_front();
    let status = if state.turn.is_some() {
        state.publish_turn(events);
        RunStatus::Running
    } else {
        RunStatus::Idle
    };
    let _ = events.send(AgentEvent::Status { status });
    true
}

fn auth_failure_message(state: &LiveState, message: &str) -> String {
    if state.account_is_default {
        format!("Claude の既定のアカウントでログインできませんでした（{message}）。設定の「アカウント」で再ログインするか、新しいスレッドで別のアカウントを選んでから、もう一度送ってください。")
    } else {
        format!("Claude のアカウント「{}」でログインできませんでした（{message}）。設定の「アカウント」で「{}」に再ログインしてから、もう一度送ってください。", state.account_label, state.account_label)
    }
}

const UNDELIVERED_ON_EXIT: &str = "Claude が終了したため、このメッセージは届いていません。もう一度送ってください。";

fn finish_queued_turns(state: &mut LiveState, events: &Sender<AgentEvent>, message: &str) {
    for turn in state.queued_turns.drain(..) {
        let _ = events.send(AgentEvent::TurnStarted { turn_id: turn.id.clone() });
        turn.publish_user(&turn.id, events);
        let _ = events.send(AgentEvent::TurnCompleted {
            turn_id: turn.id,
            outcome: TurnOutcome::Failed { message: message.into() },
        });
    }
}

fn is_interrupted(subtype: &str, value: &Value) -> bool {
    subtype == "interrupted"
        || value.get("terminal_reason").and_then(Value::as_str) == Some("interrupted")
        || value.get("terminal_reason").and_then(Value::as_str) == Some("aborted_streaming")
        || value.get("result").and_then(Value::as_str) == Some("interrupted")
}

fn result_message(value: &Value) -> String {
    if let Some(text) = value.get("result").and_then(Value::as_str) {
        if !text.is_empty() {
            return text.to_string();
        }
    }
    if let Some(Value::Array(errors)) = value.get("errors") {
        let parts: Vec<&str> = errors.iter().filter_map(Value::as_str).collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    value
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or("error")
        .to_string()
}

fn usage_from_result(value: &Value) -> Option<TokenUsage> {
    value.get("usage").map(claude_token_usage)
}

pub(crate) fn claude_token_usage(usage: &Value) -> TokenUsage {
    TokenUsage {
        input: num(usage, "input_tokens"),
        cached_input: num(usage, "cache_read_input_tokens"),
        cache_write: num(usage, "cache_creation_input_tokens"),
        output: num(usage, "output_tokens"),
        reasoning: usage
            .get("output_tokens_details")
            .map(|d| num(d, "thinking_tokens"))
            .unwrap_or(0),
    }
}

fn claude_reported_context_max(result: &Value) -> Option<u64> {
    let entries = result.get("modelUsage")?.as_object()?;
    entries.values().filter_map(|entry| {
        let entry = entry.as_object()?;
        let max = entry.get("contextWindow")?.as_u64()?;
        (max > 0).then_some(max)
    }).max()
}

fn claude_message_context(usage: &Value) -> Option<u64> {
    let sample = usage.get("iterations").and_then(Value::as_array).and_then(|iterations| {
        iterations.iter().rfind(|item| item.get("type").and_then(Value::as_str) == Some("message"))
    }).unwrap_or(usage);
    let input = num(sample, "input_tokens")
        .saturating_add(num(sample, "cache_read_input_tokens"))
        .saturating_add(num(sample, "cache_creation_input_tokens"));
    (input > 0).then(|| input.saturating_add(num(sample, "output_tokens")))
}

fn update_model_ledger(model_usage: Option<&Value>, state: &Arc<Mutex<LiveState>>) -> Option<(u64, u64)> {
    let current = model_usage?.as_object()?.iter().map(|(model, entry)| {
        let entry = entry.as_object()?;
        let input = entry.get("inputTokens")?.as_u64()?
            .saturating_add(entry.get("cacheReadInputTokens").and_then(Value::as_u64).unwrap_or(0))
            .saturating_add(entry.get("cacheCreationInputTokens").and_then(Value::as_u64).unwrap_or(0));
        let output = entry.get("outputTokens")?.as_u64()?;
        Some((model.clone(), (input, output)))
    }).collect::<Option<HashMap<_, _>>>()?;
    let mut state = lock(state);
    let delta = state.model_ledger.as_ref().and_then(|previous| {
        if previous.iter().any(|(model, before)| current.get(model).is_none_or(|after| after.0 < before.0 || after.1 < before.1)) {
            return None;
        }
        Some(current.iter().fold((0_u64, 0_u64), |mut total, (model, after)| {
            let before = previous.get(model).copied().unwrap_or((0, 0));
            total.0 = total.0.saturating_add(after.0 - before.0);
            total.1 = total.1.saturating_add(after.1 - before.1);
            total
        }))
    });
    state.model_ledger = Some(current);
    delta
}

fn num(value: &Value, key: &str) -> u64 {
    value
        .get(key)
        .and_then(Value::as_u64)
        .or_else(|| {
            value
                .get(key)
                .and_then(Value::as_i64)
                .map(|n| n.max(0) as u64)
        })
        .unwrap_or(0)
}
fn turn_id_of(value: &Value, state: &Arc<Mutex<LiveState>>) -> String {
    let state = lock(state);
    state.turn.as_ref().map(|turn| turn.id.clone())
        .or_else(|| value["session_id"].as_str().map(str::to_owned))
        .or_else(|| state.native_id.clone())
        .unwrap_or_default()
}

fn handle_assistant(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
    if value.get("error").and_then(Value::as_str) == Some("authentication_failed") {
        let mut st = lock(state);
        st.auth_failed = true;
        if let Some(host) = &st.account_host {
            crate::provider_status::invalidate_account_status("claude", &st.command_location, host);
        }
    }
    let message = match value.get("message") {
        Some(m) => m,
        None => {
            lock(state).unknown.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    let turn_id = turn_id_of(value, state);
    if value.get("parent_tool_use_id").is_none_or(Value::is_null)
        && value.get("isReplay").and_then(Value::as_bool) != Some(true)
        && message.get("model").and_then(Value::as_str) != Some("<synthetic>")
    {
        let mut state = lock(state);
        state.context.observe(message, false, events);
        if let Some(usage) = message.get("usage").filter(|usage| usage.is_object()) {
            if let Some(record) = claude_reported_usage(value, &claude_token_usage(usage)) {
                merge_reported_usage(&mut state.reported_usage, record);
            }
        }
    }
    if value.get("parent_tool_use_id").is_some_and(|parent| !parent.is_null()) {
        return;
    }
    let message_id = message
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| value.get("uuid").and_then(Value::as_str))
        .unwrap_or("assistant")
        .to_string();
    let Some(Value::Array(blocks)) = message.get("content") else {
        return;
    };
    let synthetic_api_error = message.get("model").and_then(Value::as_str) == Some("<synthetic>")
        && (value.get("error").is_some_and(|error| !error.is_null())
            || value.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true));
    let mut texts = Vec::new();
    let mut thoughts = Vec::new();
    let mut items = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                if !synthetic_api_error {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        texts.push(t.to_string());
                    }
                }
            }
            "thinking" => {
                if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                    thoughts.push(t.to_string());
                }
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or(&message_id)
                    .to_string();
                let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                let input = block.get("input").cloned().unwrap_or(Value::Null);
                if matches!(name, "Agent" | "Task")
                    && value.get("parent_tool_use_id").is_none_or(Value::is_null)
                    && value["isReplay"] != true
                {
                    let foreground = input["run_in_background"] != true;
                    let mut state = lock(state);
                    let already_reported = state.agent_tools.insert(id.clone(), foreground).is_some();
                    if !already_reported {
                        let title = input["description"].as_str().map(|text| bound(text, DETAIL_MAX_BYTES));
                        let summary = bound(input["prompt"].as_str().unwrap_or(""), ITEM_TEXT_MAX_BYTES);
                        let _ = events.send(AgentEvent::Subagent {
                            id: id.clone(), title, status: crate::subagents::Status::Running,
                            summary, started: true,
                        });
                    }
                }
                let (kind, text) = tool_item(name, &input);
                items.push((id, kind, text));
            }
            _ => {}
        }
    }
    if !thoughts.is_empty() {
        let _ = events.send(AgentEvent::Item {
            turn_id: turn_id.clone(),
            item_id: format!("{message_id}-thinking"),
            phase: ItemPhase::Completed,
            kind: ItemKind::Reasoning,
            text: bound(&thoughts.join("\n"), ITEM_TEXT_MAX_BYTES),
            exit_code: None,
            outcome: None,
        });
    }
    if !texts.is_empty() {
        let _ = events.send(AgentEvent::Item {
            turn_id: turn_id.clone(),
            item_id: message_id,
            phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage,
            text: bound(&texts.join("\n"), ITEM_TEXT_MAX_BYTES),
                    exit_code: None,
                    outcome: None,
                });
    }
    for (item_id, kind, text) in items {
        let _ = events.send(AgentEvent::Item {
            turn_id: turn_id.clone(),
            item_id,
            phase: ItemPhase::Started,
            kind,
            text: bound(&text, ITEM_TEXT_MAX_BYTES),
                    exit_code: None,
                    outcome: None,
                });
    }
}

fn tool_item(name: &str, input: &Value) -> (ItemKind, String) {
    if name.eq_ignore_ascii_case("Bash") || name.eq_ignore_ascii_case("BashTool") {
        let cmd = input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or(name);
        return (ItemKind::Command, cmd.to_string());
    }
    use super::FileToolAction;
    let action = match name {
        "Read" => Some(FileToolAction::Read),
        "Write" => Some(FileToolAction::Write),
        "Edit" | "NotebookEdit" | "MultiEdit" | "StrReplace" => Some(FileToolAction::Edit),
        _ => None,
    };
    if let Some(action) = action {
        let path = ["file_path", "path", "notebook_path"].into_iter()
            .find_map(|key| input[key].as_str()).unwrap_or(name);
        let arguments = bound(&input.to_string(), ITEM_TEXT_MAX_BYTES);
        return (ItemKind::FileTool { action, arguments }, path.to_owned());
    }
    let text = match serde_json::to_string(input) {
        Ok(s) if s != "null" => format!("{name} {s}"),
        _ => name.to_string(),
    };
    (ItemKind::ToolCall, text)
}

fn map_user_tool_result(value: &Value, state: &Arc<Mutex<LiveState>>) -> Mapped {
    if value.get("parent_tool_use_id").is_some_and(|parent| !parent.is_null()) {
        return Mapped::None;
    }
    let message = match value.get("message") {
        Some(m) => m,
        None => return Mapped::None,
    };
    let Some(Value::Array(blocks)) = message.get("content") else {
        return Mapped::None;
    };
    let turn_id = turn_id_of(value, state);
    let fallback_id = value
        .get("uuid")
        .and_then(Value::as_str)
        .unwrap_or("tool-result");
    let result = value.get("tool_use_result").or_else(|| value.get("toolUseResult"));
    let mut events = Vec::new();
    for (idx, block) in blocks.iter().enumerate() {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let item_id = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if idx == 0 {
                    fallback_id.to_string()
                } else {
                    format!("{fallback_id}-{idx}")
                }
            });
        let mut texts = Vec::new();
        if let Some(t) = block.get("content").and_then(Value::as_str) {
            texts.push(t.to_string());
        } else if let Some(Value::Array(parts)) = block.get("content") {
            for part in parts {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    texts.push(t.to_string());
                }
            }
        }
        let summary = bound(&texts.join("\n"), ITEM_TEXT_MAX_BYTES);
        let failed = block["is_error"] == true;
        events.push(AgentEvent::Item {
            turn_id: turn_id.clone(),
            item_id: item_id.clone(),
            phase: ItemPhase::Completed,
            kind: ItemKind::Other { name: "tool_result".into() },
            text: summary.clone(),
            exit_code: None,
            outcome: failed.then_some(super::ItemOutcome::Failed),
        });
        if let Some(preview) = crate::conversation_preview::tool_event(&turn_id, &item_id, &block["content"]) {
            events.push(preview);
        }
        let images = crate::conversation_image::content_images(&block["content"]);
        if !images.is_empty() {
            events.push(AgentEvent::OutputImages {
                turn_id: turn_id.clone(), item_id: item_id.clone(), images, tool: true,
            });
        }
        let mut st = lock(state);
        if st.agent_tools.contains_key(&item_id) {
            if let Some(res) = result.filter(|res| res["isAsync"] == true) {
                st.agent_tools.insert(item_id.clone(), false);
                if let Some(task) = res["agentId"].as_str() {
                    st.task_ids.insert(task.into(), item_id.clone());
                }
                continue;
            }
        }
        if st.agent_tools.get(&item_id) == Some(&true)
            && !st.task_ids.values().any(|id| id == &item_id)
        {
            let status = if failed {
                crate::subagents::Status::Attention
            } else {
                crate::subagents::Status::Completed
            };
            events.push(AgentEvent::Subagent {
                id: item_id,
                title: None,
                status,
                summary,
                started: false,
            });
        }
    }
    match events.len() {
        0 => Mapped::None,
        1 => Mapped::Event(events.remove(0)),
        _ => Mapped::Events(events),
    }
}

fn handle_stream(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
    let parent = value["parent_tool_use_id"].as_str().map(str::to_owned);
    if parent.is_some() {
        return;
    }
    if let Some(id) = value.pointer("/event/message/id").and_then(Value::as_str) {
        lock(state).stream_messages.insert(parent.clone(), id.into());
    }
    if parent.is_none() {
        let mut state = lock(state);
        let context = &mut state.context;
        match value.pointer("/event/type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(message) = value.pointer("/event/message") {
                    context.observe(message, true, events);
                }
            }
            Some("message_delta") => {
                if let (Some(usage), Some(delta)) = (
                    context.stream_usage.as_mut().and_then(Value::as_object_mut),
                    value.pointer("/event/usage").and_then(Value::as_object),
                ) {
                    usage.extend(delta.iter().filter(|(_, value)| !value.is_null())
                        .map(|(key, value)| (key.clone(), value.clone())));
                    if let Some(used) = context.stream_usage.as_ref().and_then(claude_message_context) {
                        context.publish(used, events);
                    }
                }
            }
            _ => {}
        }
    }
    emit_mapped(map_stream_event(value, state), state, events);
}

fn map_stream_event(value: &Value, state: &Arc<Mutex<LiveState>>) -> Mapped {
    let event = match value.get("event") {
        Some(e) => e,
        None => return Mapped::Ignore,
    };
    if event.get("type").and_then(Value::as_str) != Some("content_block_delta") {
        return Mapped::None;
    }
    let delta = match event.get("delta") {
        Some(d) => d,
        None => return Mapped::None,
    };
    let (stream, key, suffix) = match delta["type"].as_str() {
        Some("text_delta") => (DeltaStream::Message, "text", ""),
        Some("thinking_delta") => (DeltaStream::Reasoning, "thinking", "-thinking"),
        _ => return Mapped::None,
    };
    let Some(text) = delta[key].as_str().filter(|text| !text.is_empty()) else {
        return Mapped::None;
    };
    let parent = value["parent_tool_use_id"].as_str().map(str::to_owned);
    let item_id = {
        let state = lock(state);
        match state.stream_messages.get(&parent) {
            Some(message_id) => format!("{message_id}{suffix}"),
            None if stream == DeltaStream::Message => "legacy-claude-text".into(),
            None => "legacy-claude-thought".into(),
        }
    };
    Mapped::Event(AgentEvent::Delta {
        turn_id: turn_id_of(value, state),
        item_id,
        stream,
        text: bound(text, ITEM_TEXT_MAX_BYTES),
    })
}

const USAGE_REQUEST_PREFIX: &str = "hisyocode-usage-";
const CONTEXT_REQUEST_PREFIX: &str = "hisyocode-context-";
const ACCOUNT_REQUEST_PREFIX: &str = "hisyocode-account-";

/// ターン完了後、最初にプラン名を問い合わせてから使用量を取得する。
fn request_usage(proc: &Arc<ChildProc>, state: &Arc<Mutex<LiveState>>) {
    let account_request = {
        let mut st = lock(state);
        if st.plan_requested {
            None
        } else {
            st.plan_requested = true;
            let n = st.next_control.fetch_add(1, Ordering::Relaxed);
            Some(json!({
                "type": "control_request",
                "request_id": format!("{ACCOUNT_REQUEST_PREFIX}{n}"),
                "request": {"subtype": "initialize"},
            }))
        }
    };
    if let Some(command) = account_request {
        let _ = write_json(proc, &command);
    }
    let n = lock(state).next_control.fetch_add(1, Ordering::Relaxed);
    let command = json!({
        "type": "control_request",
        "request_id": format!("{USAGE_REQUEST_PREFIX}{n}"),
        "request": {"subtype": "get_usage", "skip_behaviors": true},
    });
    let _ = write_json(proc, &command);
}

/// subscription_type は Max と Ultra を区別しないため、initialize の製品名で表示を補う。
fn handle_account_response(value: &Value, state: &Arc<Mutex<LiveState>>) -> bool {
    let is_account = value
        .pointer("/response/request_id")
        .and_then(Value::as_str)
        .is_some_and(|id| id.starts_with(ACCOUNT_REQUEST_PREFIX));
    if !is_account {
        return false;
    }
    if value.pointer("/response/subtype").and_then(Value::as_str) != Some("success") {
        return true;
    }
    if let Some(name) = account_plan_name(value) {
        lock(state).plan_name = Some(name);
    }
    true
}

/// `initialize` の応答から、プラン名として解釈できる製品名を取り出す。
fn account_plan_name(value: &Value) -> Option<String> {
    let name = value
        .pointer("/response/response/account/subscriptionType")
        .and_then(Value::as_str)?;
    let name = name.strip_prefix("Claude ").unwrap_or(name);
    crate::usage::plan_label(name).is_some().then(|| name.to_string())
}

/// `get_usage` の応答から (5 時間と週間の枠, モデル別の枠) を作る。
fn usage_windows(response: &Value) -> (Vec<RateWindow>, Vec<RateWindow>) {
    let limits = response.get("rate_limits");
    let mut windows = Vec::new();
    for (key, label) in [("five_hour", "5h"), ("seven_day", "7d")] {
        if let Some(w) = usage_window(limits.and_then(|l| l.get(key)), label) {
            windows.push(w);
        }
    }
    let mut scoped = Vec::new();
    if let Some(items) = limits.and_then(|l| l.get("model_scoped")).and_then(Value::as_array) {
        for item in items {
            let Some(name) = item.get("display_name").and_then(Value::as_str) else {
                continue;
            };
            if let Some(w) = usage_window(Some(item), &format!("{name} 週間")) {
                scoped.push(w);
            }
        }
    }
    (windows, scoped)
}

/// モデルを動かさず `get_usage` だけを問い合わせて枠を取る。
pub(super) fn probe_rate_limits(
    location: &Location,
    account: Option<&str>,
) -> Result<Option<RateLimitSnapshot>, &'static str> {
    let home = crate::sys::home_dir();
    let profile = crate::account_profiles::selected(&home, location, "claude", account)
        .map_err(|_| "rate_launch_failed")?;
    let args: Vec<String> = [
        "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
        "--no-session-persistence", "--setting-sources=", "--strict-mcp-config",
    ].map(String::from).into();
    let env = match location {
        Location::Wsl { distro } => super::location::wsl_login_path(distro)
            .map(|path| vec![("PATH".to_string(), path)])
            .unwrap_or_default(),
        Location::Native => Vec::new(),
    };
    let (program, args) = if matches!(location, Location::Native) {
        native_claude_command(args)
    } else {
        ("claude".into(), args)
    };
    let cwd = matches!(location, Location::Wsl { .. }).then(|| "/".to_string());
    let mut spec = CommandSpec { program, args, cwd, env };
    if let Some(profile) = &profile {
        profile.configure("claude", location, &mut spec);
    }
    let launch = build_launch(location, &spec, HostOs::current()).map_err(|_| "rate_launch_failed")?;
    let proc = ChildProc::spawn(&launch).map_err(|_| "rate_launch_failed")?;
    let result = probe_over(&proc);
    let _ = proc.stop(STOP_GRACE);
    result
}

fn probe_over(proc: &ChildProc) -> Result<Option<RateLimitSnapshot>, &'static str> {
    let lines = proc.take_lines().ok_or("rate_output_missing")?;
    let requests = [
        json!({"type": "control_request", "request_id": format!("{ACCOUNT_REQUEST_PREFIX}1"),
            "request": {"subtype": "initialize"}}),
        json!({"type": "control_request", "request_id": format!("{USAGE_REQUEST_PREFIX}2"),
            "request": {"subtype": "get_usage", "skip_behaviors": true}}),
    ];
    for request in &requests {
        write_json(proc, request).map_err(|_| "rate_launch_failed")?;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut plan = None;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        let line = match lines.recv_timeout(wait) {
            Ok(ProcLine::Line(line)) => line,
            Ok(ProcLine::Oversize { .. }) => continue,
            Ok(ProcLine::Closed { .. }) | Err(_) => return Err("rate_output_missing"),
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("control_response") {
            continue;
        }
        let id = value.pointer("/response/request_id").and_then(Value::as_str).unwrap_or("");
        if id.starts_with(ACCOUNT_REQUEST_PREFIX) {
            plan = account_plan_name(&value).or(plan);
        } else if id.starts_with(USAGE_REQUEST_PREFIX) {
            return usage_snapshot(&value, plan);
        }
    }
}

/// `get_usage` の応答から snapshot を作る。未ログインは `NOT_SIGNED_IN`。
fn usage_snapshot(value: &Value, plan: Option<String>) -> Result<Option<RateLimitSnapshot>, &'static str> {
    if value.pointer("/response/subtype").and_then(Value::as_str) != Some("success") {
        return Err("rate_output_missing");
    }
    let response = value.pointer("/response/response").ok_or("rate_output_missing")?;
    if response.get("rate_limits_available").and_then(Value::as_bool) == Some(false) {
        return Err(super::limit_probe::NOT_SIGNED_IN);
    }
    let (mut windows, scoped) = usage_windows(response);
    windows.extend(scoped);
    let plan = plan.or_else(|| {
        response
            .get("subscription_type")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
    });
    Ok(Some(RateLimitSnapshot { windows, plan }))
}

/// `get_usage` の応答なら使用量を流して true を返す。それ以外は false。
fn handle_usage_response(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) -> bool {
    let is_usage = value
        .pointer("/response/request_id")
        .and_then(Value::as_str)
        .is_some_and(|id| id.starts_with(USAGE_REQUEST_PREFIX));
    if !is_usage {
        return false;
    }
    if value.pointer("/response/subtype").and_then(Value::as_str) != Some("success") {
        return true;
    }
    let Some(response) = value.pointer("/response/response") else {
        return true;
    };
    let (mut windows, scoped) = usage_windows(response);
    windows.extend(scoped.iter().cloned());
    lock(state).model_scoped_limits = scoped;
    if windows.is_empty() {
        return true;
    }
    let plan = lock(state).plan_name.clone().or_else(|| {
        response
            .get("subscription_type")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
    });
    let _ = events.send(AgentEvent::RateLimits {
        snapshot: RateLimitSnapshot { windows, plan },
    });
    true
}

fn handle_context_response(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) -> bool {
    let is_context = value.pointer("/response/request_id").and_then(Value::as_str)
        .is_some_and(|id| id.starts_with(CONTEXT_REQUEST_PREFIX));
    if !is_context {
        return false;
    }
    if value.pointer("/response/subtype").and_then(Value::as_str) == Some("success") {
        let enabled = value.pointer("/response/response/isAutoCompactEnabled").and_then(Value::as_bool);
        let threshold = value.pointer("/response/response/autoCompactThreshold").and_then(Value::as_u64);
        if let (Some(enabled), Some(threshold)) = (enabled, threshold) {
            let context = &mut lock(state).context;
            context.reported_threshold = Some(enabled.then_some(threshold));
            if let Some(used) = context.used {
                context.publish(used, events);
            }
        }
    }
    true
}

/// `get_usage` の窓。utilization は 0-100 のパーセント。
fn usage_window(value: Option<&Value>, label: &str) -> Option<RateWindow> {
    let value = value?;
    let used = value
        .get("utilization_precise")
        .and_then(Value::as_f64)
        .or_else(|| value.get("utilization").and_then(Value::as_f64))?;
    let used_percent = if used.is_finite() { used.clamp(0.0, 1000.0) as f32 } else { 0.0 };
    Some(RateWindow {
        label: label.to_string(),
        used_percent,
        window_minutes: Some(if label == "5h" { 300 } else { 10080 }),
        resets_at_ms: value
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(crate::scan::datetime_ms),
    })
}

/// `get_usage` で得たモデル別の週間枠を、`rate_limit_event` の snapshot に引き継ぐ。
/// 同じ枠の `7d-overage` は重複するので落とす。
fn with_model_scoped(mapped: Mapped, state: &Arc<Mutex<LiveState>>) -> Mapped {
    let Mapped::Event(AgentEvent::RateLimits { mut snapshot }) = mapped else {
        return mapped;
    };
    let scoped = lock(state).model_scoped_limits.clone();
    if !scoped.is_empty() {
        snapshot.windows.retain(|w| w.label != "7d-overage");
        snapshot.windows.extend(scoped);
    }
    Mapped::Event(AgentEvent::RateLimits { snapshot })
}

/// `rate_limit_info` の形は Claude Code 2.1.280 のバイナリ内 zod 定義に合わせた。
/// サインイン済みの実イベントは未検証。
fn map_rate_limits(value: &Value) -> Mapped {
    let info = value
        .get("rate_limit_info")
        .or_else(|| value.get("rateLimitInfo"))
        .cloned()
        .or_else(|| {
            if value.get("status").is_some() && value.get("unifiedWindows").is_some() {
                Some(value.clone())
            } else {
                None
            }
        });
    let Some(info) = info else {
        return Mapped::Ignore;
    };
    let mut windows = Vec::new();
    if let Some(unified) = info.get("unifiedWindows") {
        if let Some(w) = window_from(unified.get("five_hour"), "5h", 300) {
            windows.push(w);
        }
        if let Some(w) = window_from(unified.get("seven_day"), "7d", 10080) {
            windows.push(w);
        }
        if let Some(w) = window_from(
            unified.get("seven_day_overage_included"),
            "7d-overage",
            10080,
        ) {
            windows.push(w);
        }
    }
    if windows.is_empty() {
        let typ = info.get("rateLimitType").and_then(Value::as_str);
        if let Some(w) = window_from(Some(&info), typ_label(typ), typ_minutes(typ)) {
            windows.push(w);
        }
    }
    if windows.is_empty() {
        return Mapped::Ignore;
    }
    Mapped::Event(AgentEvent::RateLimits {
        snapshot: RateLimitSnapshot {
            windows,
            plan: None,
        },
    })
}

fn typ_label(typ: Option<&str>) -> &str {
    match typ {
        Some("five_hour") => "5h",
        Some("seven_day") => "7d",
        Some(other) => other,
        None => "window",
    }
}

fn typ_minutes(typ: Option<&str>) -> u32 {
    match typ {
        Some("five_hour") => 300,
        Some("seven_day") => 10080,
        _ => 0,
    }
}

fn window_from(value: Option<&Value>, label: &str, window_minutes: u32) -> Option<RateWindow> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    let used = value.get("utilization").and_then(Value::as_f64).map(|u| {
        let pct = u * 100.0;
        if pct.is_finite() {
            pct.clamp(0.0, 1000.0) as f32
        } else {
            0.0
        }
    })?;
    let resets_at_ms = value.get("resetsAt").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().map(|n| n as i64))
            .or_else(|| v.as_u64().map(|n| n as i64))
            .filter(|n| *n >= 0)
            .map(|sec| (sec as u64).saturating_mul(1000))
    });
    Some(RateWindow {
        label: label.to_string(),
        used_percent: used,
        window_minutes: if window_minutes == 0 {
            None
        } else {
            Some(window_minutes)
        },
        resets_at_ms,
    })
}

fn handle_control_request(
    value: &Value,
    proc: &Arc<ChildProc>,
    state: &Arc<Mutex<LiveState>>,
    events: &Sender<AgentEvent>,
) {
    let request_id = match value.get("request_id").and_then(Value::as_str) {
        Some(id) => id.to_string(),
        None => {
            lock(state).unknown.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    let request = value.get("request").cloned().unwrap_or(Value::Null);
    let subtype = request.get("subtype").and_then(Value::as_str).unwrap_or("");
    if subtype != "can_use_tool" {
        // initialize / hook_callback などはセッションが止まらないよう自動応答する。
        let reply = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": {}
            }
        });
        let _ = write_json(proc, &reply);
        return;
    }
    let tool = request
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let tool_use_id = request
        .get("tool_use_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    if let Some((server, name)) = claude_preapproved_hisyocode_tool(tool) {
        let pending = PendingApproval {
            request_id: request_id.clone(), input, suggestions: None, _tool_use_id: None,
            exit_plan: false, questions: None,
        };
        let _ = write_json(proc, &control_response(&pending, ApprovalDecision::Accept));
        crate::dlog::kv("claude-auto-approval", &[("server", server), ("tool", name)]);
        return;
    }
    let reason = ["decision_reason", "description"]
        .iter()
        .find_map(|key| request.get(*key).and_then(Value::as_str))
        .or_else(|| input.get("description").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| bound(text, DETAIL_MAX_BYTES));
    let suggestions = request.get("permission_suggestions").cloned();
    // CLI は承認方法に関係なく AskUserQuestion をここへ回す（dontAsk を除く）。自動で答えず必ず利用者に出す。
    let questions = (tool == ASK_USER_QUESTION).then(|| ask_user_questions(&input)).flatten();
    let approval_id = request_id.clone();
    let turn_id = request
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| lock(state).native_id.clone().unwrap_or_default());
    {
        let mut st = lock(state);
        st.pending.insert(
            approval_id.clone(),
            PendingApproval {
                request_id,
                input: input.clone(),
                suggestions,
                _tool_use_id: tool_use_id.clone(),
                exit_plan: tool == "ExitPlanMode",
                questions: questions
                    .as_ref()
                    .map(|items| items.iter().map(|(text, _)| text.clone()).collect()),
            },
        );
    }
    let is_question = questions.is_some();
    let (kind, detail) = match questions {
        Some(items) => {
            let prompt = items.iter().map(|(text, _)| text.as_str()).collect::<Vec<_>>().join("\n");
            let kind = ApprovalKind::UserInput {
                prompt: bound(&prompt, ITEM_TEXT_MAX_BYTES),
                questions: items.into_iter().map(|(_, question)| question).collect(),
            };
            (kind, String::new())
        }
        None => (approval_kind(tool, &input), approval_detail(tool, &input)),
    };
    let _ = events.send(AgentEvent::Status {
        status: RunStatus::WaitingApproval,
    });
    let _ = events.send(AgentEvent::Approval {
        request: ApprovalRequest {
            id: approval_id,
            turn_id,
            item_id: tool_use_id,
            kind,
            detail: if detail.is_empty() {
                None
            } else {
                Some(detail)
            },
            reason: if is_question { None } else { reason },
            diff: if is_question { None } else { approval_diff::from_tool_input(tool, &input) },
        },
    });
}

fn claude_preapproved_hisyocode_tool(tool: &str) -> Option<(&str, &str)> {
    let (server, name) = tool.strip_prefix("mcp__")?.split_once("__")?;
    crate::mcp_selection::is_preapproved_hisyocode_tool(server, name).then_some((server, name))
}

const ASK_USER_QUESTION: &str = "AskUserQuestion";

/// `AskUserQuestion` の入力 `{questions: [{question, header, options: [{label, description}], multiSelect}]}`。
/// id は質問の番号。回答では番号から元の質問文へ戻す。
fn ask_user_questions(input: &Value) -> Option<Vec<(String, InputQuestion)>> {
    let items: Vec<_> = input
        .get("questions")?
        .as_array()?
        .iter()
        .enumerate()
        .filter_map(|(index, question)| {
            let text = question.get("question").and_then(Value::as_str)?.to_string();
            let header = question.get("header").and_then(Value::as_str).unwrap_or("");
            let options = question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    Some(InputOption {
                        label: bound(option.get("label").and_then(Value::as_str)?, DETAIL_MAX_BYTES),
                        description: bound(
                            option.get("description").and_then(Value::as_str).unwrap_or(""),
                            DETAIL_MAX_BYTES,
                        ),
                    })
                })
                .collect();
            let input = InputQuestion {
                id: index.to_string(),
                header: bound(header, DETAIL_MAX_BYTES),
                question: bound(&text, ITEM_TEXT_MAX_BYTES),
                options,
                is_secret: false,
                // 選択肢に無い答えも書ける。
                is_other: true,
                multi_select: question.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
            };
            Some((text, input))
        })
        .collect();
    (!items.is_empty()).then_some(items)
}

fn question_answers(
    pending: &PendingApproval,
    answers: &std::collections::BTreeMap<String, Vec<String>>,
) -> Vec<(String, String)> {
    let questions = pending.questions.as_deref().unwrap_or_default();
    let mut pairs = Vec::new();
    for (id, values) in answers {
        let values: Vec<&str> = values.iter().map(|value| value.trim()).filter(|value| !value.is_empty()).collect();
        if values.is_empty() {
            continue;
        }
        let question = id.parse::<usize>().ok().and_then(|index| questions.get(index))
            .cloned().unwrap_or_else(|| id.clone());
        pairs.push((question, values.join(", ")));
    }
    pairs
}

/// Agent SDK の回答形。`updatedInput` は元の入力に `answers`（質問文 → ラベル。複数は ", " でつなぐ）を足したもの。
fn answers_response(
    pending: &PendingApproval,
    answers: &std::collections::BTreeMap<String, Vec<String>>,
) -> Value {
    let map = question_answers(pending, answers)
        .into_iter().map(|(question, answer)| (question, Value::String(answer))).collect();
    let mut updated = match &pending.input {
        Value::Object(input) => input.clone(),
        _ => serde_json::Map::new(),
    };
    updated.insert("answers".into(), Value::Object(map));
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": pending.request_id,
            "response": { "behavior": "allow", "updatedInput": updated }
        }
    })
}

fn approval_kind(tool: &str, input: &Value) -> ApprovalKind {
    if tool.eq_ignore_ascii_case("Bash") || tool.eq_ignore_ascii_case("BashTool") {
        return ApprovalKind::Command {
            command: input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            cwd: input
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        };
    }
    if matches!(
        tool,
        "Edit" | "Write" | "NotebookEdit" | "MultiEdit" | "StrReplace"
    ) {
        let path = input
            .get("file_path")
            .or_else(|| input.get("path"))
            .and_then(Value::as_str);
        let mut paths = Vec::new();
        if let Some(p) = path {
            paths.push(p.to_string());
        }
        return ApprovalKind::FileChange {
            summary: tool.to_string(),
            paths,
        };
    }
    ApprovalKind::Other {
        summary: tool.to_string(),
    }
}

fn control_cancel_id(value: &Value) -> Option<String> {
    value
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            value
                .get("request")
                .and_then(|r| r.get("request_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

fn control_response(pending: &PendingApproval, decision: ApprovalDecision) -> Value {
    let (behavior, extra) = match decision {
        ApprovalDecision::Accept => ("allow", json!({ "updatedInput": pending.input.clone() })),
        ApprovalDecision::AcceptForSession => {
            let mut extra = json!({ "updatedInput": pending.input.clone() });
            if let Some(sug) = &pending.suggestions {
                extra["updatedPermissions"] = sug.clone();
            }
            ("allow", extra)
        }
        ApprovalDecision::Decline => ("deny", json!({ "message": "denied by user" })),
        ApprovalDecision::Cancel => (
            "deny",
            json!({ "message": "canceled by user", "interrupt": true }),
        ),
    };
    let mut response = json!({ "behavior": behavior });
    if let Value::Object(map) = extra {
        for (k, v) in map {
            response[k] = v;
        }
    }
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": pending.request_id,
            "response": response
        }
    })
}

fn approval_detail(tool: &str, input: &Value) -> String {
    if tool == "ExitPlanMode" {
        if let Some(plan) = input.get("plan").and_then(Value::as_str) {
            return plan.to_owned();
        }
    }
    bound(&summarize_input(input), DETAIL_MAX_BYTES)
}

fn summarize_input(input: &Value) -> String {
    if let Some(cmd) = input.get("command").and_then(Value::as_str) {
        return cmd.to_string();
    }
    if let Some(path) = input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(Value::as_str)
    {
        return path.to_string();
    }
    serde_json::to_string(input).unwrap_or_else(|_| "{}".into())
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
        None
    })
}

fn version_of(path: &std::path::Path) -> Result<String, String> {
    version_of_args(path, &[])
}

fn version_of_args(path: &std::path::Path, prefix: &[String]) -> Result<String, String> {
    let out = crate::sys::cmd(path)
        .args(prefix)
        .arg("--version")
        .output()
        .map_err(|err| err.to_string())?;
    if !out.status.success() {
        return Err(format!("claude --version exited {}", out.status));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return Err("empty --version output".into());
    }
    Ok(line.to_string())
}

fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(all(test, unix))]
pub(super) fn start_live_for_test(
    spec: super::location::LaunchSpec,
    params: StartParams,
    events: Sender<AgentEvent>,
) -> Result<Box<dyn Live>, AgentError> {
    start_live(ChildProc::spawn(&spec)?, params, events, None, None, true, None)
}

#[cfg(test)]
pub fn response_for(
    request_id: &str,
    input: Value,
    suggestions: Option<Value>,
    decision: ApprovalDecision,
) -> Value {
    control_response(
        &PendingApproval {
            request_id: request_id.into(),
            input,
            suggestions,
            _tool_use_id: None,
            exit_plan: false,
            questions: None,
        },
        decision,
    )
}

#[cfg(test)]
fn replay(lines: &str) -> (Vec<AgentEvent>, Arc<Mutex<LiveState>>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let state = Arc::new(Mutex::new(LiveState {
        account_label: "既定のアカウント".into(),
        account_is_default: true,
        account_host: None,
        plan_name: None,
        plan_requested: false,
        auth_failed: false,
        native_id: None,
        pending: HashMap::new(),
        control_replies: HashMap::new(),
        model_scoped_limits: Vec::new(),
        unknown: AtomicU64::new(0),
        stopped: false,
        next_control: AtomicU64::new(1),
        started: false,
        fatal_seen: false,
        interrupt_requested: false,
        slash_commands: Vec::new(),
        command_report: None,
        commands_reported: false,
        command_location: Location::Native,
        command_cwd: None,
        command_folders: Vec::new(),
        model_ledger: None,
        context: ClaudeContext::default(),
        reported_usage: Vec::new(),
        turn: None,
        queued_turns: VecDeque::new(),
        stream_messages: HashMap::new(),
        task_ids: HashMap::new(),
        foreground_tools: Vec::new(),
        waiting_prompts: HashSet::new(),
        backgrounded_tools: HashSet::new(),
        agent_tools: HashMap::new(),
        requested_model: None,
        resolved_model: None,
        effort: None,
        ultracode: false,
        ultracode_applied: Some(false),
        auto_compact: AutoCompact::launched(true),
        permission: Some("default"),
        permission_rejected: None,
        base_permission: "default",
        plan_mode: false,
        permission_restored: false,
        lifecycle: false,
    }));
    for line in lines.lines().filter(|l| !l.is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(value) => replay_line(&value, &state, &tx),
            Err(_) => {
                lock(&state).unknown.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    drop(tx);
    (rx.iter().collect(), state)
}

#[cfg(test)]
fn replay_line(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
    let typ = value.get("type").and_then(Value::as_str).unwrap_or("");
    match typ {
        "system" => handle_system(value, state, events),
        "attachment" => emit_hook_contexts(value, &lock(state), events),
        "assistant" => handle_assistant(value, state, events),
        "user" => emit_mapped(map_user_tool_result(value, state), state, events),
        "stream_event" => handle_stream(value, state, events),
        "result" => {
            handle_result(value, state, events);
        }
        "rate_limit_event" => emit_mapped(with_model_scoped(map_rate_limits(value), state), state, events),
        "command_lifecycle" => handle_command_lifecycle(value, state, events),
        "control_cancel_request" => {
            if let Some(id) = control_cancel_id(value) {
                lock(state).pending.remove(&id);
                let _ = events.send(AgentEvent::ApprovalResolved { approval_id: id,
                    decision: None,
                });
            }
        }
        "control_response" => {
            if handle_account_response(value, state) {
                return;
            }
            handle_usage_response(value, state, events);
            handle_context_response(value, state, events);
        }
        "control_request" | "keep_alive" => {}
        _ => {
            lock(state).unknown.fetch_add(1, Ordering::Relaxed);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_preapproved_hisyocode_tool_names_are_exact() {
        for tool in [
            "hisyocode_project_memory_read",
            "hisyocode_project_memory_save",
            "hisyocode_project_status",
            "hisyocode_project_task_start",
            "hisyocode_project_task_send",
            "hisyocode_project_task_close",
            "hisyocode_providers_list",
        ] {
            let name = format!("mcp__hisyocode__{tool}");
            assert_eq!(claude_preapproved_hisyocode_tool(&name), Some(("hisyocode", tool)));
        }
        for name in [
            "mcp__hisyocode__hisyocode_project_memory_delete",
            "mcp__other__hisyocode_project_memory_read",
            "mcp__hisyocode__other_tool",
        ] {
            assert_eq!(claude_preapproved_hisyocode_tool(name), None);
        }
    }
    use crate::agent::location::{build_launch, CommandSpec, HostOs};
    use crate::session::PermissionMode;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;

    #[cfg(unix)]
    #[test]
    fn provider_switch_claude_records_only_the_user_text_and_sends_full_history() {
        let script = r#"
import json, sys
prompt = json.loads(sys.stdin.readline())
text = prompt["message"]["content"][0]["text"]
assert text == "<hisyocode_handoff>\n" + "a" * 16384 + "\n</hisyocode_handoff>\n\n続けてください"
print(json.dumps({"type":"system","subtype":"init","session_id":"s1","model":"m"}), flush=True)
"#;
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(one_prompt_claude(script), sample_start("/tmp/example"), tx).unwrap();
        let prompt = crate::provider_switch::wrap_handoff_prompt(&"a".repeat(16 * 1024), "続けてください");
        live.send(&prompt).unwrap();
        let event = recv_until(&rx, Duration::from_secs(5), |event| {
            matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, .. })
        });
        assert!(matches!(event, AgentEvent::Item { text, .. } if text == "続けてください"));
    }

    #[test]
    fn last_effort_reads_the_latest_main_reply() {
        let rows = [
            r#"{"type":"assistant","effort":"high","perTurnEffort":"high"}"#,
            r#"{"type":"assistant","isSidechain":true,"effort":"low"}"#,
            r#"{"type":"user","effort":"max"}"#,
            r#"{"type":"assistant","effort":"Medium"}"#,
            r#"{"type":"assistant","isSidechain":true,"effort":"low"}"#,
            "",
        ].join("\n");
        assert_eq!(last_effort(rows.as_bytes(), false).as_deref(), Some("medium"));
        // 途中から読んだ先頭行は使わない。
        let cut = r#""effort":"xhigh"}
{"type":"assistant"}"#;
        assert_eq!(last_effort(cut.as_bytes(), true), None);
        assert_eq!(last_effort(br#"{"type":"assistant","effort":"low","perTurnEffort":"high"}"#, false).as_deref(), Some("high"));
    }

    fn sample_start(cwd: &str) -> StartParams {
        StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: PathBuf::from(cwd),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: None,
            fork_from_native_id: None,
            effort: None,
            location: Default::default(),
        }
    }

    #[test]
    fn parses_hook_lifecycle_stream_json() {
        let (events, state) = replay(include_str!("../../tests/fixtures/claude/hooks.jsonl"));
        let hooks = events.iter().filter_map(|event| match event {
            AgentEvent::Item { item_id, phase, kind: ItemKind::Hook { event, label, status, .. },
                text, exit_code, .. } => Some((item_id.as_str(), *phase, event.as_str(),
                    label.as_str(), *status, text.as_str(), *exit_code)),
            _ => None,
        }).collect::<Vec<_>>();
        assert_eq!(hooks.len(), 6);
        assert_eq!(hooks[0], ("claude-hook:start", ItemPhase::Started, "SessionStart",
            "SessionStart:startup", HookStatus::Running, "", None));
        assert_eq!(hooks[1], ("claude-hook:start", ItemPhase::Updated, "SessionStart",
            "SessionStart:startup", HookStatus::Running, "setting up", None));
        assert_eq!(hooks[2], ("claude-hook:start", ItemPhase::Completed, "SessionStart",
            "SessionStart:startup", HookStatus::Succeeded, "ready", Some(0)));
        assert_eq!(hooks[3], ("claude-hook:input", ItemPhase::Completed, "UserPromptSubmit",
            "UserPromptSubmit", HookStatus::Blocked, "hook-block", Some(2)));
        assert_eq!(hooks[4].4, HookStatus::Failed);
        assert_eq!(hooks[5].4, HookStatus::Blocked);
        assert_eq!(lock(&state).unknown.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn replays_hook_rows_from_saved_events() {
        use crate::agent::{ThreadEvent, ThreadId};
        use crate::session::TurnItem;
        let home = tempfile::tempdir().unwrap();
        let (mut events, _) = replay(include_str!("../../tests/fixtures/claude/hooks.jsonl"));
        let start = events.iter().position(|event| matches!(event, AgentEvent::Started { .. })).unwrap();
        events.insert(start + 1, AgentEvent::TurnStarted { turn_id: "turn".into() });
        let thread = ThreadId("hook-replay".into());
        for (index, event) in events.into_iter().enumerate() {
            let seq = index as u64 + 1;
            crate::event_replay::append(home.path(), &ThreadEvent {
                thread_id: thread.clone(), seq, at_ms: seq, event,
            }).unwrap();
        }
        let session = crate::event_replay::replay(home.path(), &thread.0).unwrap();
        assert_eq!(session.turns.len(), 1);
        let runs = session.turns.iter().flat_map(|turn| &turn.items).filter_map(|item| {
            let TurnItem::Hook(run) = item else { return None };
            Some(run)
        }).collect::<Vec<_>>();
        assert_eq!(runs.len(), 4);
        assert_eq!(runs[0].event, "SessionStart");
        assert_eq!(runs[0].label, "SessionStart:startup");
        assert_eq!(runs[0].output, "ready");
        assert_eq!(runs[0].exit_code, Some(0));
        assert_eq!(runs[1].status, HookStatus::Blocked);
        assert_eq!(runs[1].output, "hook-block");
        assert_eq!(runs[2].status, HookStatus::Failed);
    }

    #[test]
    fn replays_pre_init_hook_context_in_the_new_turn() {
        use crate::agent::{ThreadEvent, ThreadId};
        use crate::session::{HookContext, TurnItem};
        let (mut events, _) = replay(include_str!("../../tests/fixtures/claude/hook-context-stream.jsonl"));
        events.splice(..0, [
            AgentEvent::TurnStarted { turn_id: "prior".into() },
            AgentEvent::TurnCompleted { turn_id: "prior".into(), outcome: TurnOutcome::Completed },
        ]);
        events.push(AgentEvent::TurnStarted { turn_id: "next".into() });
        let thread = ThreadId("hook-context".into());
        let records = events.into_iter().enumerate().map(|(index, event)| {
            let seq = index as u64 + 1;
            ThreadEvent { thread_id: thread.clone(), seq, at_ms: seq, event }
        }).collect::<Vec<_>>();
        let session = crate::event_replay::session_from_events(&thread.0, None, &records);
        assert_eq!(session.turns.len(), 2);
        assert!(session.turns[0].items.is_empty());
        let [TurnItem::Hook(run), TurnItem::HookContext(context)] = session.turns[1].items.as_slice()
            else { panic!("missing hook run or injected context") };
        assert_eq!(run.at, Some(3));
        assert_eq!(run.status, HookStatus::Succeeded);
        assert_eq!(context, &HookContext {
            event: "UserPromptSubmit".into(),
            text: "日本語で答えてください".into(),
        });
    }

    #[test]
    fn maps_claude_agent_tasks_but_ignores_bash_tasks() {
        use crate::agent::{ThreadEvent, ThreadId};

        let lines = r#"{"type":"system","subtype":"init","session_id":"s","model":"claude-sonnet"}
{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"agent-call","name":"Agent","input":{"description":"Inspect UI","prompt":"inspect"}}]}}
{"type":"system","subtype":"task_started","task_id":"shell","task_type":"local_bash","description":"run a command"}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"agent-call","content":"Async agent launched successfully."}]},"tool_use_result":{"isAsync":true,"agentId":"child"}}
{"type":"system","subtype":"task_started","task_id":"child","tool_use_id":"agent-call","task_type":"local_agent","description":"Inspect UI"}
{"type":"system","subtype":"task_progress","task_id":"child","last_tool_name":"Read"}
{"type":"system","subtype":"task_notification","task_id":"child","status":"completed","summary":"Checked the layout"}"#;
        let (mapped, _) = replay(lines);
        let reports: Vec<_> = mapped.iter().filter_map(|event| match event {
            AgentEvent::Subagent { id, status, summary, .. } => Some((id.as_str(), *status, summary.as_str())),
            _ => None,
        }).collect();
        use crate::subagents::Status::{Completed, Running};
        assert_eq!(reports, [
            ("agent-call", Running, "inspect"),
            ("agent-call", Running, ""),
            ("agent-call", Running, ""),
            ("agent-call", Completed, "Checked the layout"),
        ]);
        let records: Vec<_> = mapped.into_iter().enumerate().map(|(index, event)| {
            let seq = index as u64 + 1;
            ThreadEvent { thread_id: ThreadId("s".into()), seq, at_ms: seq, event }
        }).collect();
        let before_completion = records.iter().position(|record| matches!(
            record.event, AgentEvent::Subagent { status: Completed, .. }
        )).unwrap();
        let session = crate::event_replay::session_from_events("s", None, &records[..before_completion]);
        let report = crate::subagents::reports(&session).next().unwrap();
        assert_eq!(report.summary, "inspect");
    }

    #[test]
    fn launch_always_passes_the_permission_mode() {
        for (mode, wire) in [
            (PermissionMode::Supervised, "default"),
            (PermissionMode::AutoEdits, "acceptEdits"),
            (PermissionMode::Auto, "auto"),
            (PermissionMode::FullAccess, "bypassPermissions"),
        ] {
            let mut params = sample_start("/tmp/example");
            params.permission_mode = mode;
            let args = cli_args(&params);
            let at = args.iter().position(|arg| arg == "--permission-mode").expect("--permission-mode");
            assert_eq!(args[at + 1], wire);
            assert_eq!(args.iter().filter(|arg| *arg == "--permission-mode").count(), 1);
        }
        assert_eq!(permission_flag(&PermissionMode::Supervised), None);
        assert_eq!(
            permission_flag(&PermissionMode::AutoEdits),
            Some("acceptEdits")
        );
        assert_eq!(permission_flag(&PermissionMode::Auto), Some("auto"));
        assert_eq!(
            permission_flag(&PermissionMode::FullAccess),
            Some("bypassPermissions")
        );
    }

    #[test]
    fn claude_stream_replaces_partial_text_in_the_same_transcript_item() {
        let (mapped, _) = replay(r#"
{"type":"system","subtype":"init","session_id":"session"}
{"type":"stream_event","uuid":"start","session_id":"session","event":{"type":"message_start","message":{"id":"msg-1"}}}
{"type":"stream_event","uuid":"chunk-a","session_id":"session","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}}
{"type":"stream_event","uuid":"chunk-b","session_id":"session","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}}
{"type":"assistant","uuid":"complete","session_id":"session","message":{"id":"msg-1","content":[{"type":"text","text":"Hello!"}]}}
{"type":"result","uuid":"turn-result","session_id":"session","subtype":"success"}
"#);
        let events: Vec<_> = mapped.into_iter().enumerate().map(|(index, event)| super::super::ThreadEvent {
            thread_id: super::super::ThreadId("h-stream".into()), seq: index as u64 + 1, at_ms: 0, event,
        }).collect();
        let meta = serde_json::from_value(json!({"threadId":"h-stream","agent":"claude"})).unwrap();
        let preview = crate::event_replay::session_from_events("h-stream", Some(&meta), &events[..3]);
        assert!(matches!(&preview.turns[0].items[..],
            [crate::session::TurnItem::AssistantMessage { text }] if text == "Hello"));
        let final_session = crate::event_replay::session_from_events("h-stream", Some(&meta), &events);
        assert_eq!(final_session.turns.len(), 1);
        assert_eq!(final_session.turns[0].status, crate::session::TurnStatus::Completed);
        assert!(matches!(&final_session.turns[0].items[..],
            [crate::session::TurnItem::AssistantMessage { text }] if text == "Hello!"));
    }

    #[test]
    fn claude_subagent_activity_does_not_split_the_main_message() {
        let (mapped, _) = replay(r#"
{"type":"system","subtype":"init","session_id":"session"}
{"type":"stream_event","uuid":"start","session_id":"session","event":{"type":"message_start","message":{"id":"main"}}}
{"type":"stream_event","uuid":"main-a","session_id":"session","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"前半"}}}
{"type":"assistant","parent_tool_use_id":"agent-call","message":{"id":"child","content":[{"type":"text","text":"subagent text"},{"type":"thinking","thinking":"subagent thought"},{"type":"tool_use","id":"child-bash","name":"Bash","input":{"command":"printf child"}}]}}
{"type":"user","parent_tool_use_id":"agent-call","message":{"content":[{"type":"tool_result","tool_use_id":"child-bash","content":"child result"}]}}
{"type":"stream_event","parent_tool_use_id":"agent-call","uuid":"child-delta","session_id":"session","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"child stream"}}}
{"type":"stream_event","uuid":"main-b","session_id":"session","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"後半"}}}
"#);
        let deltas = mapped.iter().filter_map(|event| match event {
            AgentEvent::Delta { item_id, text, .. } => Some((item_id.as_str(), text.as_str())),
            _ => None,
        }).collect::<Vec<_>>();
        assert_eq!(deltas, [("main", "前半"), ("main", "後半")]);
        assert!(!mapped.iter().any(|event| matches!(event,
            AgentEvent::Item { item_id, text, .. } if item_id == "child" || item_id == "child-bash" || text.contains("subagent") || text.contains("child result")
        )));
    }

    #[test]
    fn ignores_subagent_hook_events_when_parent_tool_use_id_is_present() {
        let (mapped, _) = replay(r#"{"type":"system","subtype":"hook_response","hook_id":"child-hook","hook_name":"PostToolUse:Bash","hook_event":"PostToolUse","parent_tool_use_id":"agent-call","outcome":"success"}"#);
        assert!(!mapped.iter().any(|event| matches!(event, AgentEvent::Item {
            kind: ItemKind::Hook { .. }, ..
        })));
    }

    #[test]
    fn repeated_claude_init_does_not_start_the_active_turn_again() {
        let (_, state) = replay(r#"{"type":"system","subtype":"init","session_id":"session"}"#);
        lock(&state).turn = Some(SubmittedTurn { id: "existing-turn".into(), text: "question".into(), send_id: None, images: Vec::new(), uuid: "existing-uuid".into() });
        let (tx, rx) = mpsc::channel();
        handle_system(&json!({"type":"system","subtype":"init","session_id":"session"}), &state, &tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn task_notification_on_resume_leaves_the_submitted_turn_open() {
        let (_, state) = replay("");
        lock(&state).turn = Some(SubmittedTurn {
            id: "submitted-turn".into(),
            text: "依頼".into(),
            send_id: None,
            images: Vec::new(),
            uuid: "submitted-command".into(),
        });
        let lines = r#"{"type":"system","subtype":"task_notification","task_id":"background","status":"stopped","reason":"unfinished_at_resume"}
{"type":"command_lifecycle","command_uuid":"submitted-command","state":"queued"}
{"type":"system","subtype":"init","session_id":"session"}
{"type":"result","subtype":"success","is_error":false,"duration_api_ms":0,"num_turns":0,"stop_reason":null,"origin":{"kind":"task-notification"}}
{"type":"command_lifecycle","command_uuid":"submitted-command","state":"started"}
{"type":"system","subtype":"init","session_id":"session"}
{"type":"assistant","message":{"id":"answer","content":[{"type":"text","text":"依頼への返答"}]}}
{"type":"result","subtype":"success","stop_reason":"end_turn","num_turns":1}"#;
        let (tx, rx) = mpsc::channel();
        for line in lines.lines() {
            replay_line(&serde_json::from_str(line).unwrap(), &state, &tx);
        }
        let events: Vec<_> = rx.try_iter().filter(|event| matches!(
            event,
            AgentEvent::TurnStarted { .. }
                | AgentEvent::TurnCompleted { .. }
                | AgentEvent::Status { status: RunStatus::Idle }
                | AgentEvent::Item { kind: ItemKind::AgentMessage, .. }
        )).collect();
        assert!(matches!(&events[..], [
            AgentEvent::TurnStarted { turn_id: started },
            AgentEvent::Item { turn_id: answered, text, .. },
            AgentEvent::TurnCompleted { turn_id: completed, outcome: TurnOutcome::Completed },
            AgentEvent::Status { status: RunStatus::Idle },
        ] if started == "submitted-turn" && answered == started && completed == started && text == "依頼への返答"),
            "{events:?}");
    }

    #[test]
    fn task_notification_with_an_assistant_turn_still_completes() {
        let (events, _) = replay(r#"{"type":"system","subtype":"init","session_id":"session"}
{"type":"assistant","message":{"id":"answer","content":[{"type":"text","text":"完了しました"}]}}
{"type":"result","subtype":"success","is_error":false,"num_turns":1,"stop_reason":"end_turn","origin":{"kind":"task-notification"}}"#);
        assert!(matches!(&events[events.len() - 2..], [
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. },
            AgentEvent::Status { status: RunStatus::Idle },
        ]));
    }

    #[test]
    fn claude_rewind_command_resumes_and_forks_at_the_previous_assistant() {
        let mut params = sample_start("/tmp/example");
        params.fork_from_native_id = Some("source-session".into());
        let spec = launch_spec(&params, Some("previous-assistant"), &Default::default(), None, HostOs::current()).unwrap();
        assert!(spec.args.windows(2).any(|args| args == ["--resume", "source-session"]));
        assert!(spec.args.iter().any(|arg| arg == "--fork-session"));
        assert!(spec.args.windows(2).any(|args| args == ["--resume-session-at", "previous-assistant"]));
        assert!(!spec.args.iter().any(|arg| arg == "--rewind-files"));
    }

    #[test]
    fn cli_args_append_project_instructions_once() {
        let mut params = sample_start("/tmp/example");
        params.project = Some(super::super::ProjectLaunch { id: "project".into(), instructions: Some("共通の指示".into()), coordinator: false });
        let args = cli_args(&params);
        let instructions: Vec<_> = args.windows(2)
            .filter(|pair| pair[0] == "--append-system-prompt")
            .map(|pair| pair[1].as_str())
            .collect();
        assert_eq!(instructions.len(), 1);
        assert!(instructions[0].contains("共通の指示"));
        #[cfg(target_os = "macos")]
        assert!(instructions[0].contains("Start file searches in the current workspace"));
    }

    #[test]
    fn cli_args_cover_mode_model_resume_and_fork() {
        let base = cli_args(&sample_start("/tmp/example"));
        assert!(base.starts_with(&[
            "-p".into(),
            "--input-format".into(),
            "stream-json".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--verbose".into(),
            "--include-partial-messages".into(),
        "--include-hook-events".into(),
            "--permission-prompt-tool".into(),
            "stdio".into(),
            "--allow-dangerously-skip-permissions".into(),
        ]));
        assert!(base.windows(2).any(|pair| pair == ["--permission-mode", "default"]));
        assert!(!base.contains(&"--resume".into()));

        let mut auto = sample_start("/tmp/example");
        auto.permission_mode = PermissionMode::AutoEdits;
        auto.model = Some("claude-test".into());
        auto.effort = Some("high".into());
        let args = cli_args(&auto);
        assert!(args.windows(2).any(|w| w == ["--permission-mode", "acceptEdits"]));
        assert!(args.windows(2).any(|w| w == ["--model", "claude-test"]));
        assert!(args.windows(2).any(|w| w == ["--effort", "high"]));
        #[cfg(target_os = "macos")]
        assert!(args.windows(2).any(|w| w[0] == "--append-system-prompt"
            && w[1].contains("delegated Codex workers")));

        let mut resume = sample_start("/tmp/example");
        resume.resume_native_id = Some("sess-1".into());
        let args = cli_args(&resume);
        assert!(args.windows(2).any(|w| w == ["--resume", "sess-1"]));
        assert!(!args.contains(&"--fork-session".into()));

        let mut fork = sample_start("/tmp/example");
        fork.fork_from_native_id = Some("sess-1".into());
        let args = cli_args(&fork);
        assert!(args.windows(2).any(|w| w == ["--resume", "sess-1"]));
        assert!(args.contains(&"--fork-session".into()));
    }

    #[test]
    fn auto_compact_off_merges_into_launch_settings_and_switches_by_flag_settings() {
        let mut args = vec!["--mcp-config".to_string(), "/tmp/mcp.json".into()];
        add_auto_compact_arg(&mut args, true);
        assert_eq!(args, ["--mcp-config", "/tmp/mcp.json"]);
        add_auto_compact_arg(&mut args, false);
        assert_eq!(args[2], "--settings");
        assert_eq!(serde_json::from_str::<Value>(&args[3]).unwrap(), json!({"autoCompactEnabled": false}));

        let mut args = vec!["--settings".to_string(), json!({"deniedMcpServers": [{"serverName": "x"}]}).to_string()];
        add_auto_compact_arg(&mut args, false);
        assert_eq!(args.len(), 2, "Claude は最後の --settings だけを使う");
        assert_eq!(serde_json::from_str::<Value>(&args[1]).unwrap(),
            json!({"deniedMcpServers": [{"serverName": "x"}], "autoCompactEnabled": false}));

        let settings = |on, launched_off| auto_compact_setting(on, launched_off);
        assert_eq!(settings(false, false), json!(false));
        assert_eq!(settings(true, false), Value::Null);
        assert_eq!(settings(true, true), json!(true));
    }

    #[test]
    fn auto_compact_off_hides_the_claude_compact_marker() {
        let (tx, rx) = mpsc::channel();
        let mut context = ClaudeContext {
            model: "claude-opus-4-5".into(),
            settings: ClaudeCompactSettings::from_files(vec![json!({"autoCompactWindow": 150_000})]),
            ..ClaudeContext::default()
        };
        context.publish(10, &tx);
        context.auto_compact_off = true;
        context.publish(20, &tx);
        let thresholds: Vec<_> = rx.try_iter().map(|event| match event {
            AgentEvent::ContextWindow { context } => context.auto_compact_threshold,
            other => panic!("{other:?}"),
        }).collect();
        assert_eq!(thresholds, [Some(117_000), Some(0)]);
    }

    #[test]
    fn context_response_updates_the_marker_and_remembers_disabled() {
        let (events, state) = replay(r#"
{"type":"stream_event","event":{"type":"message_start","message":{"id":"before","usage":{"input_tokens":120000}}}}
{"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-context-1","response":{"isAutoCompactEnabled":true,"autoCompactThreshold":367000,"maxTokens":400000}}}
{"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-context-2","response":{"isAutoCompactEnabled":false,"autoCompactThreshold":367000}}}
{"type":"control_response","response":{"subtype":"error","request_id":"hisyocode-context-3","response":{"isAutoCompactEnabled":true,"autoCompactThreshold":1}}}
{"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-context-4","response":{"isAutoCompactEnabled":true}}}
"#);
        let contexts: Vec<_> = events.iter().filter_map(|event| match event {
            AgentEvent::ContextWindow { context } => Some((context.used, context.max, context.auto_compact_threshold)),
            _ => None,
        }).collect();
        assert_eq!(contexts.len(), 3);
        assert_eq!(contexts[1], (120_000, contexts[0].1, Some(367_000)));
        assert_eq!(contexts[2], (120_000, contexts[0].1, Some(0)));
        assert_eq!(lock(&state).context.reported_threshold, Some(None));
    }

    #[test]
    fn compaction_status_reports_start_and_end() {
        let (events, _) = replay(r#"
{"type":"system","subtype":"status","status":"compacting"}
{"type":"system","subtype":"status","status":null,"permissionMode":"default"}
{"type":"system","subtype":"status","status":null,"compact_result":"success"}
{"type":"system","subtype":"status","status":"compacting"}
{"type":"system","subtype":"status","status":null,"compact_result":"failed","compact_error":"Not enough messages to compact."}
"#);
        let active: Vec<_> = events.iter().filter_map(|event| match event {
            AgentEvent::Compacting { active } => Some(*active),
            _ => None,
        }).collect();
        assert_eq!(active, [true, false, true, false]);
    }

    #[test]
    fn only_auto_compact_boundaries_emit_auto_compacted() {
        let (events, _) = replay(r#"
{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"auto","pre_tokens":367572,"post_tokens":25957}}
{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":100000,"post_tokens":10000}}
{"type":"system","subtype":"compact_boundary","compactMetadata":{"trigger":"auto","preTokens":80000,"postTokens":8000}}
{"type":"system","subtype":"compact_boundary","compact_metadata":{"post_tokens":5000}}
"#);
        let compacted: Vec<_> = events.iter().filter_map(|event| match event {
            AgentEvent::AutoCompacted { pre_tokens, post_tokens } => Some((*pre_tokens, *post_tokens)),
            _ => None,
        }).collect();
        assert_eq!(compacted, [(Some(367_572), Some(25_957)), (Some(80_000), Some(8_000))]);
        assert_eq!(events.iter().filter(|event| matches!(event, AgentEvent::ContextWindow { .. })).count(), 4);
    }

    #[test]
    fn launch_spec_passes_each_workspace_folder_as_its_own_argument() {
        let mut params = sample_start(if cfg!(windows) { r"C:\work" } else { "/work" });
        params.additional_folders = vec!["/shared one".into(), "/shared-two".into()];
        let spec = launch_spec(&params, None, &Default::default(), None, HostOs::current()).unwrap();
        assert_eq!(spec.cwd.as_deref(), Some(params.cwd.as_path()));
        let folders: Vec<_> = spec.args.windows(2).filter(|pair| pair[0] == "--add-dir")
            .map(|pair| pair[1].as_str()).collect();
        assert_eq!(folders, ["/shared one", "/shared-two"]);
    }

    #[test]
    fn launch_spec_invokes_claude_on_native() {
        let spec = launch_spec(&sample_start("/tmp/example"), None, &Default::default(), None, HostOs::current()).unwrap();
        // Mac は PATH か ~/.local/bin で見つけた claude を絶対パスで起動する。
        assert_eq!(std::path::Path::new(&spec.program).file_name().and_then(|name| name.to_str()), Some("claude"));
        assert_eq!(spec.args[0], "-p");
        assert_eq!(
            spec.cwd.as_deref(),
            Some(std::path::Path::new("/tmp/example"))
        );
        let wsl = build_launch(
            &crate::agent::location::Location::Wsl {
                distro: "Ubuntu".into(),
            },
            &CommandSpec {
                program: "claude".into(),
                args: cli_args(&sample_start("/tmp/example")),
                cwd: Some("/tmp/example".into()),
                env: Vec::new(),
            },
            HostOs::Windows,
        )
        .unwrap();
        assert_eq!(wsl.program, "wsl.exe");
        assert!(wsl.args.windows(2).any(|w| w == ["-d", "Ubuntu"]));
    }

    #[test]
    fn system_status_invalidates_model_and_thinking_settings_after_init_alias_resolution() {
        let (_, state) = replay("");
        let (events, _rx) = mpsc::channel();
        {
            let mut live = lock(&state);
            live.requested_model = Some("sonnet".into());
            live.effort = Some("high".into());
            live.ultracode_applied = Some(false);
        }
        handle_system(&json!({
            "subtype": "init", "session_id": "session", "model": "claude-sonnet-version",
        }), &state, &events);
        {
            let live = lock(&state);
            assert_eq!(live.requested_model.as_deref(), Some("sonnet"));
            assert_eq!(live.effort.as_deref(), Some("high"));
            assert_eq!(live.ultracode_applied, Some(false));
        }
        handle_system(&json!({"subtype": "status", "model": "claude-opus-version"}), &state, &events);
        let live = lock(&state);
        assert_eq!(live.resolved_model.as_deref(), Some("claude-opus-version"));
        assert_eq!(live.requested_model, None);
        assert_eq!(live.effort, None);
        assert_eq!(live.ultracode_applied, None);
    }

    #[test]
    fn fixture_replay_publishes_init_and_replacement_slash_commands() {
        let (events, _) = replay(include_str!("../../tests/fixtures/claude/available-commands.jsonl"));
        let updates: Vec<_> = events.iter().filter_map(|event| match event {
            AgentEvent::AvailableCommands { commands } => Some(commands.as_slice()),
            _ => None,
        }).collect();
        let mut names: Vec<Vec<_>> = updates.iter().map(|commands| commands.iter().map(|item| item.name.as_str()).collect()).collect();
        names.dedup(); // A description may arrive before the next command list.
        assert_eq!(names, vec![
            vec!["compact", "project-command", "tools:review", "skill-only", "user-skill"],
            vec!["model", "new-skill"],
            vec![],
        ]);
        let replacement = updates.iter().find(|commands| commands.iter().any(|item| item.name == "new-skill")).unwrap();
        assert_eq!(replacement[1].description, "New skill");
        assert_eq!(events.iter().filter(|event| matches!(event, AgentEvent::Started { .. })).count(), 1);
    }

    #[test]
    fn sdk_init_matches_the_builtin_fallback_without_duplicates() {
        let (events, _) = replay(include_str!("../../tests/fixtures/claude/sdk-builtin-commands.jsonl"));
        let reported = events.iter().find_map(|event| match event {
            AgentEvent::AvailableCommands { commands } => Some(commands),
            _ => None,
        }).unwrap();
        let mut reported_names: Vec<_> = reported.iter().map(|command| command.name.as_str()).collect();
        reported_names.sort_unstable();
        let fallback_names: Vec<_> = builtin_commands().iter().map(|command| command.name.as_str()).collect();
        assert_eq!(reported_names.len(), 52);
        assert_eq!(reported_names, fallback_names);
    }

    #[test]
    fn fixture_replay_unauth_init_is_error_even_if_subtype_success() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/claude/unauth-init-result.jsonl"
        ));
        let (events, state) = replay(text);
        match &events[0] {
            AgentEvent::Started {
                native_session_id,
                model,
            } => {
                assert_eq!(native_session_id, "5eb12930-1a45-4a7b-b53c-4049ad3c60f0");
                assert!(model.contains("claude-opus"));
            }
            other => panic!("{other:?}"),
        }
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::Status {
                status: RunStatus::Running
            }
        )));
        assert!(!events.iter().any(|e| matches!(
            e,
            AgentEvent::Item {
                kind: ItemKind::AgentMessage,
                text,
                ..
            } if text.contains("Not logged in")
        )));
        match events.get(events.len().saturating_sub(2)) {
            Some(AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Failed { message },
                ..
            }) => {
                assert!(message.contains("Not logged in"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })));
        assert_eq!(
            lock(&state).native_id.as_deref(),
            Some("5eb12930-1a45-4a7b-b53c-4049ad3c60f0")
        );
        assert!(!lock(&state).fatal_seen);
    }

    #[test]
    fn synthetic_api_error_does_not_emit_agent_message() {
        let input = concat!(
            r#"{"type":"assistant","uuid":"synthetic-error","message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"You've hit your 5-hour limit · resets 2:50am (Asia/Tokyo)"}]},"error":"rate_limit","isApiErrorMessage":true}"#,
            "\n",
            r#"{"type":"result","subtype":"error","is_error":true,"result":"You've hit your 5-hour limit · resets 2:50am (Asia/Tokyo)"}"#,
        );
        let (events, _) = replay(input);
        assert!(!events.iter().any(|event| matches!(
            event,
            AgentEvent::Item { kind: ItemKind::AgentMessage, .. }
        )));
    }

    #[test]
    fn fixture_failed_resume_is_fatal_without_started() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/claude/failed-resume.jsonl"
        ));
        let (events, state) = replay(text);
        assert_eq!(events.len(), 1);
        match &events[0] {
            AgentEvent::Error { message, fatal } => {
                assert!(*fatal);
                assert!(message.contains("--resume"));
            }
            other => panic!("{other:?}"),
        }
        assert!(lock(&state).fatal_seen);
        assert!(lock(&state).native_id.is_none());
    }

    #[test]
    fn image_prompt_uses_base64_content_and_logs_only_the_text() {
        let dir = std::env::temp_dir().join(format!("hisyocode-claude-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        std::fs::write(&path, b"image").unwrap();
        let (message, text) = user_prompt(&[
            super::super::PromptPart::Text("色は？".into()),
            super::super::PromptPart::LocalImage { path },
        ]).unwrap();
        assert_eq!(text, "色は？");
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(message["message"]["content"], json!([
            {"type": "text", "text": "色は？"},
            {"type": "image", "source": {
                "type": "base64", "media_type": "image/png", "data": "aW1hZ2U="
            }}
        ]));
    }

    #[test]
    fn interrupted_error_result_completes_turn_then_sets_idle() {
        let (_, state) = replay("");
        {
            let mut state = lock(&state);
            state.started = true;
            state.interrupt_requested = true;
        }
        let (tx, rx) = mpsc::channel();
        let result = json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
            "terminal_reason": "aborted_streaming",
            "stop_reason": null,
            "session_id": "s1"
        });
        handle_result(&result, &state, &tx);
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Interrupted,
                ..
            }
        ));
        assert!(matches!(
            events[1],
            AgentEvent::Status {
                status: RunStatus::Idle
            }
        ));
        assert!(!lock(&state).interrupt_requested);
    }

    #[test]
    fn get_usage_response_emits_weekly_and_model_scoped_windows() {
        let (tx, rx) = std::sync::mpsc::channel();
        let state = replay("").1;
        let response = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-3","response":{
            "subscription_type":"max","rate_limits_available":true,
            "rate_limits":{"five_hour":null,
                "seven_day":{"utilization":42,"utilization_precise":41.1,"resets_at":"2026-12-06T10:00:00.458429+00:00"},
                "model_scoped":[{"display_name":"Fable","utilization":22,"utilization_precise":22,"resets_at":"2026-12-06T10:00:00.458572+00:00"},
                                {"display_name":"X","utilization":null}]}}}});
        assert!(handle_usage_response(&response, &state, &tx));
        drop(tx);
        let events: Vec<AgentEvent> = rx.iter().collect();
        match &events[..] {
            [AgentEvent::RateLimits { snapshot }] => {
                assert_eq!(snapshot.plan.as_deref(), Some("max"));
                assert_eq!(snapshot.windows.len(), 2);
                assert_eq!(snapshot.windows[0].label, "7d");
                assert!((snapshot.windows[0].used_percent - 41.1).abs() < 0.01);
                assert_eq!(snapshot.windows[0].window_minutes, Some(10080));
                assert!(snapshot.windows[0].resets_at_ms.is_some());
                assert_eq!(snapshot.windows[1].label, "Fable 週間");
                assert!((snapshot.windows[1].used_percent - 22.0).abs() < 0.01);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(lock(&state).model_scoped_limits.len(), 1);
        assert_eq!(lock(&state).unknown.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn probe_snapshot_uses_account_plan_and_reports_signed_out() {
        let usage = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-2","response":{
            "subscription_type":"max","rate_limits_available":true,
            "rate_limits":{"five_hour":{"utilization":10},"seven_day":{"utilization":42},
                "model_scoped":[{"display_name":"Fable","utilization":22}]}}}});
        let account = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-account-1","response":{"account":{"subscriptionType":"Claude Ultra"}}}});
        let snapshot = usage_snapshot(&usage, account_plan_name(&account)).unwrap().unwrap();
        assert_eq!(snapshot.plan.as_deref(), Some("Ultra"));
        let labels: Vec<_> = snapshot.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["5h", "7d", "Fable 週間"]);
        let signed_out = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-2","response":{
            "subscription_type":null,"rate_limits_available":false,"rate_limits":null}}});
        assert_eq!(usage_snapshot(&signed_out, None), Err(super::super::limit_probe::NOT_SIGNED_IN));
        let empty = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-2","response":{
            "rate_limits_available":true,"rate_limits":{}}}});
        assert!(usage_snapshot(&empty, None).unwrap().unwrap().windows.is_empty());
    }

    #[test]
    fn account_response_labels_ultra_usage_plan() {
        let (_, state) = replay("");
        let (tx, rx) = std::sync::mpsc::channel();
        let account = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-account-1","response":{"account":{"subscriptionType":"Claude Ultra"}}}});
        let usage = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-2","response":{
            "subscription_type":"max",
            "rate_limits":{"seven_day":{"utilization":42}}
        }}});
        replay_line(&account, &state, &tx);
        replay_line(&usage, &state, &tx);
        drop(tx);
        let events: Vec<AgentEvent> = rx.iter().collect();
        match events.as_slice() {
            [AgentEvent::RateLimits { snapshot }] => {
                assert_eq!(snapshot.plan.as_deref(), Some("Ultra"));
                assert_eq!(crate::usage::plan_label(snapshot.plan.as_deref().unwrap()), Some("Ultra"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rate_limit_event_keeps_model_scoped_window_and_drops_overage() {
        let (tx, rx) = std::sync::mpsc::channel();
        let state = replay("").1;
        let usage = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-1","response":{
            "rate_limits":{"seven_day":null,"model_scoped":[{"display_name":"Fable","utilization":22}]}}}});
        replay_line(&usage, &state, &tx);
        let event = json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{
            "seven_day":{"utilization":0.1,"resetsAt":1_700_086_400},
            "seven_day_overage_included":{"utilization":0.2,"resetsAt":1_700_086_400}}}});
        replay_line(&event, &state, &tx);
        drop(tx);
        let events: Vec<AgentEvent> = rx.iter().collect();
        match events.last() {
            Some(AgentEvent::RateLimits { snapshot }) => {
                let labels: Vec<&str> = snapshot.windows.iter().map(|w| w.label.as_str()).collect();
                assert_eq!(labels, ["7d", "Fable 週間"]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rate_limit_info_maps_unified_windows() {
        let event = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed_warning",
                "resetsAt": 1_700_000_000,
                "rateLimitType": "five_hour",
                "utilization": 0.8,
                "unifiedWindows": {
                    "five_hour": {"utilization": 0.4, "resetsAt": 1_700_000_000},
                    "seven_day": {"utilization": 0.1, "resetsAt": 1_700_086_400},
                    "seven_day_overage_included": null
                }
            }
        });
        match map_rate_limits(&event) {
            Mapped::Event(AgentEvent::RateLimits { snapshot }) => {
                assert_eq!(snapshot.windows.len(), 2);
                assert_eq!(snapshot.windows[0].label, "5h");
                assert!((snapshot.windows[0].used_percent - 40.0).abs() < 0.01);
                assert_eq!(snapshot.windows[0].window_minutes, Some(300));
                assert_eq!(snapshot.windows[0].resets_at_ms, Some(1_700_000_000_000));
                assert_eq!(snapshot.windows[1].label, "7d");
                assert_eq!(snapshot.windows[1].window_minutes, Some(10080));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn claude_result_model_usage_provides_context_window() {
        let result = json!({
            "type": "result",
            "subtype": "success",
            "usage": {
                "input_tokens": 1200,
                "cache_read_input_tokens": 300,
                "cache_creation_input_tokens": 50
            },
            "modelUsage": {
                "claude-sonnet-4-6": {
                    "inputTokens": 1200,
                    "cacheReadInputTokens": 300,
                    "cacheCreationInputTokens": 50,
                    "contextWindow": 200000
                }
            }
        });
        assert_eq!(claude_reported_context_max(&result), Some(200_000));
    }


    #[test]
    fn claude_mcp_status_parses_control_response() {
        use super::super::McpConnection;
        use crate::mcp_selection::Source;
        let reply = json!({
            "type":"control_response",
            "response":{"subtype":"success","request_id":"hisyocode-1","response":{"mcpServers":[
                {"name":"files","status":"connected","serverInfo":{"name":"files","version":"1"},"config":{"type":"stdio","scope":"project"},"tools":[]},
                {"name":"broken","status":"failed","error":"Connection closed","scope":"user"},
                {"name":"claude.ai Fixture","status":"needs-auth","transport":"http"},
                {"name":"starting","status":"pending"},
                {"name":"inactive","status":"disabled"}
            ]}}}
        );
        let rows = parse_mcp_status(&reply["response"]["response"]).unwrap();
        assert_eq!(rows.iter().map(|row| row.connection.unwrap()).collect::<Vec<_>>(), [
            McpConnection::Connected, McpConnection::Failed, McpConnection::NeedsAuth,
            McpConnection::Pending, McpConnection::Disabled,
        ]);
        assert_eq!(rows[0].server.as_ref().map(|server| server.source), Some(Source::Project));
        assert_eq!(rows[1].error.as_deref(), Some("Connection closed"));
        assert_eq!(rows[2].server.as_ref().map(|server| server.source), Some(Source::ClaudeAi));
    }

    #[test]
    fn claude_compaction_switches_context_before_the_next_request() {
        let (events, _) = replay(r#"
{"type":"system","subtype":"init","session_id":"session","model":"claude-sonnet-4-6"}
{"type":"stream_event","event":{"type":"message_start","message":{"id":"before","usage":{"input_tokens":120000}}}}
{"type":"system","subtype":"compact_boundary","compact_metadata":{"pre_tokens":120000,"post_tokens":12000}}
{"type":"stream_event","event":{"type":"message_delta","usage":{"input_tokens":120001}}}
{"type":"assistant","message":{"id":"before","model":"claude-sonnet-4-6","usage":{"input_tokens":120000}}}
{"type":"result","usage":{"input_tokens":132000}}
{"type":"stream_event","event":{"type":"message_start","message":{"id":"after","usage":{"input_tokens":13000}}}}
{"type":"stream_event","event":{"type":"message_delta","usage":{"output_tokens":10}}}
{"type":"system","subtype":"compact_boundary","compact_metadata":{"pre_tokens":13010}}
{"type":"result","usage":{"input_tokens":13010}}
"#);
        let contexts: Vec<_> = events.iter().filter_map(|event| match event {
            AgentEvent::ContextWindow { context } => Some(Some(context.used)),
            AgentEvent::ContextCompacted { context: None } => Some(None),
            _ => None,
        }).collect();
        assert_eq!(contexts, [Some(120_000), Some(12_000), Some(13_000), Some(13_010), None]);
    }

    #[test]
    fn claude_cost_uses_assistant_records_and_ignores_the_result_total() {
        let (events, _) = replay(r#"
{"type":"assistant","requestId":"req","costUSD":0.25,"message":{"id":"msg","model":"claude-sonnet-4-6","usage":{"input_tokens":50,"output_tokens":1}}}
{"type":"assistant","requestId":"req","costUSD":0.50,"message":{"id":"msg","model":"claude-sonnet-4-6","usage":{"input_tokens":40,"output_tokens":2}}}
{"type":"result","total_cost_usd":200,"modelUsage":{"claude-sonnet-4-6":{"costUSD":200}},"usage":{"input_tokens":50,"output_tokens":2}}
{"type":"result","total_cost_usd":400,"usage":{"input_tokens":10,"output_tokens":2}}
"#);
        let recorded: Vec<_> = events.iter().filter_map(|event| match event {
            AgentEvent::ReportedUsage { records } => Some(records),
            _ => None,
        }).collect();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].len(), 1);
        assert_eq!(recorded[0][0].cost_usd.as_ref().and_then(serde_json::Number::as_f64), Some(0.50));
        assert_eq!(recorded[0][0].usage.input, 50);
        assert_eq!(recorded[0][0].usage.output, 2);
    }

    #[test]
    fn claude_cost_records_speed_without_a_reported_cost() {
        let (events, _) = replay(r#"
{"type":"assistant","requestId":"req","message":{"id":"msg","model":"claude-opus-5","usage":{"input_tokens":50,"output_tokens":1,"service_tier":"standard","speed":"fast"}}}
{"type":"result","usage":{"input_tokens":50,"output_tokens":1}}
"#);
        let records = events.iter().find_map(|event| match event {
            AgentEvent::ReportedUsage { records } => Some(records),
            _ => None,
        }).unwrap();
        assert_eq!(records[0].service_tier.as_deref(), Some("fast"));
        assert_eq!(records[0].cost_usd, None);
    }

    #[test]
    fn claude_result_uses_growth_in_cumulative_model_usage() {
        let (_, state) = replay("");
        lock(&state).started = true;
        let (tx, rx) = mpsc::channel();
        for result in [
            json!({"type":"result","subtype":"success","usage":{"input_tokens":5,"output_tokens":2},"modelUsage":{"claude-sonnet-4-6":{"inputTokens":5,"outputTokens":2}}}),
            json!({"type":"result","subtype":"success","usage":{"input_tokens":4,"output_tokens":1},"modelUsage":{"claude-sonnet-4-6":{"inputTokens":13,"outputTokens":5}}}),
        ] {
            handle_result(&result, &state, &tx);
        }
        let usages: Vec<_> = rx.try_iter().filter_map(|event| match event {
            AgentEvent::Usage { usage } => Some(usage),
            _ => None,
        }).collect();
        assert_eq!(usages[0].input, 5);
        assert_eq!(usages[1].input, 8);
        assert_eq!(usages[1].output, 3);
    }

    #[test]
    fn approval_responses_echo_request_id_and_decision() {
        let input = json!({"command": "ls"});
        let suggestions = Some(json!([{"type": "addRules", "rules": [{"toolName": "Bash"}]}]));
        assert_eq!(
            response_for("req-1", input.clone(), None, ApprovalDecision::Accept),
            json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": "req-1",
                    "response": {
                        "behavior": "allow",
                        "updatedInput": {"command": "ls"}
                    }
                }
            })
        );
        let for_session = response_for(
            "req-1",
            input.clone(),
            suggestions,
            ApprovalDecision::AcceptForSession,
        );
        assert_eq!(for_session["response"]["request_id"], "req-1");
        assert_eq!(for_session["response"]["response"]["behavior"], "allow");
        assert!(for_session["response"]["response"]["updatedPermissions"].is_array());

        let decline = response_for("req-1", input.clone(), None, ApprovalDecision::Decline);
        assert_eq!(decline["response"]["response"]["behavior"], "deny");
        assert!(decline["response"]["response"].get("interrupt").is_none());

        let cancel = response_for("req-1", input, None, ApprovalDecision::Cancel);
        assert_eq!(cancel["response"]["response"]["behavior"], "deny");
        assert_eq!(cancel["response"]["response"]["interrupt"], true);
    }

    fn ask_user_question_input() -> Value {
        json!({"questions": [
            {"question": "How should I format the output?", "header": "Format", "multiSelect": false,
             "options": [{"label": "Summary", "description": "Brief overview"},
                         {"label": "Detailed", "description": "Full explanation"}]},
            {"question": "Which sections should I include?", "header": "Sections", "multiSelect": true,
             "options": [{"label": "Introduction", "description": "Opening context"},
                         {"label": "Conclusion", "description": "Final summary"}]}
        ]})
    }

    #[cfg(unix)]
    #[test]
    fn ask_user_question_becomes_a_question_with_options() {
        let spec = super::super::location::LaunchSpec {
            program: "cat".into(), args: Vec::new(), cwd: None, env: Vec::new(),
        };
        let proc = Arc::new(ChildProc::spawn(&spec).unwrap());
        let (_, state) = replay("");
        let (tx, rx) = mpsc::channel();
        let request = json!({"type": "control_request", "request_id": "ask-1", "request": {
            "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "toolu-ask",
            "input": ask_user_question_input(),
        }});
        handle_control_request(&request, &proc, &state, &tx);
        let request = rx.try_iter().find_map(|event| match event {
            AgentEvent::Approval { request } => Some(request),
            _ => None,
        }).unwrap();
        assert_eq!(request.detail, None);
        let ApprovalKind::UserInput { prompt, questions } = request.kind else { panic!("{:?}", request.kind) };
        assert_eq!(prompt, "How should I format the output?\nWhich sections should I include?");
        assert_eq!(questions.len(), 2);
        assert_eq!((questions[0].id.as_str(), questions[0].header.as_str()), ("0", "Format"));
        assert_eq!(questions[0].options[1], InputOption { label: "Detailed".into(), description: "Full explanation".into() });
        assert!(!questions[0].multi_select && questions[1].multi_select && questions[1].is_other);
        assert_eq!(lock(&state).pending["ask-1"].questions.as_ref().unwrap()[1], "Which sections should I include?");
        proc.stop(Duration::from_millis(100)).unwrap();
    }

    #[test]
    fn ask_user_question_answers_use_question_text_and_join_labels() {
        let pending = PendingApproval {
            request_id: "ask-1".into(),
            input: ask_user_question_input(),
            suggestions: None,
            _tool_use_id: None,
            exit_plan: false,
            questions: Some(vec!["How should I format the output?".into(), "Which sections should I include?".into()]),
        };
        let answers = BTreeMap::from([
            ("0".to_string(), vec!["Summary".to_string()]),
            ("1".to_string(), vec!["Introduction".to_string(), "Conclusion".to_string()]),
        ]);
        assert_eq!(answers_response(&pending, &answers), json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "ask-1",
                "response": {
                    "behavior": "allow",
                    "updatedInput": {
                        "questions": ask_user_question_input()["questions"],
                        "answers": {
                            "How should I format the output?": "Summary",
                            "Which sections should I include?": "Introduction, Conclusion"
                        }
                    }
                }
            }
        }));
        let free = BTreeMap::from([("0".to_string(), vec!["  表にして  ".to_string()]), ("1".to_string(), vec![])]);
        let response = answers_response(&pending, &free);
        assert_eq!(response["response"]["response"]["updatedInput"]["answers"],
            json!({"How should I format the output?": "表にして"}));
    }

    #[cfg(unix)]
    #[test]
    fn answering_questions_emits_answers_before_resolving() {
        let spec = super::super::location::LaunchSpec {
            program: "cat".into(), args: Vec::new(), cwd: None, env: Vec::new(),
        };
        let proc = Arc::new(ChildProc::spawn(&spec).unwrap());
        let (_, state) = replay("");
        let (tx, rx) = mpsc::channel();
        let request = json!({"type": "control_request", "request_id": "ask-1", "request": {
            "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "toolu-ask",
            "input": ask_user_question_input(),
        }});
        handle_control_request(&request, &proc, &state, &tx);
        assert!(rx.try_iter().any(|event| matches!(event, AgentEvent::Approval { .. })));
        let live = ClaudeLive {
            proc, state, prompt_gate: Mutex::new(()), events: tx,
        };
        let answers = BTreeMap::from([
            ("0".to_string(), vec!["  表にして  ".to_string()]),
            ("1".to_string(), vec!["Introduction".to_string(), "".to_string(), "Conclusion".to_string()]),
        ]);
        live.answer_input("ask-1", &answers).unwrap();
        assert_eq!(rx.try_recv().unwrap(), AgentEvent::QuestionsAnswered { answers: vec![
            QuestionAnswer { question: "How should I format the output?".into(), answer: "表にして".into() },
            QuestionAnswer { question: "Which sections should I include?".into(), answer: "Introduction, Conclusion".into() },
        ] });
        assert!(matches!(rx.try_recv().unwrap(), AgentEvent::ApprovalResolved { approval_id, .. } if approval_id == "ask-1"));
    }

    #[test]
    fn plain_tools_cannot_be_answered_as_questions() {
        assert!(ask_user_questions(&json!({"command": "ls"})).is_none());
        assert!(ask_user_questions(&json!({"questions": []})).is_none());
    }

    #[test]
    fn steer_is_unsupported() {
        assert!(!ClaudeAdapter::new().capabilities().steer);
        assert!(ClaudeAdapter::new().capabilities().mid_turn_prompt);
    }

    #[test]
    fn long_assistant_text_is_bounded() {
        let long = "あ".repeat(ITEM_TEXT_MAX_BYTES);
        let line = json!({
            "type": "assistant",
            "session_id": "s",
            "message": {
                "id": "m1",
                "role": "assistant",
                "content": [{"type": "text", "text": long}]
            }
        });
        let (events, _) = replay(&line.to_string());
        match &events[0] {
            AgentEvent::Item { text, .. } => {
                assert!(text.len() <= ITEM_TEXT_MAX_BYTES);
                assert!(text.ends_with(crate::agent::BOUND_MARKER));
            }
            other => panic!("{other:?}"),
        }
    }

    #[cfg(unix)]
    fn launch_mock() -> super::super::location::LaunchSpec {
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/claude/mock-claude.py"
        );
        super::super::location::LaunchSpec {
            program: "python3".into(),
            args: vec!["-u".into(), script.to_string()],
            cwd: None,
            env: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn one_prompt_claude(script: &str) -> super::super::location::LaunchSpec {
        super::super::location::LaunchSpec {
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            cwd: None,
            env: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn recv_until(
        rx: &mpsc::Receiver<AgentEvent>,
        timeout: Duration,
        pred: impl Fn(&AgentEvent) -> bool,
    ) -> AgentEvent {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let event = rx.recv_timeout(left).expect("event");
            if pred(&event) {
                return event;
            }
        }
    }

    /// 作業中の追送を Claude 2.1.331 と同じ順で返す偽物（実物の stream-json で確かめた順）。
    /// 1 通目で道具を 1 回使い、その途中で届いた 2 通目を同じターンに取り込む
    /// （`command_lifecycle` started が result より前に来る）。止められたら、まだ取り込んでいない分は
    /// `cancel_queued` に従って残すか捨てる。
    #[cfg(unix)]
    fn follow_up_claude(log: &std::path::Path, mode: &str) -> super::super::location::LaunchSpec {
        let script = r#"
import json, sys, time
log = open(sys.argv[1], "a"); mode = sys.argv[2]
def out(o): print(json.dumps(o), flush=True)
def life(u, st): out({"type": "command_lifecycle", "command_uuid": u, "state": st})
def read():
    line = sys.stdin.readline(); log.write(line); log.flush(); return json.loads(line)
first = read()
if mode != "legacy-interrupt":
    life(first["uuid"], "queued"); life(first["uuid"], "started")
out({"type": "system", "subtype": "init", "session_id": "s-1", "model": "m", "permissionMode": "default", "cwd": "/tmp"})
if mode == "absorb":
    out({"type": "assistant", "session_id": "s-1", "message": {"id": "a1", "role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "/tmp/x"}}]}})
    second = read(); life(second["uuid"], "queued")
    out({"type": "user", "session_id": "s-1", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "x"}]}})
    life(second["uuid"], "started")
    out({"type": "assistant", "session_id": "s-1", "message": {"id": "a2", "role": "assistant", "content": [{"type": "text", "text": "both answered"}]}})
    life(second["uuid"], "completed")
    out({"type": "result", "subtype": "success", "session_id": "s-1", "is_error": False, "user_message_uuids": [first["uuid"], second["uuid"]]})
    life(first["uuid"], "completed")
elif mode == "detach":
    out({"type": "assistant", "session_id": "s-1", "message": {"id": "a1", "role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "sleep 40"}}]}})
    out({"type": "system", "subtype": "task_started", "task_id": "task1", "tool_use_id": "t1", "task_type": "local_bash", "is_backgrounded": False})
    second = read(); life(second["uuid"], "queued")
    control = read()
    assert control["request"]["subtype"] == "background_tasks" and control["request"]["tool_use_id"] == "t1"
    out({"type": "system", "subtype": "task_updated", "task_id": "task1", "patch": {"is_backgrounded": True}})
    out({"type": "user", "session_id": "s-1", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "moved to background"}]}})
    life(second["uuid"], "started")
    out({"type": "assistant", "session_id": "s-1", "message": {"id": "a2", "role": "assistant", "content": [{"type": "text", "text": "both answered"}]}})
    life(second["uuid"], "completed")
    out({"type": "result", "subtype": "success", "session_id": "s-1", "is_error": False, "user_message_uuids": [first["uuid"], second["uuid"]]})
    life(first["uuid"], "completed")
else:
    out({"type": "stream_event", "session_id": "s-1", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "long"}}})
    second = read()
    if mode != "legacy-interrupt": life(second["uuid"], "queued")
    interrupt = read()
    keep = not interrupt["request"].get("cancel_queued", True)
    out({"type": "control_response", "response": {"subtype": "success", "request_id": interrupt["request_id"], "response": {"still_queued": [second["uuid"]] if keep else [], "cancelled": [] if keep else [second["uuid"]]}}})
    if not keep: life(second["uuid"], "cancelled")
    out({"type": "result", "subtype": "error_during_execution", "session_id": "s-1", "is_error": True, "terminal_reason": "aborted_streaming"})
    life(first["uuid"], "cancelled")
    if keep:
        life(second["uuid"], "started")
        out({"type": "assistant", "session_id": "s-1", "message": {"id": "a3", "role": "assistant", "content": [{"type": "text", "text": "second answered"}]}})
        out({"type": "result", "subtype": "success", "session_id": "s-1", "is_error": False})
time.sleep(30)
"#;
        super::super::location::LaunchSpec {
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into(), log.to_string_lossy().into_owned(), mode.into()],
            cwd: None,
            env: Vec::new(),
        }
    }

    /// 届いたイベントを、次の Idle まで集める。
    #[cfg(unix)]
    fn until_idle(rx: &mpsc::Receiver<AgentEvent>, turns: usize) -> Vec<AgentEvent> {
        let mut seen = Vec::new();
        let mut completed = 0;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            if matches!(event, AgentEvent::TurnCompleted { .. }) {
                completed += 1;
            }
            let idle = matches!(event, AgentEvent::Status { status: RunStatus::Idle });
            seen.push(event);
            if idle && completed >= turns {
                break;
            }
        }
        seen
    }

    #[cfg(unix)]
    fn user_texts(events: &[AgentEvent]) -> Vec<(usize, String)> {
        events.iter().enumerate().filter_map(|(at, event)| match event {
            AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } => Some((at, text.clone())),
            _ => None,
        }).collect()
    }

    #[cfg(unix)]
    #[test]
    fn authentication_failure_names_the_selected_or_default_account_and_closes_the_turn() {
        let script = r#"
import json, sys
sys.stdin.readline()
def out(o): print(json.dumps(o), flush=True)
out({"type":"assistant","error":"authentication_failed","message":{"model":"<synthetic>","content":[{"type":"text","text":"Not logged in · Please run /login"}]}})
out({"type":"result","subtype":"success","is_error":True,"terminal_reason":"api_error","result":"Not logged in · Please run /login"})
"#;
        for (profile, expected) in [
            (Some("new-claude"), "Claude のアカウント「new-claude」でログインできませんでした"),
            (None, "Claude の既定のアカウントでログインできませんでした"),
        ] {
            let (tx, rx) = mpsc::channel();
            let mut params = sample_start("/tmp/example");
            params.account_profile = profile.map(str::to_owned);
            let live = start_live_for_test(one_prompt_claude(script), params, tx).unwrap();
            live.send("本文").unwrap();
            let events = until_idle(&rx, 1);
            assert!(events.iter().any(|event| matches!(event,
                AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. }
                    if message.contains(expected))));
            assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })), "{events:?}");
            assert!(user_texts(&events).iter().any(|(_, text)| text == "本文"), "{events:?}");
            let _ = live.stop();
        }
    }

    #[cfg(unix)]
    #[test]
    fn result_error_before_init_publishes_and_closes_the_turn() {
        let script = r#"
import json, sys
sys.stdin.readline()
print(json.dumps({"type":"result","subtype":"api_error","is_error":True,"result":"rejected"}), flush=True)
"#;
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(one_prompt_claude(script), sample_start("/tmp/example"), tx).unwrap();
        live.send("本文").unwrap();
        let events = until_idle(&rx, 1);
        assert!(user_texts(&events).iter().any(|(_, text)| text == "本文"), "{events:?}");
        assert!(events.iter().any(|event| matches!(event, AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { message }, .. } if message == "rejected")), "{events:?}");
        assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })), "{events:?}");
        let _ = live.stop();
    }

    #[cfg(unix)]
    #[test]
    fn unexpected_exit_publishes_and_fails_the_open_turn() {
        let script = "import sys\nsys.stdin.readline()\n";
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start("/tmp/example");
        params.account_profile = Some("work".into());
        let live = start_live_for_test(one_prompt_claude(script), params, tx).unwrap();
        live.send("本文").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut events = Vec::new();
        let mut exited = false;
        while std::time::Instant::now() < deadline {
            let event = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("event");
            exited = matches!(event, AgentEvent::Exited { .. });
            events.push(event);
            if exited { break; }
        }
        assert!(user_texts(&events).iter().any(|(_, text)| text == "本文"), "{events:?}");
        assert!(events.iter().any(|event| matches!(event, AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { message }, .. }
            if message.contains("Claude（アカウント「work」）が途中で終了しました"))), "{events:?}");
        assert!(events.iter().any(|event| matches!(event, AgentEvent::Error {
            message, fatal: true
        } if message.contains("Claude（アカウント「work」）が途中で終了しました"))), "{events:?}");
        assert!(exited, "{events:?}");
        let _ = live.stop();
    }

    #[cfg(unix)]
    #[test]
    fn finished_claude_removes_its_mcp_config_while_the_thread_stays_listed() {
        let config = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        let path = config.to_path_buf();
        let (tx, rx) = mpsc::channel();
        let proc = ChildProc::spawn(&one_prompt_claude("import sys\nsys.stdin.readline()\n")).unwrap();
        let live = start_live(proc, sample_start("/tmp/example"), tx, None, Some(config), true, None).unwrap();
        assert!(path.exists());
        live.send("本文").unwrap();
        while rx.recv_timeout(Duration::from_secs(5)).is_ok_and(|event| !matches!(event, AgentEvent::Exited { .. })) {}
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while path.exists() && std::time::Instant::now() < deadline { thread::sleep(Duration::from_millis(10)); }
        assert!(!path.exists());
        drop(live);
    }

    #[cfg(unix)]
    #[test]
    fn unexpected_exit_names_the_default_account() {
        let script = "import sys\nsys.stdin.readline()\n";
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(one_prompt_claude(script), sample_start("/tmp/example"), tx).unwrap();
        live.send("本文").unwrap();
        let event = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { message }, .. }
            if message.contains("Claude（既定のアカウント）が途中で終了しました")));
        assert!(matches!(event, AgentEvent::TurnCompleted { .. }), "{event:?}");
        let _ = live.stop();
    }

    #[cfg(unix)]
    #[test]
    fn result_uuid_absorbs_a_queued_message_into_the_current_turn() {
        let script = r#"
import json, sys
def read(): return json.loads(sys.stdin.readline())
def out(o): print(json.dumps(o), flush=True)
first = read()
out({"type":"system","subtype":"init","session_id":"s1","model":"m"})
second = read()
out({"type":"result","subtype":"success","is_error":False,"user_message_uuids":[second["uuid"]]})
"#;
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(one_prompt_claude(script), sample_start("/tmp/example"), tx).unwrap();
        live.send("first").unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Started { .. }));
        live.send("second").unwrap();
        let events = until_idle(&rx, 1);
        let second = user_texts(&events).iter().find(|(_, text)| text == "second").map(|(index, _)| *index).expect("second prompt");
        let completed = events.iter().position(|event| matches!(event, AgentEvent::TurnCompleted { .. })).unwrap();
        assert!(second < completed, "{events:?}");
        assert!(!events[completed..].iter().any(|event| matches!(event, AgentEvent::TurnStarted { .. })), "{events:?}");
        assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })), "{events:?}");
        let _ = live.stop();
    }

    /// 作業中に送った文は、Claude が取り込んだ所（返信より前）に出て、ターンが終われば止まる。
    /// 修正前は result まで出さず返信の下に出たうえ、来ない result を待って実行中のまま残った。
    #[cfg(unix)]
    #[test]
    fn a_follow_up_taken_into_the_running_turn_shows_before_its_answer_and_does_not_stick() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(follow_up_claude(&log, "absorb"), sample_start("/tmp/example"), tx).unwrap();
        live.send("first").unwrap();
        recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::Item { kind: ItemKind::UserMessage, .. }));
        let send_id = uuid::Uuid::new_v4().to_string();
        let image = dir.path().join("prompt.png");
        fs::write(&image, b"image").unwrap();
        live.send_prompt_with_options(
            &[
                super::super::PromptPart::Text("follow-up".into()),
                super::super::PromptPart::LocalImage { path: image.clone() },
            ],
            &super::super::TurnOptions { send_id: Some(send_id.clone()), ..Default::default() },
        ).unwrap();
        let events = until_idle(&rx, 1);
        let users = user_texts(&events);
        let follow = users.iter().find(|(_, text)| text == "follow-up").expect("follow-up shown");
        let answer = events.iter().position(|e| matches!(e, AgentEvent::Item { kind: ItemKind::AgentMessage, text, .. } if text.contains("both answered"))).expect("answer");
        let completed = events.iter().position(|e| matches!(e, AgentEvent::TurnCompleted { .. })).unwrap();
        assert!(follow.0 < answer && answer < completed, "{events:?}");
        assert!(matches!(&events[follow.0 - 1], AgentEvent::Attachment { path } if path == &image));
        assert_eq!(events.iter().filter(|event| matches!(event, AgentEvent::Attachment { .. })).count(), 1);
        assert!(matches!(&events[follow.0], AgentEvent::Item { item_id, .. }
            if item_id == &format!("hisyocode-send:{send_id}")));
        assert!(!events[completed..].iter().any(|e| matches!(e, AgentEvent::TurnStarted { .. })), "{events:?}");
        assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })), "{events:?}");
        let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(wire[1]["uuid"], json!(send_id));
        assert!(!wire.iter().any(|line| line.pointer("/request/subtype").and_then(Value::as_str) == Some("background_tasks")));
        let _ = live.stop();
    }

    #[cfg(unix)]
    #[test]
    fn follow_up_backgrounds_a_running_foreground_tool_before_cli_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(follow_up_claude(&log, "detach"), sample_start("/tmp/example"), tx).unwrap();
        live.send("first").unwrap();
        recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::Item { kind: ItemKind::UserMessage, .. }));
        live.send("follow-up").unwrap();
        let events = until_idle(&rx, 1);
        assert!(user_texts(&events).iter().any(|(_, text)| text == "follow-up"));
        let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let request = wire.iter().find(|line| line.pointer("/request/subtype").and_then(Value::as_str) == Some("background_tasks")).expect("background request");
        assert_eq!(request.pointer("/request/tool_use_id").and_then(Value::as_str), Some("t1"));
        let _ = live.stop();
    }

    /// 取り込まれる前に止めても、追送は捨てずに次のターンで送る（中断してから送る）。
    #[cfg(unix)]
    #[test]
    fn interrupting_keeps_a_waiting_follow_up_and_runs_it_next() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(follow_up_claude(&log, "interrupt"), sample_start("/tmp/example"), tx).unwrap();
        live.send("first").unwrap();
        recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::Delta { .. }));
        live.send("follow-up").unwrap();
        // queued の報告が届いてから止める。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while fs::read_to_string(&log).unwrap().lines().count() < 2 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(300));
        live.interrupt().unwrap();
        let events = until_idle(&rx, 2);
        let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(wire[2]["request"]["cancel_queued"], json!(false), "{wire:?}");
        let users = user_texts(&events);
        assert!(users.iter().any(|(_, text)| text == "follow-up"), "{events:?}");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Item { kind: ItemKind::AgentMessage, text, .. } if text.contains("second answered"))), "{events:?}");
        assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })), "{events:?}");
        let _ = live.stop();
    }

    #[cfg(unix)]
    #[test]
    fn interrupting_legacy_claude_records_a_cancelled_follow_up() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(follow_up_claude(&log, "legacy-interrupt"), sample_start("/tmp/example"), tx).unwrap();
        live.send("first").unwrap();
        recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::Delta { .. }));
        let id = uuid::Uuid::new_v4().to_string();
        live.send_prompt_with_options(
            &[super::super::PromptPart::Text("follow-up".into())],
            &super::super::TurnOptions { send_id: Some(id.clone()), ..Default::default() },
        ).unwrap();
        live.interrupt().unwrap();
        let events = until_idle(&rx, 2);
        let item_id = format!("hisyocode-send:{id}");
        let turn = events.iter().find_map(|e| match e {
            AgentEvent::Item { item_id: actual, turn_id, kind: ItemKind::UserMessage, .. }
                if actual == &item_id => Some(turn_id),
            _ => None,
        }).expect("cancelled message remains in the transcript");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted {
            turn_id, outcome: TurnOutcome::Failed { message },
        } if turn_id == turn && message.contains("取り消しました"))), "{events:?}");
        let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(wire[2]["request"]["cancel_queued"], json!(true));
        let _ = live.stop();
    }

    /// SessionStart フックが終わるまで stdin を読まない Claude の代わり。読んだ行は記録する。
    #[cfg(unix)]
    fn slow_startup_claude(log: &std::path::Path) -> super::super::location::LaunchSpec {
        let script = r#"
import json, sys, time
time.sleep(3.6)
log = open(sys.argv[1], "a")
for line in sys.stdin:
    msg = json.loads(line)
    log.write(line); log.flush()
    if msg.get("type") == "control_request":
        print(json.dumps({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"], "response": {}}}), flush=True)
    elif msg.get("type") == "user":
        print(json.dumps({"type": "system", "subtype": "init", "session_id": "slow-1", "model": "claude-test", "permissionMode": "default", "cwd": "/tmp"}), flush=True)
        print(json.dumps({"type": "assistant", "session_id": "slow-1", "message": {"id": "m1", "role": "assistant", "content": [{"type": "text", "text": "ok"}]}}), flush=True)
        print(json.dumps({"type": "result", "subtype": "success", "session_id": "slow-1", "is_error": False}), flush=True)
"#;
        super::super::location::LaunchSpec {
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into(), log.to_string_lossy().into_owned()],
            cwd: None,
            env: Vec::new(),
        }
    }

    /// 原因の再現: 起動直後に承認方法を送ると、フックが終わるまで返事がなく 3 秒で失敗する。
    #[cfg(unix)]
    #[test]
    fn a_permission_change_right_after_launch_times_out_while_startup_hooks_run() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let (tx, _rx) = mpsc::channel();
        let live = start_live_for_test(slow_startup_claude(&log), sample_start("/tmp/example"), tx).unwrap();
        let error = live.send_prompt_with_options(
            &[super::super::PromptPart::Text("hello".into())],
            &super::super::TurnOptions { permission_mode: Some(PermissionMode::AutoEdits), ..Default::default() },
        ).unwrap_err();
        assert!(error.to_string().contains("応答がありません"), "{error}");
        let _ = live.stop();
    }

    /// 修正の確認: 承認方法を送らずに本文だけ渡せば、フックが終わったあとに会話 ID と返信が届く。
    #[cfg(unix)]
    #[test]
    fn the_first_prompt_reaches_claude_after_slow_startup_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(slow_startup_claude(&log), sample_start("/tmp/example"), tx).unwrap();
        live.send("hello").unwrap();
        let started = recv_until(&rx, Duration::from_secs(10), |e| matches!(e, AgentEvent::Started { .. }));
        assert!(matches!(started, AgentEvent::Started { native_session_id, .. } if native_session_id == "slow-1"));
        recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::TurnCompleted { .. }));
        assert_eq!(live.native_session_id().as_deref(), Some("slow-1"));
        let sent: Vec<Value> = fs::read_to_string(&log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).filter(|v: &Value| !matches!(v["request"]["subtype"].as_str(), Some("get_usage" | "initialize" | "get_context_usage"))).collect();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["type"], "user");
        let _ = live.stop();
    }

    #[cfg(unix)]
    #[test]
    fn permission_ack_is_applied_before_the_following_status_and_reply_consumer() {
        let (_, state) = replay("");
        let proc = Arc::new(ChildProc::spawn(&one_prompt_claude("import sys\nsys.stdin.read()\n")).unwrap());
        let (events, _rx) = mpsc::channel();
        let (reply, result) = mpsc::channel();
        {
            let mut st = lock(&state);
            st.permission = Some("bypassPermissions");
            st.base_permission = "bypassPermissions";
            st.permission_restored = true;
            st.control_replies.insert("hisyocode-1".into(), ControlReply {
                reply: Some(reply),
                on_success: Some(ControlEffect::SetPermission {
                    wire: "default", base_permission: "default", planning: false,
                }),
            });
        }
        let success = json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "hisyocode-1", "response": {},
        }});
        handle_line(&success, &proc, &state, &events);
        assert_eq!(lock(&state).permission, Some("default"));
        handle_line(&json!({
            "type": "system", "subtype": "status", "permissionMode": "bypassPermissions",
        }), &proc, &state, &events);
        assert_eq!(result.try_recv().unwrap().unwrap(), json!({}));
        handle_line(&success, &proc, &state, &events);
        assert_eq!(lock(&state).permission, None);
        assert_eq!(lock(&state).base_permission, "default");
        proc.stop(Duration::from_millis(500)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn plain_send_reapplies_permission_after_timeout_and_cli_mode_changes() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let script = r#"
import json, sys

def send(message):
    print(json.dumps(message), flush=True)

with open(sys.argv[1], "w") as log:
    permission_requests = 0
    for line in sys.stdin:
        message = json.loads(line)
        is_control = message["type"] == "control_request"
        if is_control and message["request"]["subtype"] in ("get_usage", "initialize", "get_context_usage"):
            continue
        log.write(line)
        log.flush()
        if is_control:
            request = message["request"]
            if request["subtype"] == "set_permission_mode":
                permission_requests += 1
                if permission_requests == 1:
                    continue
            send({"type": "control_response", "response": {
                "subtype": "success", "request_id": message["request_id"], "response": {}}})
            if permission_requests == 2:
                send({"type": "system", "subtype": "status", "permissionMode": "bypassPermissions"})
        elif message["type"] == "user":
            text = message["message"]["content"][0]["text"]
            if text == "hello":
                send({"type": "system", "subtype": "init", "session_id": "permission-reapply", "permissionMode": "default"})
            elif text == "after status":
                send({"type": "system", "subtype": "init", "session_id": "permission-reapply", "permissionMode": "plan"})
            send({"type": "result", "subtype": "success", "session_id": "permission-reapply"})
"#;
        let mut launch = one_prompt_claude(script);
        launch.args.push(log.to_string_lossy().into_owned());
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start(dir.path().to_str().unwrap());
        params.permission_mode = PermissionMode::FullAccess;
        let live = start_live_for_test(launch, params, tx).unwrap();
        assert!(matches!(live.set_permission_mode(&PermissionMode::Supervised),
            Err(AgentError::Io { ref message }) if message.contains("timed out")));
        for text in ["hello", "after status", "after init"] {
            live.send(text).unwrap();
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        }
        live.stop().unwrap();

        let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|line| {
            let mut message: Value = serde_json::from_str(line).unwrap();
            if let Some(request) = message.get_mut("request") {
                return request.take();
            }
            message.as_object_mut().unwrap().remove("uuid");
            message
        }).collect();
        let supervised = json!({"subtype": "set_permission_mode", "mode": "default"});
        assert_eq!(wire, [
            supervised.clone(),
            supervised.clone(),
            user_message("hello"),
            supervised.clone(),
            user_message("after status"),
            supervised,
            user_message("after init"),
        ]);
    }

    #[cfg(unix)]
    #[test]
    fn rejected_permission_resync_allows_prompts_and_explicit_changes() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let script = r#"
import json, sys

def send(message):
    print(json.dumps(message), flush=True)

status = {"type": "system", "subtype": "status", "permissionMode": "default"}
send(status)
send({"type": "system", "subtype": "init", "session_id": "permission-resync", "permissionMode": "default"})
with open(sys.argv[1], "w") as log:
    for line in sys.stdin:
        message = json.loads(line)
        if message["type"] == "control_request":
            request = message["request"]
            if request["subtype"] != "set_permission_mode":
                continue
            mode = request["mode"]
            print("mode", mode, file=log, flush=True)
            send({"type": "control_response", "response": {
                "subtype": "error" if mode == "auto" else "success", "request_id": message["request_id"],
                "error": "auto mode unavailable", "response": {}}})
        elif message["type"] == "user":
            print("user", message["message"]["content"][0]["text"], file=log, flush=True)
            send(status)
            send({"type": "result", "subtype": "success", "session_id": "permission-resync"})
"#;
        let mut launch = one_prompt_claude(script);
        launch.args.push(log.to_string_lossy().into_owned());
        let mut params = sample_start(dir.path().to_str().unwrap());
        params.permission_mode = PermissionMode::Auto;
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(launch, params, tx).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Started { .. }));
        let wait_turn = || {
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        };
        for prompt in ["hello", "hello 2"] {
            live.send(prompt).unwrap();
            wait_turn();
        }
        live.send_prompt(&[super::super::PromptPart::Text("implicit options".into())]).unwrap();
        wait_turn();
        assert!(matches!(live.set_permission_mode(&PermissionMode::Auto), Err(AgentError::Rejected { .. })));
        live.set_permission_mode(&PermissionMode::Supervised).unwrap();
        live.stop().unwrap();

        let wire = fs::read_to_string(&log).unwrap();
        assert_eq!(wire.lines().collect::<Vec<_>>(), [
            "mode auto", // Status-driven restore.
            "mode auto", // First prompt's resync.
            "user hello",
            "user hello 2",
            "user implicit options",
            "mode auto", // Explicit mode selection.
            "mode default",
        ]);
    }

    #[test]
    fn cli_model_change_invalidates_the_requested_model_after_initial_resolution() {
        let (_, state) = replay("");
        {
            let mut st = lock(&state);
            st.requested_model = Some("opus".into());
            st.effort = Some("medium".into());
            st.ultracode_applied = Some(false);
        }
        let (events, _rx) = mpsc::channel();

        let init = |model| handle_system(&json!({
            "type": "system", "subtype": "init", "session_id": "model-change", "model": model,
        }), &state, &events);
        for model in ["claude-opus-4-6[1m]", "claude-opus-4-6[1m]", ""] {
            init(model);
            let st = lock(&state);
            assert_eq!(st.requested_model.as_deref(), Some("opus"));
            assert_eq!(st.resolved_model.as_deref(), Some("claude-opus-4-6[1m]"));
            assert_eq!(st.effort.as_deref(), Some("medium"));
            assert_eq!(st.ultracode_applied, Some(false));
        }
        init("claude-sonnet-4-6");
        let st = lock(&state);
        assert_eq!(st.requested_model, None);
        assert_eq!(st.resolved_model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(st.effort, None);
        assert_eq!(st.ultracode_applied, None);
    }

    #[cfg(unix)]
    #[test]
    fn claude_plan_exit_preserves_markdown_and_restores_the_work_permission() {
        check_plan_exit(false);
    }

    #[cfg(unix)]
    #[test]
    fn claude_plan_exit_accept_succeeds_when_restoring_permission_is_rejected() {
        check_plan_exit(true);
    }

    #[cfg(unix)]
    fn check_plan_exit(reject_restore: bool) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("plan-wire.jsonl");
        let script = r##"
import json, sys

def send(message):
    print(json.dumps(message), flush=True)

with open(sys.argv[1], "w") as log:
    for line in sys.stdin:
        msg = json.loads(line)
        log.write(line); log.flush()
        if msg["type"] == "control_request":
            rejected = sys.argv[2] == "true" and msg["request"].get("mode") == "acceptEdits"
            send({"type": "control_response", "response": {
                "subtype": "error" if rejected else "success", "request_id": msg["request_id"],
                "error": "test rejection" if rejected else None, "response": {}}})
        elif msg["type"] == "user":
            send({"type": "system", "subtype": "init", "session_id": "plan-1", "model": "claude-test"})
            send({"type": "system", "subtype": "status", "permissionMode": "default"})
            send({"type": "control_request", "request_id": "exit-plan", "request": {
                "subtype": "can_use_tool", "tool_name": "ExitPlanMode",
                "input": {"plan": "# Plan\n\n- " + "x" * 9000}}})
        elif msg["type"] == "control_response":
            send({"type": "system", "subtype": "status", "permissionMode": "default"})
            send({"type": "result", "subtype": "success", "session_id": "plan-1", "is_error": False})
"##;
        let launch = super::super::location::LaunchSpec {
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into(), log.to_string_lossy().into_owned(), reject_restore.to_string()],
            cwd: None, env: Vec::new(),
        };
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(launch, sample_start("/tmp/example"), tx).unwrap();
        live.send_prompt_with_options(&[super::super::PromptPart::Text("plan this".into())], &super::super::TurnOptions {
            plan_mode: Some(true), ..Default::default()
        }).unwrap();
        let approval = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        let AgentEvent::Approval { request } = approval else { unreachable!() };
        assert!(crate::plan_doc::is_exit_plan(&request));
        assert_eq!(request.detail.unwrap(), format!("# Plan\n\n- {}", "x".repeat(9000)));
        live.set_permission_mode(&PermissionMode::AutoEdits).unwrap();
        live.respond(&request.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event,
            AgentEvent::ApprovalResolved { approval_id, decision: Some(ApprovalDecision::Accept) }
                if approval_id == &request.id));
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();

        let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        let modes: Vec<_> = wire.iter().filter(|row| row["request"]["subtype"] == "set_permission_mode")
            .map(|row| row["request"]["mode"].as_str().unwrap()).collect();
        assert_eq!(modes, ["plan", "plan", "acceptEdits"]);
        let reply = wire.iter().position(|row| row["response"]["request_id"] == "exit-plan").unwrap();
        assert_eq!(wire[reply]["response"]["response"]["behavior"], "allow");
        assert_eq!(wire[reply + 1]["request"], json!({"subtype": "set_permission_mode", "mode": "acceptEdits"}));
        assert_eq!(approval_detail("ExitPlanMode", &json!({"path":"plan.md"})), summarize_input(&json!({"path":"plan.md"})));
    }

    #[cfg(unix)]
    #[test]
    fn claude_leaving_auto_by_itself_is_put_back_once_per_turn() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let spec = super::super::location::LaunchSpec {
            program: "sh".into(),
            args: vec!["-c".into(), format!("cat > '{}'", log.display())],
            cwd: None,
            env: Vec::new(),
        };
        let proc = ChildProc::spawn(&spec).unwrap();
        let (_, state) = replay("");
        let drop_to_default = json!({"type":"system","subtype":"status","status":null,"permissionMode":"default"});
        restore_permission(&drop_to_default, &proc, &state);
        {
            let mut state = lock(&state);
            state.permission = Some("auto");
            state.base_permission = "auto";
        }
        restore_permission(&json!({"type":"system","subtype":"status","permissionMode":"plan"}), &proc, &state);
        restore_permission(&drop_to_default, &proc, &state);
        restore_permission(&drop_to_default, &proc, &state);
        lock(&state).permission_restored = false;
        restore_permission(&drop_to_default, &proc, &state);
        proc.stop(Duration::from_millis(500)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let lines = loop {
            let text = fs::read_to_string(&log).unwrap_or_default();
            if text.lines().count() >= 2 || std::time::Instant::now() > deadline {
                break text;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let sent: Vec<Value> = lines.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(sent.len(), 2, "{lines}");
        for line in sent {
            assert_eq!(line["request"], json!({"subtype":"set_permission_mode","mode":"auto"}));
        }
    }

    #[cfg(unix)]
    #[test]
    fn mock_stream_json_full_flow_and_approval_wire() {
        let dir = std::env::temp_dir().join(format!("hisyocode-claude-mock-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let log = dir.join("control.jsonl");
        let mut spec = launch_mock();
        spec.env.push(("MOCK_LOG".into(), log.to_string_lossy().into()));
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start("/tmp/example");
        params.initial_prompt = Some("hello".into());
        let live = start_live_for_test(spec, params, tx).unwrap();
        let started = recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(e, AgentEvent::Started { .. })
        });
        match started {
            AgentEvent::Started {
                native_session_id,
                model,
            } => {
                assert_eq!(native_session_id, "sess-1");
                assert_eq!(model, "claude-test");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(live.native_session_id().as_deref(), Some("sess-1"));

        let approval = recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(e, AgentEvent::Approval { request } if request.id == "req-1")
        });
        match approval {
            AgentEvent::Approval { request } => match request.kind {
                ApprovalKind::Command { command, .. } => assert_eq!(command, "ls"),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        live.respond("req-1", ApprovalDecision::AcceptForSession)
            .unwrap();

        let approval = recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(e, AgentEvent::Approval { request } if request.id == "req-2")
        });
        match approval {
            AgentEvent::Approval { request } => match request.kind {
                ApprovalKind::FileChange { summary, paths } => {
                    assert_eq!(summary, "Edit");
                    assert_eq!(paths, vec!["a.rs"]);
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        live.respond("req-2", ApprovalDecision::Decline).unwrap();

        let completed = recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(
                e,
                AgentEvent::TurnCompleted {
                    outcome: TurnOutcome::Completed,
                    ..
                }
            )
        });
        match completed {
            AgentEvent::TurnCompleted { .. } => {}
            other => panic!("{other:?}"),
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let lines = loop {
            let text = fs::read_to_string(&log).unwrap_or_default();
            let parsed: Vec<Value> = text
                .lines()
                .filter(|l| !l.is_empty())
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            if parsed.len() >= 2 || std::time::Instant::now() >= deadline {
                break parsed;
            }
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(lines[0]["type"], "control_response");
        assert_eq!(lines[0]["response"]["request_id"], "req-1");
        assert_eq!(lines[0]["response"]["response"]["behavior"], "allow");
        assert!(lines[0]["response"]["response"]["updatedPermissions"].is_array());
        assert_eq!(lines[1]["response"]["request_id"], "req-2");
        assert_eq!(lines[1]["response"]["response"]["behavior"], "deny");

        live.send_prompt_with_options(
            &[crate::agent::PromptPart::Text("next message".into())],
            &crate::agent::TurnOptions {
                model: Some("sonnet".into()),
                effort: Some("high".into()),
                service_tier: Some(crate::agent::CodexSpeed::Ultrafast),
                ultracode: Some(true),
                permission_mode: Some(PermissionMode::AutoEdits),
                auto_compact: Some(false),
                send_id: Some("composer-send".into()),
                plan_mode: None,
            },
        ).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event,
            AgentEvent::Item { kind: ItemKind::UserMessage, item_id, text, .. }
                if item_id == "hisyocode-send:composer-send" && text == "next message"));
        live.interrupt().unwrap();
        let _ = recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(
                e,
                AgentEvent::TurnCompleted {
                    outcome: TurnOutcome::Failed { .. } | TurnOutcome::Interrupted,
                    ..
                }
            )
        });
        let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).filter(|v: &Value| !matches!(v["request"]["subtype"].as_str(), Some("get_usage" | "initialize" | "get_context_usage"))).collect();
        assert_eq!(wire[2]["request"], json!({"subtype":"set_permission_mode","mode":"acceptEdits"}));
        assert_eq!(wire[3]["request"], json!({"subtype":"set_model","model":"sonnet"}));
        assert_eq!(wire[4]["request"], json!({"subtype":"apply_flag_settings","settings":{"effortLevel":"high","ultracode":true,"autoCompactEnabled":false}}));
        assert!(uuid::Uuid::parse_str(wire[5]["uuid"].as_str().unwrap()).is_ok(), "{}", wire[5]);
        let mut sent = wire[5].clone();
        sent.as_object_mut().unwrap().remove("uuid");
        assert_eq!(sent, user_message("next message"));

        // 同じ値は送り直さない。オンに戻すと flag settings から消す。
        let send = |text: &str, auto_compact| live.send_prompt_with_options(
            &[crate::agent::PromptPart::Text(text.into())],
            &crate::agent::TurnOptions { auto_compact, ..Default::default() },
        ).unwrap();
        send("still off", Some(false));
        send("back on", Some(true));
        send("unchanged", None);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let wire: Vec<Value> = loop {
            // 送信ごとに付ける uuid は比べない。
            let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines()
                .map(|line| {
                    let mut value: Value = serde_json::from_str(line).unwrap();
                    if let Some(object) = value.as_object_mut() {
                        object.remove("uuid");
                    }
                    value
                })
                .filter(|v: &Value| !matches!(v["request"]["subtype"].as_str(), Some("get_usage" | "initialize" | "get_context_usage"))).collect();
            if wire.iter().any(|line| *line == user_message("unchanged")) || std::time::Instant::now() >= deadline {
                break wire;
            }
            thread::sleep(Duration::from_millis(20));
        };
        let from = wire.iter().position(|line| *line == user_message("still off")).unwrap();
        assert_eq!(&wire[from..], &[
            user_message("still off"),
            json!({"type":"control_request","request_id":wire[from + 1]["request_id"],
                "request":{"subtype":"apply_flag_settings","settings":{"autoCompactEnabled":null}}}),
            user_message("back on"),
            user_message("unchanged"),
        ]);
        live.stop().unwrap();
        live.stop().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sends_control_requests_only_for_changed_turn_options() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let script = r#"
import json, sys

assert sys.argv[sys.argv.index("--model") + 1] == "opus"

def send(message):
    print(json.dumps(message), flush=True)

with open(sys.argv[1], "w") as log:
    first = True
    for line in sys.stdin:
        message = json.loads(line)
        request = message.get("request", {})
        if request.get("subtype") not in ("get_usage", "initialize", "get_context_usage"):
            log.write(line)
            log.flush()
        if message["type"] == "control_request":
            rejected = request.get("settings", {}).get("autoCompactEnabled", False) is None
            send({"type": "control_response", "response": {
                "subtype": "error" if rejected else "success", "request_id": message["request_id"],
                "error": "test rejection" if rejected else None, "response": {}}})
        elif message["type"] == "user":
            if first:
                first = False
                send({"type": "system", "subtype": "init", "session_id": "same-options", "model": "claude-opus-4-6[1m]"})
            elif message["message"]["content"][0]["text"] == "resolved model":
                send({"type": "system", "subtype": "init", "session_id": "same-options", "model": "claude-sonnet-4-6"})
            send({"type": "result", "subtype": "success", "session_id": "same-options"})
"#;
        let mut launch = one_prompt_claude(script);
        launch.args.push(log.to_string_lossy().into_owned());
        let mut params = sample_start(dir.path().to_str().unwrap());
        params.model = Some("opus".into());
        params.effort = Some("medium".into());
        launch.args.extend(cli_args(&params));
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(launch, params, tx).unwrap();
        let mut options = super::super::TurnOptions {
            model: Some("opus".into()),
            effort: Some("medium".into()),
            ultracode: Some(false),
            auto_compact: Some(true),
            permission_mode: Some(PermissionMode::Supervised),
            plan_mode: Some(false),
            ..Default::default()
        };
        let send = |text: &str, options: &super::super::TurnOptions| {
            live.send_prompt_with_options(&[super::super::PromptPart::Text(text.into())], options).unwrap();
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        };
        send("launch settings", &options);
        send("same settings", &options);
        options.model = Some("claude-opus-4-6[1m]".into());
        send("resolved model", &options);

        options.model = Some("claude-sonnet-4-6".into());
        send("model changed by CLI", &options);
        send("same CLI model", &options);

        options.permission_mode = Some(PermissionMode::AutoEdits);
        options.model = Some("sonnet".into());
        options.effort = Some("high".into());
        options.ultracode = Some(true);
        options.auto_compact = Some(false);
        send("changed settings", &options);
        send("same changed settings", &options);

        options.model = Some("haiku".into());
        send("only model changes", &options);

        options.effort = Some("low".into());
        options.ultracode = None;
        send("only effort changes", &options);

        options.effort = Some("medium".into());
        options.auto_compact = Some(true);
        send("optional change rejected", &options);
        options.auto_compact = Some(false);
        send("same accepted flags", &options);
        live.stop().unwrap();

        let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|line| {
            let mut message: Value = serde_json::from_str(line).unwrap();
            if let Some(request) = message.get_mut("request") {
                return request.take();
            }
            message.as_object_mut().unwrap().remove("uuid");
            message
        }).collect();
        assert_eq!(wire, [
            user_message("launch settings"),
            user_message("same settings"),
            user_message("resolved model"),
            json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "medium", "ultracode": false}}),
            user_message("model changed by CLI"),
            user_message("same CLI model"),
            json!({"subtype": "set_permission_mode", "mode": "acceptEdits"}),
            json!({"subtype": "set_model", "model": "sonnet"}),
            json!({"subtype": "apply_flag_settings", "settings": {
                "effortLevel": "high", "ultracode": true, "autoCompactEnabled": false}}),
            user_message("changed settings"),
            user_message("same changed settings"),
            json!({"subtype": "set_model", "model": "haiku"}),
            json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "high", "ultracode": true}}),
            user_message("only model changes"),
            json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "low", "ultracode": true}}),
            user_message("only effort changes"),
            json!({"subtype": "apply_flag_settings", "settings": {
                "effortLevel": "medium", "ultracode": true, "autoCompactEnabled": null}}),
            json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "medium", "ultracode": true}}),
            user_message("optional change rejected"),
            user_message("same accepted flags"),
        ]);
    }

    #[cfg(unix)]
    #[test]
    fn model_init_after_flag_ack_reapplies_thinking_flags_on_the_next_prompt() {
        use super::super::{PromptPart, TurnOptions};

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let script = r#"
import json, sys

def write(*messages):
    sys.stdout.write("".join(json.dumps(message) + "\n" for message in messages))
    sys.stdout.flush()

def init(model):
    return {"type": "system", "subtype": "init", "session_id": "flag-ack", "model": model}

with open(sys.argv[1], "w") as log:
    write(init("claude-opus-4-6"))
    first = True
    for line in sys.stdin:
        message = json.loads(line)
        if message["type"] == "control_request":
            request = message["request"]
            if request["subtype"] != "apply_flag_settings":
                continue
            print(json.dumps(request), file=log, flush=True)
            ack = {"type": "control_response", "response": {
                "subtype": "success", "request_id": message["request_id"], "response": {}}}
            if first:
                first = False
                write(ack, init("claude-sonnet-4-6"))
            else:
                write(ack)
        elif message["type"] == "user":
            write({"type": "result", "subtype": "success", "session_id": "flag-ack"})
"#;
        let mut launch = one_prompt_claude(script);
        launch.args.push(log.to_string_lossy().into_owned());
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(launch, sample_start(dir.path().to_str().unwrap()), tx).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Started { .. }));
        let options = TurnOptions { effort: Some("high".into()), ultracode: Some(true), ..Default::default() };
        for text in ["first", "after model change", "same model"] {
            live.send_prompt_with_options(&[PromptPart::Text(text.into())], &options).unwrap();
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        }
        live.stop().unwrap();

        let requests: Vec<Value> = fs::read_to_string(&log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        let flags = json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "high", "ultracode": true}});
        assert_eq!(requests, [flags.clone(), flags]);
    }

    #[cfg(unix)]
    #[test]
    fn retries_previous_turn_settings_after_control_timeouts() {
        use super::super::{PromptPart, TurnOptions};

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stdin.jsonl");
        let script = r#"
import json, sys

def send(message):
    print(json.dumps(message), flush=True)

ignored_once = {"set_permission_mode", "set_model"}
with open(sys.argv[1], "w") as log:
    first = True
    for line in sys.stdin:
        message = json.loads(line)
        if message["type"] == "user":
            if first:
                first = False
                send({"type": "system", "subtype": "init", "session_id": "timeouts", "model": "claude-opus-4-6[1m]"})
            send({"type": "result", "subtype": "success", "session_id": "timeouts"})
        elif message["type"] == "control_request":
            request = message["request"]
            subtype = request["subtype"]
            if subtype in ("get_usage", "initialize", "get_context_usage"):
                continue
            log.write(json.dumps(request) + "\n")
            log.flush()
            if subtype in ignored_once:
                ignored_once.remove(subtype)
                continue
            if subtype == "apply_flag_settings" and request["settings"].get("effortLevel") == "high":
                continue
            send({"type": "control_response", "response": {
                "subtype": "success", "request_id": message["request_id"], "response": {}}})
"#;
        let mut launch = one_prompt_claude(script);
        launch.args.push(log.to_string_lossy().into_owned());
        let mut params = sample_start(dir.path().to_str().unwrap());
        params.model = Some("opus".into());
        params.effort = Some("medium".into());
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(launch, params, tx).unwrap();
        let send = |options: TurnOptions| {
            live.send_prompt_with_options(&[PromptPart::Text("prompt".into())], &options)
        };
        let wait_turn = || {
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        };
        send(TurnOptions::default()).unwrap();
        wait_turn();
        for (changed, previous) in [
            (
                TurnOptions { permission_mode: Some(PermissionMode::FullAccess), ..Default::default() },
                TurnOptions { permission_mode: Some(PermissionMode::Supervised), ..Default::default() },
            ),
            (
                TurnOptions { model: Some("sonnet".into()), ..Default::default() },
                TurnOptions { model: Some("claude-opus-4-6[1m]".into()), effort: Some("medium".into()), ..Default::default() },
            ),
            (
                TurnOptions { effort: Some("high".into()), ultracode: Some(true), auto_compact: Some(false), ..Default::default() },
                TurnOptions { effort: Some("medium".into()), auto_compact: Some(true), ..Default::default() },
            ),
        ] {
            assert!(matches!(send(changed), Err(AgentError::Io { ref message }) if message.contains("timed out")));
            send(previous).unwrap();
            wait_turn();
        }
        live.stop().unwrap();

        let requests: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(requests, [
            json!({"subtype": "set_permission_mode", "mode": "bypassPermissions"}),
            json!({"subtype": "set_permission_mode", "mode": "default"}),
            json!({"subtype": "set_model", "model": "sonnet"}),
            json!({"subtype": "set_model", "model": "claude-opus-4-6[1m]"}),
            json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "medium", "ultracode": false}}),
            json!({"subtype": "apply_flag_settings", "settings": {
                "effortLevel": "high", "ultracode": true, "autoCompactEnabled": false}}),
            json!({"subtype": "apply_flag_settings", "settings": {
                "effortLevel": "medium", "ultracode": false, "autoCompactEnabled": null}}),
        ]);
    }

    #[test]
    #[ignore]
    fn real_claude_unauthenticated_init_and_error_result() {
        if find_in_path("claude").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("hisyocode-claude-real-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start(dir.to_str().unwrap());
        params.initial_prompt = Some("ping".into());
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        // 実 CLI は空の HOME で起動する。他ツールの認証ファイルは読まない。
        let prev_home = env::var_os("HOME");
        env::set_var("HOME", &home);
        let result = ClaudeAdapter::new().start(params, tx);
        if let Some(prev) = prev_home {
            env::set_var("HOME", prev);
        } else {
            env::remove_var("HOME");
        }
        let live = result.unwrap();
        #[cfg(unix)]
        let event = recv_until(&rx, Duration::from_secs(20), |e| {
            matches!(
                e,
                AgentEvent::Started { .. }
                    | AgentEvent::TurnCompleted { .. }
                    | AgentEvent::Error { fatal: true, .. }
            )
        });
        #[cfg(not(unix))]
        let event = rx.recv_timeout(Duration::from_secs(20)).expect("event");
        match event {
            AgentEvent::Started {
                native_session_id,
                model,
            } => {
                assert!(!native_session_id.is_empty());
                assert!(!model.is_empty());
            }
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Failed { message },
                ..
            } => {
                assert!(!message.is_empty());
            }
            AgentEvent::Error { fatal, .. } => assert!(fatal),
            other => panic!("{other:?}"),
        }
        live.stop().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
