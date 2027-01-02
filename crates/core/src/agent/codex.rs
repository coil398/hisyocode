//! Codex app-server アダプタ。
//!
//! 通信は stdio の改行区切り JSON-RPC（`jsonrpc` フィールドなし、`WireStyle::Lite`）。
//! メソッド名と形はインストール済み CLI（codex-cli 0.160.1）の
//! `codex app-server generate-json-schema` に合わせる。子プロセスは
//! `location::build_launch` 経由でのみ起動する（WSL 対応）。
//!
//! 認証は起動した `codex` 自身に任せる。他ツールの認証ファイルは読まない。
//! 利用上限は `account/rateLimits/read` の成功応答と
//! `account/rateLimits/updated` 通知だけから取る。失敗したら何も出さず、
//! Supervisor 側は `UsageState::Unknown` のままになる。
//!
//! ## PermissionMode の対応
//!
//! | hisyocode            | approvalPolicy | sandbox              | approvalsReviewer |
//! |------------------|----------------|----------------------|-------------------|
//! | Supervised       | untrusted      | read-only            | user              |
//! | AutoEdits        | on-request     | workspace-write      | user              |
//! | AutoReview       | on-request     | workspace-write      | auto_review       |
//! | Auto             | never          | workspace-write      | user              |
//! | FullAccess       | never          | danger-full-access   | user              |
//!
//! Supervised と AutoEdits は承認を hisyocode へ届ける。Auto と FullAccess は
//! スキーマの `never` のため承認要求は来ない。
//!
//! ## 未検証（サインイン済みアカウントが要る）
//!
//! 実ターンの完了、承認の往復、`account/rateLimits/updated` の実値。
//! 箱では未認証の initialize と thread/start、および rateLimits/read の
//! 認証エラーまでを確認した（フィクスチャを同梱）。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use super::location::{build_launch, CommandSpec, HostOs, LaunchSpec, Location};
use super::rpc::{Incoming, RpcClient, RpcError, WireStyle};
use super::{
    prompt::PromptPart,
    bound, Adapter, AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest,
    Availability, Capabilities, DeltaStream, DETAIL_MAX_BYTES, HookStatus, ItemKind, ItemOutcome, ItemPhase,
    ITEM_TEXT_MAX_BYTES, Live, ProviderId, QuestionAnswer, RateLimitSnapshot, RateWindow, RunStatus, StartParams,
    TurnOutcome,
};
use crate::session::{PermissionMode, TokenUsage};

mod approval;
mod session;
mod stream;

use approval::{
    approval_request, decision_payload, is_approval_method, preapproved_hisyocode_tool, question_answers,
    render_id, user_input_response,
};
#[cfg(test)]
use approval::parse_user_input_questions;
use session::{
    apply_plan_turn, apply_turn_permission, find_in_path, start_live, thread_revert_params,
    turn_interrupt_params, turn_start_params_from_parts, turn_steer_params, version_of, wrap_plan_input,
};
#[cfg(all(test, unix))]
use session::handshake_thread;
#[cfg(test)]
use session::{
    app_server_launch, initialize_params, parse_thread_open, parse_version,
    permission_policy, thread_open_params,
};
#[cfg(windows)]
use session::version_of_args;
#[cfg(test)]
use session::turn_start_params;
pub(crate) use session::{
    SPEED_FEATURE_ARGS, handshake, native_codex_command, native_model, native_transcript,
    transcript_path,
};
pub(super) use session::probe_rate_limits;
use stream::{goal_updated, pump, rate_limits_from_value};
#[cfg(test)]
use stream::{guardian_protocol_action, map_item, map_notification, should_process_notification, Mapped};

const INIT_TIMEOUT: Duration = Duration::from_secs(15);
const OPEN_TIMEOUT: Duration = Duration::from_secs(45);
const MCP_TIMEOUT: Duration = Duration::from_secs(15);
const RATE_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_GRACE: Duration = Duration::from_secs(2);
const CLIENT_NAME: &str = "hisyocode";

/// `item/permissions/requestApproval` に deny 相当の列挙が無いので、
/// Decline / Cancel は空の権限プロファイルを返す（追加権限を与えない）。
/// `item/tool/requestUserInput` の実回答は `answer_input`（公式 answers マップ）。拒否・取消は空の answers。
pub struct CodexAdapter;

