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

mod approval;
mod launch;
mod stream;
mod usage;

use approval::{
    answers_response, control_cancel_id, control_response, handle_control_request, question_answers,
};
#[cfg(test)]
use approval::{ask_user_questions, claude_preapproved_hisyocode_tool};
#[cfg(all(test, unix))]
use approval::{approval_detail, summarize_input};
use launch::{find_in_path, permission_wire, restore_permission, user_message, user_prompt, version_of};
#[cfg(test)]
use launch::{last_effort, launch_spec};
#[cfg(all(test, unix))]
use launch::start_live;
#[cfg(windows)]
use launch::version_of_args;
pub use launch::{cli_args, encode_project_dir, permission_flag, transcript_path};
pub(crate) use launch::{
    NativeTurn, PROFILE_ENV_REMOVE, native_claude_command, native_effort, native_transcript,
    native_turns,
};
pub(super) use launch::{rewind_claude, start_claude};
use stream::{
    handle_system, interrupt_request, next_control_id, publish_undelivered, pump, result_message,
    track_session, write_background_tasks, write_json, Mapped,
};
#[cfg(all(test, unix))]
use stream::handle_line;
#[cfg(test)]
use stream::{
    emit_hook_contexts, emit_mapped, handle_assistant, handle_command_lifecycle,
    handle_result, handle_stream, map_user_tool_result,
};
use usage::{
    claude_message_context, claude_reported_context_max, handle_account_response, handle_context_response,
    handle_usage_response, map_rate_limits, request_usage, with_model_scoped, CONTEXT_REQUEST_PREFIX,
};
#[cfg(test)]
use usage::{account_plan_name, usage_snapshot};
pub(crate) use usage::claude_token_usage;
pub(super) use usage::probe_rate_limits;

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
        if let Some((path, prefix)) = crate::providers::provider_login::native_cli("claude") {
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
    /// The caller of `stop` resends the prompts Claude had not taken in.
    keep_undelivered: bool,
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
    prompt: super::SentPrompt,
    /// The `uuid` sent with the prompt. Claude echoes it in `command_lifecycle`.
    uuid: String,
    /// Claude reported that it took the prompt in. While Claude answers a background task's
    /// notification on its own, a new prompt is the open turn here but still waits in Claude.
    taken: bool,
}

fn next_turn_id() -> String {
    format!("claude-{}-{}", crate::sys::now_ms(), NEXT_TURN.fetch_add(1, Ordering::Relaxed))
}

impl SubmittedTurn {
    fn publish_user(&self, turn_id: &str, events: &Sender<AgentEvent>) {
        for event in self.prompt.user_events(turn_id, &self.id) {
            let _ = events.send(event);
        }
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

    /// The prompts Claude has not taken in, the open turn first.
    fn take_undelivered(&mut self) -> Vec<SubmittedTurn> {
        let waiting = !self.started || self.lifecycle;
        let mut open = self.turn.take_if(|turn| waiting && !turn.taken);
        if let Some(turn) = open.as_mut().filter(|_| self.started) {
            // Its message is already in the transcript. Sent again, it is a message of its own.
            turn.prompt.send_id = None;
        }
        open.into_iter().chain(self.queued_turns.drain(..)).collect()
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
        let turn = SubmittedTurn {
            id: next_turn_id(),
            prompt: super::SentPrompt { text: text.into(), images, send_id },
            uuid,
            taken: false,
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
            publish_undelivered(state.queued_turns.drain(..), &self.events, "Claude を中断したため、このメッセージは取り消しました。");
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

    fn stop_keeping_undelivered(&self) -> Result<(), AgentError> {
        lock(&self.state).keep_undelivered = true;
        self.stop()
    }

    fn take_undelivered(&self) -> Vec<super::SentPrompt> {
        lock(&self.state).take_undelivered().into_iter().map(|turn| turn.prompt).collect()
    }
}

impl Drop for ClaudeLive {
    fn drop(&mut self) {
        let _ = self.stop();
    }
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
        keep_undelivered: false,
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
mod tests;