impl Default for CodexAdapter {
    fn default() -> Self {
        Self
    }
}

impl CodexAdapter {
    pub fn new() -> Self {
        Self
    }
}

impl Adapter for CodexAdapter {
    fn native_instructions(&self) -> bool { true }

    fn id(&self) -> ProviderId {
        ProviderId("codex".into())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume: true,
            fork: true,
            steer: true,
            interrupt: true,
            rollback: true,
            subagents: false,
            approvals: true,
            rate_limits: true,
            models: true,
            images: true,
            mid_turn_prompt: false,
            goal_pause: true,
        }
    }

    fn probe(&self) -> Availability {
        #[cfg(windows)]
        if let Some((path, prefix)) = crate::providers::provider_login::native_cli("codex") {
            return match version_of_args(&path, &prefix) {
                Ok(version) => Availability::Ready { version },
                Err(reason) => Availability::Broken { reason },
            };
        }
        match find_in_path("codex") {
            Some(path) => match version_of(&path) {
                Ok(version) => Availability::Ready { version },
                Err(reason) => Availability::Broken { reason },
            },
            None => match super::location::find_program_in_wsl("codex") {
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
        start_live(params, events)
    }
}

struct LiveState {
    native_id: Option<String>,
    current_turn: Option<String>,
    turn_model: Option<Arc<String>>,
    starting_turns: VecDeque<Arc<String>>,
    pending: HashMap<String, PendingApproval>,
    decisions: HashMap<String, ApprovalDecision>,
    unknown: AtomicU64,
    stopped: bool,
    permission_mode: Option<PermissionMode>,
    base_permission: PermissionMode,
    plan_mode: bool,
    /// `item/started` の fileChange の `changes`。承認の依頼が項目の ID で引く。
    file_changes: HashMap<String, Value>,
    /// 起動できなかった MCP サーバーの理由。
    mcp_errors: HashMap<String, String>,
}

struct PendingApproval {
    id: Value,
    method: String,
    params: Value,
}

#[derive(Default)]
struct TierCatalog(std::sync::OnceLock<Vec<crate::providers::model_catalog::Model>>);

impl TierCatalog {
    fn apply(&self, rpc: &RpcClient, body: &mut Value, model: Option<&str>, speed: Option<super::CodexSpeed>) {
        let Some(speed) = speed else { return };
        let id = speed.tier_id().filter(|_| {
            if self.0.get().is_none() {
                if let Ok(models) = crate::providers::model_catalog::codex_model_list(rpc) {
                    let _ = self.0.set(models);
                }
            }
            self.0.get().is_some_and(|models| models.iter()
                .find(|row| model.is_some_and(|id| row.matches_id(id)))
                .is_some_and(|row| row.service_tiers.contains(&speed)))
        });
        body["serviceTier"] = json!(id);
    }
}

struct CodexLive {
    tier_catalog: TierCatalog,
    current_model: Mutex<String>,
    rpc: Arc<RpcClient>,
    state: Arc<Mutex<LiveState>>,
    effort: Option<String>,
    location: Location,
    events: Sender<AgentEvent>,
}

fn parse_mcp_status_page(value: &Value) -> Result<(Vec<super::McpServerStatus>, Option<&str>), AgentError> {
    use crate::mcp_selection::{Server, Source, HISYOCODE_SERVER};
    use super::{McpConnection, McpServerStatus};

    let rows = value["data"].as_array().ok_or_else(|| AgentError::Protocol {
        message: "Codex の MCP 一覧を読み取れませんでした".into(),
    })?;
    let rows = rows.iter().filter_map(|row| {
        let name = row["name"].as_str()?;
        let connection = match row["runtimeStatus"].as_str() {
            Some("notStarted" | "starting") => Some(McpConnection::Pending),
            Some("connected") => Some(McpConnection::Connected),
            Some("failed" | "cancelled") => Some(McpConnection::Failed),
            Some("authenticationRequired") => Some(McpConnection::NeedsAuth),
            Some("disabled") => Some(McpConnection::Disabled),
            _ => None,
        };
        let server = if name == HISYOCODE_SERVER {
            Some(Server { source: Source::Hisyocode, name: name.into() })
        } else {
            row["pluginId"].as_str().map(|plugin| Server {
                source: Source::Plugin, name: format!("plugin:{plugin}:{name}"),
            })
        };
        Some(McpServerStatus {
            name: name.into(), connection, server,
            error: row["toolsError"].as_str().map(|error| super::bound(error, super::DETAIL_MAX_BYTES)),
        })
    }).collect();
    Ok((rows, value["nextCursor"].as_str()))
}

impl Live for CodexLive {
    fn has_active_work(&self) -> bool {
        let state = lock(&self.state);
        state.current_turn.is_some() || !state.starting_turns.is_empty() || !state.pending.is_empty()
    }

    fn mcp_status(&self) -> Result<Vec<super::McpServerStatus>, AgentError> {
        let thread = self.thread_id()?;
        let mut params = json!({"threadId": thread, "detail": "toolsAndAuthOnly"});
        let mut rows = Vec::new();
        loop {
            let response = self.rpc.request("mcpServerStatus/list", params.clone(), MCP_TIMEOUT)
                .map_err(|error| match error {
                    RpcError::Timeout => AgentError::Io {
                        message: format!("Codex から {} 秒以内に応答がありませんでした", MCP_TIMEOUT.as_secs()),
                    },
                    other => map_rpc(other),
                })?;
            let (page, cursor) = parse_mcp_status_page(&response)?;
            rows.extend(page);
            let Some(cursor) = cursor else {
                // 一覧の toolsError は起動に失敗した理由を含まない。
                let state = lock(&self.state);
                for row in &mut rows {
                    if row.connection == Some(super::McpConnection::Failed) && row.error.is_none() {
                        row.error = state.mcp_errors.get(&row.name).cloned();
                    }
                }
                return Ok(rows);
            };
            params["cursor"] = json!(cursor);
        }
    }

    fn reconnect_mcp(&self, _name: &str) -> Result<(), AgentError> {
        self.rpc.request("config/mcpServer/reload", Value::Null, MCP_TIMEOUT).map_err(map_rpc)?;
        Ok(())
    }

    fn authenticate_mcp(&self, name: &str) -> Result<Option<String>, AgentError> {
        let thread = self.thread_id()?;
        let response = self.rpc.request(
            "mcpServer/oauth/login", json!({"name": name, "threadId": thread}), MCP_TIMEOUT,
        ).map_err(map_rpc)?;
        Ok(response["authorizationUrl"].as_str().map(str::to_owned))
    }

    fn process_ids(&self) -> Option<(u32, Option<u32>)> {
        Some(self.rpc.process_ids())
    }

    fn native_session_id(&self) -> Option<String> {
        lock(&self.state).native_id.clone()
    }

    fn supports_images(&self) -> bool { true }

    fn set_permission_mode(&self, mode: &PermissionMode) -> Result<(), AgentError> {
        let mut state = lock(&self.state);
        if state.stopped { return Err(AgentError::NotRunning); }
        state.permission_mode = Some(mode.clone());
        Ok(())
    }

    fn send(&self, text: &str) -> Result<(), AgentError> {
        self.start_turn(text)
    }

    fn send_prompt(&self, parts: &[PromptPart]) -> Result<(), AgentError> {
        self.start_turn_parts(parts, &super::TurnOptions::default())
    }

    fn send_prompt_with_options(&self, parts: &[PromptPart], options: &super::TurnOptions) -> Result<(), AgentError> {
        self.start_turn_parts(parts, options)
    }

    fn retry_approval_review(&self, review: &crate::session::ApprovalReview) -> Result<(), AgentError> {
        let thread_id = self.thread_id()?;
        let event = review.denied_event.as_ref().filter(|_| review.can_retry() && review.thread_id == thread_id)
            .ok_or_else(|| AgentError::Rejected { message: "この操作の審査を頼めませんでした".into() })?;
        let _scope = crate::dlog::slow("codex.guardian.retry");
        self.rpc.request_until_closed("thread/approveGuardianDeniedAction",
            json!({ "threadId": thread_id, "event": event })).map_err(map_rpc)?;

        let request = format!(
            "自動審査で拒否された次の一件を確認しました。この操作だけ再試行してください。対象や内容が変わる場合は実行前に確認してください。\n{}",
            review.action_text(),
        );
        let active = lock(&self.state).current_turn.is_some();
        let result = if active { self.steer(&request) } else { self.start_turn(&request) };
        result.map_err(|error| AgentError::Rejected {
            message: format!("操作の確認は伝えましたが、再試行を頼めませんでした（{error}）"),
        })
    }

    fn set_goal(&self, objective: &str) -> Result<(), AgentError> {
        let objective = objective.trim();
        if objective.is_empty() {
            return Err(AgentError::Rejected {
                message: "目標を入力してください".into(),
            });
        }
        self.update_goal(json!({ "threadId": self.thread_id()?, "objective": objective, "origin": "user" }))
    }

    fn pause_goal(&self) -> Result<(), AgentError> {
        self.update_goal(json!({ "threadId": self.thread_id()?, "status": "paused", "origin": "user" }))
    }

    fn resume_goal(&self) -> Result<(), AgentError> {
        self.update_goal(json!({ "threadId": self.thread_id()?, "status": "active", "origin": "user" }))
    }

    fn clear_goal(&self) -> Result<(), AgentError> {
        self.rpc.request_until_closed(
            "thread/goal/clear", json!({ "threadId": self.thread_id()?, "origin": "user" }),
        ).map_err(map_rpc)?;
        let _ = self.events.send(AgentEvent::GoalCleared);
        Ok(())
    }

    fn compact(&self) -> Result<(), AgentError> {
        let thread_id = self.thread_id()?;
        self.rpc
            .request_until_closed(
                "thread/compact/start",
                serde_json::json!({ "threadId": thread_id }),
            )
            .map_err(map_rpc)?;
        Ok(())
    }

    fn revert(&self, before_turn_id: &str) -> Result<(), AgentError> {
        let (method, params) = thread_revert_params(&self.thread_id()?, before_turn_id)?;
        self.rpc
            .request_until_closed(method, params)
            .map_err(map_rpc)?;
        Ok(())
    }

    fn set_name(&self, name: &str) -> Result<(), AgentError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(AgentError::Rejected {
                message: "タイトルを入力してください".into(),
            });
        }
        let thread_id = self.thread_id()?;
        self.rpc
            .request_until_closed(
                "thread/name/set",
                serde_json::json!({ "threadId": thread_id, "name": name }),
            )
            .map_err(map_rpc)?;
        Ok(())
    }

    fn steer(&self, text: &str) -> Result<(), AgentError> {
        self.steer_prompt(&[PromptPart::Text(text.into())])
    }

    fn steer_prompt(&self, parts: &[PromptPart]) -> Result<(), AgentError> {
        let (thread_id, turn_id) = self.ids_for_turn()?;
        let mut params = turn_steer_params(&thread_id, &turn_id, parts, &self.location)?;
        if lock(&self.state).plan_mode {
            wrap_plan_input(&mut params);
        }
        match self.rpc.request_until_closed("turn/steer", params) {
            Ok(_) => Ok(()),
            Err(RpcError::Remote { code: -32601, .. }) => Err(AgentError::Unsupported { op: "steer".into() }),
            Err(error) => Err(map_rpc(error)),
        }
    }

    fn interrupt(&self) -> Result<(), AgentError> {
        let (thread_id, turn_id) = self.ids_for_turn()?;
        let params = turn_interrupt_params(&thread_id, &turn_id);
        self.rpc
            .request_until_closed("turn/interrupt", params)
            .map_err(map_rpc)?;
        Ok(())
    }

    fn respond(&self, approval_id: &str, decision: ApprovalDecision) -> Result<(), AgentError> {
        let pending = {
            let mut state = lock(&self.state);
            let pending = state
                .pending
                .remove(approval_id)
                .ok_or_else(|| AgentError::NotFound {
                    what: approval_id.to_string(),
                })?;
            state.decisions.insert(approval_id.to_string(), decision);
            pending
        };
        let result = decision_payload(&pending.method, decision, &pending.params);
        self.rpc.respond(&pending.id, result).map_err(map_rpc)?;
        let _ = self.events.send(AgentEvent::ApprovalResolved {
            approval_id: approval_id.to_string(),
            decision: Some(decision),
        });
        if lock(&self.state).pending.is_empty() {
            let _ = self.events.send(AgentEvent::Status {
                status: RunStatus::Running,
            });
        }
        Ok(())
    }

    fn answer_input(
        &self,
        approval_id: &str,
        answers: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<(), AgentError> {
        let pending = {
            let mut state = lock(&self.state);
            state
                .pending
                .remove(approval_id)
                .ok_or_else(|| AgentError::NotFound {
                    what: approval_id.to_string(),
                })?
        };
        if pending.method != "item/tool/requestUserInput" {
            let mut state = lock(&self.state);
            state.pending.insert(approval_id.to_string(), pending);
            return Err(AgentError::Rejected {
                message: "not a user input request".into(),
            });
        }
        self.rpc
            .respond(&pending.id, user_input_response(answers))
            .map_err(map_rpc)?;
        let answers = question_answers(&pending.params, answers);
        if !answers.is_empty() {
            let _ = self.events.send(AgentEvent::QuestionsAnswered { answers });
        }
        let _ = self.events.send(AgentEvent::ApprovalResolved {
            approval_id: approval_id.to_string(),
            decision: Some(ApprovalDecision::Accept),
        });
        if lock(&self.state).pending.is_empty() {
            let _ = self.events.send(AgentEvent::Status {
                status: RunStatus::Running,
            });
        }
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
        self.rpc.stop(STOP_GRACE)
    }
}

impl Drop for CodexLive {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl CodexLive {
    fn update_goal(&self, body: Value) -> Result<(), AgentError> {
        let reply = self.rpc.request_until_closed("thread/goal/set", body).map_err(map_rpc)?;
        if let Some(event) = goal_updated(&reply) {
            let _ = self.events.send(event);
        }
        Ok(())
    }

    fn ids_for_turn(&self) -> Result<(String, String), AgentError> {
        let state = lock(&self.state);
        if state.stopped {
            return Err(AgentError::NotRunning);
        }
        let thread_id = state.native_id.clone().ok_or(AgentError::NotRunning)?;
        let turn_id = state.current_turn.clone().ok_or(AgentError::NotRunning)?;
        Ok((thread_id, turn_id))
    }

    fn start_turn(&self, text: &str) -> Result<(), AgentError> {
        self.send_prompt(&[PromptPart::Text(text.to_string())])
    }

    fn start_turn_parts(&self, parts: &[PromptPart], options: &super::TurnOptions) -> Result<(), AgentError> {
        let thread_id = self.thread_id()?;
        let effort = options.effort.as_deref().or_else(|| {
            if options.model.is_none() { self.effort.as_deref() } else { None }
        });
        let mut params = turn_start_params_from_parts(&thread_id, parts, effort, &self.location)?;
        if let Some(model) = &options.model {
            params["model"] = json!(model);
        }
        let model = options.model.clone().unwrap_or_else(|| lock(&self.current_model).clone());
        self.tier_catalog.apply(&self.rpc, &mut params, Some(&model), options.service_tier);
        let (planning, mode) = {
            let mut state = lock(&self.state);
            let was_plan = state.plan_mode;
            if was_plan || options.plan_mode == Some(true) {
                if let Some(mode) = &options.permission_mode {
                    state.permission_mode = Some(mode.clone());
                }
            }
            if let Some(planning) = options.plan_mode {
                state.plan_mode = planning;
            }
            let mode = options.permission_mode.clone().or_else(|| state.permission_mode.clone())
                .or_else(|| (was_plan && !state.plan_mode).then(|| state.base_permission.clone()));
            (state.plan_mode, mode)
        };
        if planning {
            apply_plan_turn(&mut params);
        } else if let Some(mode) = mode {
            apply_turn_permission(&mut params, &mode);
        }
        // The RPC response and the turn notification are read on different threads.
        let starting = Arc::new(model.clone());
        lock(&self.state).starting_turns.push_back(starting.clone());
        if let Err(error) = self.rpc.request_until_closed("turn/start", params) {
            lock(&self.state).starting_turns.retain(|turn| !Arc::ptr_eq(turn, &starting));
            return Err(map_rpc(error));
        }
        *lock(&self.current_model) = model;
        Ok(())
    }

    fn thread_id(&self) -> Result<String, AgentError> {
        let state = lock(&self.state);
        if state.stopped {
            return Err(AgentError::NotRunning);
        }
        state.native_id.clone().ok_or(AgentError::NotRunning)
    }
}

fn map_rpc(err: RpcError) -> AgentError {
    match err {
        RpcError::Closed => AgentError::NotRunning,
        RpcError::Timeout => AgentError::Io { message: "Codex の応答待ちがタイムアウトしました".into() },
        RpcError::Remote { message, .. } => AgentError::Rejected { message },
        RpcError::Protocol { message } => AgentError::Protocol { message },
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}
#[cfg(test)]
mod tests;
