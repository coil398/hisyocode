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

const INIT_TIMEOUT: Duration = Duration::from_secs(15);
const THREAD_TIMEOUT: Duration = Duration::from_secs(15);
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
        if let Some((path, prefix)) = crate::provider_login::native_cli("codex") {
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
struct TierCatalog(std::sync::OnceLock<Vec<crate::model_catalog::Model>>);

impl TierCatalog {
    fn apply(&self, rpc: &RpcClient, body: &mut Value, model: Option<&str>, speed: Option<super::CodexSpeed>) {
        let Some(speed) = speed else { return };
        let id = speed.tier_id().filter(|_| {
            if self.0.get().is_none() {
                if let Ok(models) = crate::model_catalog::codex_model_list(rpc) {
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
            let response = self.rpc.request("mcpServerStatus/list", params.clone(), THREAD_TIMEOUT)
                .map_err(|error| match error {
                    RpcError::Timeout => AgentError::Io {
                        message: format!("Codex から {} 秒以内に応答がありませんでした", THREAD_TIMEOUT.as_secs()),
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
        self.rpc.request("config/mcpServer/reload", Value::Null, THREAD_TIMEOUT).map_err(map_rpc)?;
        Ok(())
    }

    fn authenticate_mcp(&self, name: &str) -> Result<Option<String>, AgentError> {
        let thread = self.thread_id()?;
        let response = self.rpc.request(
            "mcpServer/oauth/login", json!({"name": name, "threadId": thread}), THREAD_TIMEOUT,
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
pub(crate) fn transcript_path(codex: &Path, id: &str, started_at: Option<u64>) -> Option<PathBuf> {
    let id = uuid::Uuid::parse_str(id).ok()?;
    let suffix = format!("-{id}.jsonl");
    let sessions = codex.join("sessions");
    if let Some(at) = started_at {
        let day = sessions.join(crate::sys::local_date(at).replace('-', "/"));
        if let Some(path) = std::fs::read_dir(day).ok().into_iter().flatten().filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(&suffix) && entry.path().is_file())
            .map(|entry| entry.path())
        {
            return Some(path);
        }
    }
    [sessions, codex.join("archived_sessions")].into_iter().find_map(|root| {
        let mut visited = HashMap::new();
        walkdir::WalkDir::new(root).max_depth(4).follow_links(true).into_iter()
            .filter_entry(|entry| !entry.file_type().is_dir()
                || crate::scan::visit_session_dir(entry.path(), entry.depth(), &mut visited))
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(&suffix) && entry.path().is_file())
            .map(walkdir::DirEntry::into_path)
    })
}

pub(crate) fn native_transcript(
    home: &Path, location: &Location, id: &str, profile: Option<&str>, started_at: Option<u64>,
) -> Option<PathBuf> {
    let codex = match profile {
        Some(name) => crate::account_profiles::AccountHome::for_location(home, location).ok()?
            .resolve("codex", name).ok()?.host,
        None => crate::provider_paths::ProviderPaths::resolve(home, location).ok()?.codex().to_owned(),
    };
    transcript_path(&codex, id, started_at)
}

pub(crate) fn native_model(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    crate::events::find_from_log_end(file, |line| {
        if !line.windows(b"\"model\"".len()).any(|field| field == b"\"model\"") {
            return None;
        }
        let record = serde_json::from_slice::<Value>(line).ok()?;
        match record["type"].as_str()? {
            "turn_context" | "token_usage_record" => {}
            _ => return None,
        }
        let model = record["payload"]["model"].as_str()?.trim();
        crate::scan::usable_model(model).then(|| model.to_owned())
    }).ok().flatten()
}

pub(crate) const SPEED_FEATURE_ARGS: &[&str] = &[
    "-c", "features.fast_mode=true", "-c", "features.ultrafast_mode=true",
];

fn app_server_launch(
    location: &Location,
    cwd: Option<String>,
    host: HostOs,
    overrides: Vec<String>,
    profile: Option<&crate::account_profiles::ProfilePaths>,
    mcp_env: Vec<(String, String)>,
) -> Result<LaunchSpec, AgentError> {
    let mut env = super::location::agent_env(location);
    env.extend(mcp_env);
    let mut args = vec!["app-server".into()];
    args.extend(SPEED_FEATURE_ARGS.iter().map(|arg| (*arg).to_owned()));
    args.extend(overrides);
    let (program, args) = if matches!(location, Location::Native) {
        native_codex_command(args)
    } else {
        ("codex".into(), args)
    };
    let mut spec = CommandSpec { program, args, cwd, env };
    if let Some(profile) = profile {
        profile.configure("codex", location, &mut spec);
    }
    build_launch(location, &spec, host).map_err(|err| AgentError::Io {
        message: err.to_string(),
    })
}

pub(super) fn probe_rate_limits(location: &Location, account: Option<&str>) -> Result<Option<RateLimitSnapshot>, &'static str> {
    // Use an existing directory and account RPCs only. No thread or turn is created.
    let cwd = match location {
        Location::Native => None,
        Location::Wsl { .. } => Some("/".into()),
    };
    let profile = crate::account_profiles::selected(&crate::sys::home_dir(), location, "codex", account)
        .map_err(|_| "rate_probe_failed")?;
    let overrides = if profile.is_some() {
        ["-c", crate::account_profiles::CODEX_FILE_AUTH, "-c", r#"model_provider="openai""#].map(String::from).to_vec()
    } else {
        Vec::new()
    };
    let launch = app_server_launch(location, cwd, HostOs::current(), overrides, profile.as_ref(), Vec::new())
        .map_err(|_| "rate_probe_failed")?;
    let rpc = RpcClient::spawn(&launch, WireStyle::Lite).map_err(|_| "rate_probe_failed")?;
    handshake(&rpc).map_err(|_| "rate_probe_failed")?;
    // 未ログインは account が null で返る。通信失敗とは区別する。
    let signed_out = rpc.request("account/read", json!({"refreshToken": false}), INIT_TIMEOUT)
        .is_ok_and(|reply| reply.get("account").is_some_and(Value::is_null));
    if signed_out {
        return Err(super::limit_probe::NOT_SIGNED_IN);
    }
    request_rate_limits(&rpc).map_err(|_| "rate_probe_failed")
}

fn start_live(
    params: StartParams,
    events: Sender<AgentEvent>,
) -> Result<Box<dyn Live>, AgentError> {
    if params.resume_native_id.is_some() && params.fork_from_native_id.is_some() {
        return Err(AgentError::Protocol {
            message: "resume and fork cannot both be set".into(),
        });
    }
    let cwd = super::location::location_cwd(&params.cwd.to_string_lossy(), &params.location, HostOs::current())
        .map_err(|err| AgentError::Io {
            message: err.to_string(),
        })?;
    let home = crate::sys::home_dir();
    let profile = crate::account_profiles::selected(&home, &params.location, "codex", params.account_profile.as_deref())?;
    let endpoint = crate::mcp_selection::agent_endpoint(&params);
    let (mut overrides, mut mcp_env) = crate::mcp_selection::codex_launch(
        &home, &params.location, &params.cwd, profile.as_ref().map(|profile| profile.host.as_path()),
        endpoint.as_ref(),
    )?;
    if profile.is_some() {
        overrides.extend(["-c", crate::account_profiles::CODEX_FILE_AUTH, "-c", r#"model_provider="openai""#].map(String::from));
    }
    if let Some(endpoint) = endpoint {
        mcp_env.push((crate::mcp_selection::HISYOCODE_TOKEN_ENV.into(), endpoint.token));
    }
    let launch = app_server_launch(
        &params.location, Some(cwd.clone()), HostOs::current(), overrides, profile.as_ref(),
        mcp_env,
    )?;
    let rpc = Arc::new(RpcClient::spawn_for(&launch, WireStyle::Lite, "codex", &params)?);
    let incoming = match rpc.take_incoming() {
        Some(rx) => rx,
        None => {
            let _ = rpc.stop(Duration::ZERO);
            return Err(AgentError::Io {
                message: "incoming receiver missing".into(),
            });
        }
    };

    if let Err(err) = handshake(&rpc) {
        return Err(rpc.failed_start(err));
    }

    if params.account_profile.is_some() {
        let account = rpc.request("account/read", json!({"refreshToken": false}), INIT_TIMEOUT);
        // 問い合わせに失敗しただけなら起動を止めない。ChatGPT 以外と分かったときだけ断る。
        if account.is_ok_and(|reply| reply.pointer("/account/type").and_then(Value::as_str) != Some("chatgpt")) {
            return Err(rpc.failed_start(AgentError::Rejected {
                message: "選んだ Codex プロファイルで ChatGPT にログインしてください".into(),
            }));
        }
    }
    let tier_catalog = TierCatalog::default();
    let native_id = match handshake_thread(&rpc, &params, &cwd, &tier_catalog) {
        Ok(v) => v,
        Err(err) => return Err(rpc.failed_start(err)),
    };

    if let Err(err) = rpc.bind_session(&native_id.id) {
        return Err(rpc.failed_start(err));
    }

    let _ = events.send(AgentEvent::Started {
        native_session_id: native_id.id.clone(),
        model: native_id.model.clone(),
    });

    if let Some(title) = native_id.name {
        let _ = events.send(AgentEvent::Title { title });
    }

    if params.resume_native_id.is_some() {
        match rpc.request("thread/goal/get", json!({ "threadId": native_id.id }), INIT_TIMEOUT) {
            Ok(reply) => {
                let event = if reply.get("goal").is_some_and(Value::is_null) {
                    Some(AgentEvent::GoalCleared)
                } else {
                    goal_updated(&reply)
                };
                if let Some(event) = event {
                    let _ = events.send(event);
                }
            }
            Err(_) => crate::dlog::kv("codex.goal.get_failed", &[("thread", &native_id.id)]),
        }
    }

    let state = Arc::new(Mutex::new(LiveState {
        native_id: Some(native_id.id),
        current_turn: None, turn_model: None,
        starting_turns: VecDeque::new(),
        pending: HashMap::new(),
        decisions: HashMap::new(),
        unknown: AtomicU64::new(0),
        stopped: false,
        // Overrides are only needed after a change. The first turn inherits the
        // thread configuration, including its additional writable roots.
        permission_mode: None, base_permission: params.permission_mode.clone(), plan_mode: false,
        file_changes: HashMap::new(), mcp_errors: HashMap::new(),
    }));

    let pump_rpc = Arc::clone(&rpc);
    let pump_state = Arc::clone(&state);
    let pump_events = events.clone();
    let _ = thread::Builder::new()
        .name("codex-pump".into())
        .spawn(move || pump(incoming, pump_rpc, pump_state, pump_events));

    let rate_rpc = Arc::clone(&rpc);
    let rate_events = events.clone();
    let _ = thread::Builder::new()
        .name("codex-rate".into())
        .spawn(move || read_rate_limits(rate_rpc, rate_events));

    let live = CodexLive {
        rpc,
        state,
        current_model: Mutex::new(native_id.model),
        tier_catalog,
        effort: params.effort.clone(),
        location: params.location.clone(),
        events,
    };
    if let Some(prompt) = params.initial_prompt.as_deref() {
        if let Err(err) = live.start_turn(prompt) {
            let _ = live.stop();
            return Err(err);
        }
    }
    Ok(Box::new(live))
}

struct OpenedThread {
    id: String,
    model: String,
    name: Option<String>,
}

pub(crate) fn handshake(rpc: &RpcClient) -> Result<(), AgentError> {
    rpc.request("initialize", initialize_params(), INIT_TIMEOUT)
        .map_err(map_rpc)?;
    rpc.notify("initialized", json!({})).map_err(map_rpc)?;
    Ok(())
}

fn handshake_thread(
    rpc: &RpcClient,
    params: &StartParams,
    cwd: &str,
    tiers: &TierCatalog,
) -> Result<OpenedThread, AgentError> {
    let (method, mut body) = thread_open_params(params, cwd);
    tiers.apply(rpc, &mut body, params.model.as_deref(), params.service_tier);
    let result = rpc.request(method, body, THREAD_TIMEOUT).map_err(map_rpc)?;
    parse_thread_open(&result)
}

fn parse_thread_open(result: &Value) -> Result<OpenedThread, AgentError> {
    let thread = result.get("thread").unwrap_or(result);
    let id = thread
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| AgentError::Protocol {
            message: "thread/start response missing thread.id".into(),
        })?;
    let model = result
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| thread.get("model").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    Ok(OpenedThread {
        id: id.to_string(),
        model,
        name: thread["name"].as_str().and_then(crate::provider_titles::usable).map(str::to_owned),
    })
}

fn initialize_params() -> Value {
    json!({
        "clientInfo": {
            "name": CLIENT_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": { "experimentalApi": true }
    })
}

fn thread_revert_params(thread_id: &str, before_turn_id: &str) -> Result<(&'static str, Value), AgentError> {
    let before_turn_id = before_turn_id.trim();
    if before_turn_id.is_empty() {
        return Err(AgentError::Rejected { message: "ターンを選んでください".into() });
    }
    Ok(("thread/revert", json!({ "threadId": thread_id, "beforeTurnId": before_turn_id })))
}

fn thread_open_params(params: &StartParams, cwd: &str) -> (&'static str, Value) {
    let (policy, sandbox, reviewer) = permission_policy(&params.permission_mode);
    let mut body = json!({
        "cwd": cwd,
        "approvalPolicy": policy,
        "approvalsReviewer": reviewer,
        "sandbox": sandbox,
    });
    if let Some(instructions) = params.project_instructions() {
        body["developerInstructions"] = json!(instructions);
    }
    if !params.additional_folders.is_empty() {
        let folders: Vec<String> = if matches!(params.location, Location::Wsl { .. }) {
            params
                .additional_folders
                .iter()
                .map(|dir| {
                    super::location::location_cwd(dir, &params.location, HostOs::current())
                        .unwrap_or_else(|_| dir.clone())
                })
                .collect()
        } else {
            params.additional_folders.clone()
        };
        body["config"] = json!({
            "sandbox_workspace_write": { "writable_roots": folders }
        });
    }
    if let Some(model) = &params.model {
        body["model"] = json!(model);
    }
    if let Some(id) = &params.resume_native_id {
        body["threadId"] = json!(id);
        body["excludeTurns"] = json!(true);
        return ("thread/resume", body);
    }
    if let Some(id) = &params.fork_from_native_id {
        body["threadId"] = json!(id);
        body["excludeTurns"] = json!(true);
        return ("thread/fork", body);
    }
    ("thread/start", body)
}

fn apply_plan_turn(params: &mut Value) {
    apply_turn_permission(params, &PermissionMode::Supervised);
    wrap_plan_input(params);
}

fn wrap_plan_input(params: &mut Value) {
    if let Some(input) = params["input"].as_array_mut() {
        if let Some(text) = input.iter_mut().find(|part| part["type"] == "text") {
            text["text"] = json!(crate::plan_doc::wrap_planning_prompt(text["text"].as_str().unwrap_or_default()));
        } else {
            input.insert(0, json!({"type": "text", "text": crate::plan_doc::wrap_planning_prompt("")}));
        }
    }
}

fn apply_turn_permission(params: &mut Value, mode: &PermissionMode) {
    let (approval, _, reviewer) = permission_policy(mode);
    let sandbox = match mode {
        PermissionMode::Supervised => "readOnly",
        PermissionMode::AutoEdits | PermissionMode::AutoReview | PermissionMode::Auto => "workspaceWrite",
        PermissionMode::FullAccess => "dangerFullAccess",
    };
    params["approvalsReviewer"] = json!(reviewer);
    params["approvalPolicy"] = json!(approval);
    params["sandboxPolicy"] = json!({"type": sandbox});
}

/// Supervised は承認を必ず hisyocode へ届ける。
fn permission_policy(mode: &PermissionMode) -> (&'static str, &'static str, &'static str) {
    match mode {
        PermissionMode::Supervised => ("untrusted", "read-only", "user"),
        PermissionMode::AutoEdits => ("on-request", "workspace-write", "user"),
        PermissionMode::AutoReview => ("on-request", "workspace-write", "auto_review"),
        PermissionMode::Auto => ("never", "workspace-write", "user"),
        PermissionMode::FullAccess => ("never", "danger-full-access", "user"),
    }
}

#[cfg(test)]
fn turn_start_params(thread_id: &str, text: &str, effort: Option<&str>) -> Value {
    turn_start_params_from_parts(thread_id, &[PromptPart::Text(text.to_string())], effort, &Location::Native)
        .expect("text input")
}

fn turn_start_params_from_parts(
    thread_id: &str,
    parts: &[PromptPart],
    effort: Option<&str>,
    location: &Location,
) -> Result<Value, AgentError> {
    if parts.is_empty() {
        return Err(AgentError::Rejected {
            message: "空".into(),
        });
    }
    let input: Vec<Value> = parts
        .iter()
        .map(|part| match part {
            PromptPart::Text(text) => Ok(json!({ "type": "text", "text": text })),
            PromptPart::LocalImage { path } if matches!(location, Location::Wsl { .. }) => {
                let (mime, data) = super::prompt::encode_image(path)?;
                Ok(json!({ "type": "image", "url": format!("data:{mime};base64,{data}") }))
            }
            PromptPart::LocalImage { path } => {
                let path = if path.is_absolute() {
                    path.clone()
                } else {
                    std::env::current_dir()
                        .unwrap_or_default()
                        .join(path)
                };
                Ok(json!({
                    "type": "localImage",
                    "path": path.to_string_lossy(),
                }))
            }
        })
        .collect::<Result<Vec<_>, AgentError>>()?;
    let mut body = json!({
        "threadId": thread_id,
        "input": input,
    });
    if let Some(effort) = effort {
        body["effort"] = json!(effort);
    }
    Ok(body)
}

fn turn_interrupt_params(thread_id: &str, turn_id: &str) -> Value {
    json!({
        "threadId": thread_id,
        "turnId": turn_id,
    })
}

fn turn_steer_params(
    thread_id: &str, turn_id: &str, parts: &[PromptPart], location: &Location,
) -> Result<Value, AgentError> {
    let mut params = turn_start_params_from_parts(thread_id, parts, None, location)?;
    params["expectedTurnId"] = json!(turn_id);
    Ok(params)
}

fn request_rate_limits(rpc: &RpcClient) -> Result<Option<RateLimitSnapshot>, AgentError> {
    rpc.request("account/rateLimits/read", json!({}), RATE_TIMEOUT)
        .map(|value| rate_limits_from_value(&value))
        .map_err(map_rpc)
}

fn read_rate_limits(rpc: Arc<RpcClient>, events: Sender<AgentEvent>) {
    if let Ok(Some(snapshot)) = request_rate_limits(&rpc) {
        let _ = events.send(AgentEvent::RateLimits { snapshot });
    }
}
fn pump(
    incoming: Receiver<Incoming>,
    rpc: Arc<RpcClient>,
    state: Arc<Mutex<LiveState>>,
    events: Sender<AgentEvent>,
) {
    for msg in incoming {
        match msg {
            Incoming::Notification { method, params } => {
                let params = params.as_ref().unwrap_or(&Value::Null);
                let native_id = lock(&state).native_id.clone();
                if !should_process_notification(&method, params, native_id.as_deref()) {
                    continue;
                }
                if method == "mcpServer/startupStatus/updated" {
                    if let Some(name) = params["name"].as_str() {
                        let errors = &mut lock(&state).mcp_errors;
                        match params["error"].as_str() {
                            Some(error) => { errors.insert(name.to_owned(), bound(error, DETAIL_MAX_BYTES)); }
                            None => { errors.remove(name); }
                        }
                    }
                    continue;
                }
                if method == "item/started" {
                    if let Some(item) = params.get("item").filter(|item| item["type"] == "fileChange") {
                        if let (Some(id), Some(changes)) = (item["id"].as_str(), item.get("changes")) {
                            lock(&state).file_changes.insert(id.to_owned(), changes.clone());
                        }
                    }
                }
                if method == "item/completed" {
                    if let Some(id) = params.get("item").filter(|item| item["type"] == "fileChange").and_then(|item| item["id"].as_str()) {
                        lock(&state).file_changes.remove(id);
                    }
                }
                match map_notification(&method, params) {
                    Mapped::Event(event) => {
                        let event = attach_decision(&state, event);
                        apply_state(&state, &event);
                        let _ = events.send(event);
                    }
                    Mapped::Events(mut mapped) => {
                        // Bind the usage snapshot to the request before replay can apply
                        // a later thread/resume model. Resume also sends usage without a turn.
                        if let Some(AgentEvent::Usage { usage }) = mapped.first() {
                            let state = lock(&state);
                            if let Some(model) = state.turn_model.as_deref().filter(|m| !m.is_empty()) {
                                let record = crate::session::ReportedUsage {
                                    request: None, model: model.clone(), usage: usage.clone(),
                                    cost_usd: None, service_tier: None,
                                };
                                mapped.insert(1, AgentEvent::ReportedUsage { records: vec![record] });
                            }
                        }
                        for event in mapped {
                            let event = attach_decision(&state, event);
                            apply_state(&state, &event);
                            let _ = events.send(event);
                        }
                    }
                    Mapped::Ignore => {
                        lock(&state).unknown.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Incoming::Request { id, method, params } => {
                let params = params.unwrap_or(Value::Null);
                if method == "mcpServer/elicitation/request"
                    && params.pointer("/_meta/codex_approval_kind").and_then(Value::as_str) == Some("mcp_tool_call")
                {
                    if let Some((server, tool)) = preapproved_hisyocode_tool(&params) {
                        let _ = rpc.respond(&id, json!({"action":"accept"}));
                        crate::dlog::kv("codex-auto-approval", &[("server", server), ("tool", tool)]);
                        continue;
                    }
                    let approval_id = render_id(&id);
                    let request = approval_request(&approval_id, &method, &params, None);
                    lock(&state).pending.insert(approval_id, PendingApproval { id, method, params });
                    let _ = events.send(AgentEvent::Status { status: RunStatus::WaitingApproval });
                    let _ = events.send(AgentEvent::Approval { request });
                } else if is_approval_method(&method) {
                    let approval_id = render_id(&id);
                    let changes = params.get("itemId").and_then(Value::as_str)
                        .and_then(|item| lock(&state).file_changes.get(item).cloned());
                    let request = approval_request(&approval_id, &method, &params, changes.as_ref());
                    lock(&state).pending.insert(
                        approval_id,
                        PendingApproval { id, method, params },
                    );
                    let _ = events.send(AgentEvent::Status {
                        status: RunStatus::WaitingApproval,
                    });
                    let _ = events.send(AgentEvent::Approval { request });
                } else {
                    let _ = rpc.respond_error(&id, -32601, "unsupported");
                    lock(&state).unknown.fetch_add(1, Ordering::Relaxed);
                }
            }
            Incoming::Response { .. } => {}
            Incoming::Closed { code, stderr_tail } => {
                let unexpected = !lock(&state).stopped;
                if unexpected {
                    let message = if stderr_tail.is_empty() {
                        "codex exited".into()
                    } else {
                        bound(&stderr_tail, ITEM_TEXT_MAX_BYTES)
                    };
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

// Ignore notifications from child threads while preserving thread resolution events.
fn should_process_notification(method: &str, params: &Value, native_id: Option<&str>) -> bool {
    if method == "serverRequest/resolved" {
        return true;
    }
    !matches!((params["threadId"].as_str(), native_id), (Some(thread_id), Some(native_id)) if thread_id != native_id)
}

fn attach_decision(state: &Arc<Mutex<LiveState>>, event: AgentEvent) -> AgentEvent {
    match event {
        AgentEvent::ApprovalResolved { approval_id, decision } if decision.is_none() => {
            let stored = lock(state).decisions.remove(&approval_id);
            AgentEvent::ApprovalResolved { approval_id, decision: stored }
        }
        other => other,
    }
}

fn apply_state(state: &Arc<Mutex<LiveState>>, event: &AgentEvent) {
    let mut state = lock(state);
    match event {
        AgentEvent::TurnStarted { turn_id } => {
            state.turn_model = state.starting_turns.pop_front();
            state.current_turn = Some(turn_id.clone());
        }
        AgentEvent::TurnCompleted { .. } => {
            state.current_turn = None;
            state.turn_model = None;
        }
        AgentEvent::ApprovalResolved { approval_id, .. } => {
            state.pending.remove(approval_id);
        }
        _ => {}
    }
}

enum Mapped {
    Event(AgentEvent),
    Events(Vec<AgentEvent>),
    Ignore,
}

fn map_hook(method: &str, params: &Value) -> Mapped {
    let run = &params["run"];
    let (Some(id), Some(event)) = (run["id"].as_str(), run["eventName"].as_str()) else {
        return Mapped::Ignore;
    };
    let mut event = bound(event, DETAIL_MAX_BYTES);
    if let Some(first) = event.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    let turn_id = params["turnId"].as_str().unwrap_or("");
    let phase = if method == "hook/started" { ItemPhase::Started } else { ItemPhase::Completed };
    let status = match run["status"].as_str() {
        Some("running") => HookStatus::Running,
        Some("completed") => HookStatus::Succeeded,
        Some("blocked") => HookStatus::Blocked,
        Some("failed") => HookStatus::Failed,
        Some("stopped") => HookStatus::Stopped,
        _ => HookStatus::Unknown,
    };
    let label = run["statusMessage"].as_str().filter(|text| !text.is_empty())
        .or_else(|| run["sourcePath"].as_str()).unwrap_or("");
    let entries = run["entries"].as_array().into_iter().flatten();
    let output = entries.clone()
        .filter_map(|entry| entry["text"].as_str()).collect::<Vec<_>>().join("\n");
    let contexts = entries.filter(|entry| entry["kind"] == "context")
        .filter_map(|entry| crate::session_prompts::recorded_hook_context(&event, entry["text"].as_str()?))
        .enumerate()
        .map(|(index, context)| context.into_event(turn_id, format!("codex-hook-context:{turn_id}:{id}:{index}")));
    let firing = AgentEvent::Item {
        item_id: format!("codex-hook:{turn_id}:{id}"),
        turn_id: turn_id.to_owned(),
        phase,
        kind: ItemKind::Hook {
            event: event.clone(),
            label: bound(label, DETAIL_MAX_BYTES),
            status,
            source: run["sourcePath"].as_str().map(std::path::PathBuf::from),
            duration_ms: run["durationMs"].as_u64(),
        },
        text: bound(&output, DETAIL_MAX_BYTES),
        exit_code: None,
        outcome: None,
    };
    let mut contexts = contexts.peekable();
    if phase == ItemPhase::Completed && contexts.peek().is_some() {
        Mapped::Events(std::iter::once(firing).chain(contexts).collect())
    } else {
        Mapped::Event(firing)
    }
}

fn goal_updated(body: &Value) -> Option<AgentEvent> {
    let goal = serde_json::from_value(body.get("goal")?.clone()).ok()?;
    Some(AgentEvent::GoalUpdated { goal })
}

fn map_notification(method: &str, params: &Value) -> Mapped {
    match method {
        "thread/goal/updated" => goal_updated(params).map_or(Mapped::Ignore, Mapped::Event),
        "thread/goal/cleared" => Mapped::Event(AgentEvent::GoalCleared),
        "turn/started" => {
            let turn_id = turn_id_of(params).unwrap_or_default();
            if turn_id.is_empty() {
                Mapped::Ignore
            } else {
                Mapped::Event(AgentEvent::TurnStarted { turn_id })
            }
        }
        "turn/completed" => map_turn_completed(params),
        "hook/started" | "hook/completed" => map_hook(method, params),
        "item/autoApprovalReview/started" | "item/autoApprovalReview/completed" => map_approval_review(params),
        "guardianWarning" => params.get("message").and_then(Value::as_str).map_or(Mapped::Ignore, |message| {
            Mapped::Event(AgentEvent::GuardianWarning { message: bound(message, ITEM_TEXT_MAX_BYTES) })
        }),
        "item/started" => map_item(params, ItemPhase::Started),
        "item/completed" => map_item(params, ItemPhase::Completed),
        "item/agentMessage/delta" => map_delta(params, DeltaStream::Message),
        "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => {
            map_delta(params, DeltaStream::Reasoning)
        }
        "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
            map_delta(params, DeltaStream::CommandOutput)
        }
        "thread/name/updated" => {
            let title = params
                .get("threadName")
                .and_then(Value::as_str)
                .unwrap_or("");
            Mapped::Event(AgentEvent::Title {
                title: bound(title, ITEM_TEXT_MAX_BYTES),
            })
        }
        "thread/tokenUsage/updated" => {
            let Some(usage) = token_usage_from(params) else { return Mapped::Ignore };
            let mut events = vec![AgentEvent::Usage { usage }];
            if let Some(max) = params.pointer("/tokenUsage/modelContextWindow").and_then(Value::as_u64)
                .or_else(|| params.get("modelContextWindow").and_then(Value::as_u64)) {
                let used = params.pointer("/tokenUsage/last/totalTokens").and_then(Value::as_u64)
                    .or_else(|| params.pointer("/tokenUsage/total/totalTokens").and_then(Value::as_u64))
                    .unwrap_or(0);
                events.push(AgentEvent::ContextWindow {
                    context: crate::session::ContextWindow {
                        used, max: Some(max), auto_compact_threshold: None,
                    },
                });
            }
            Mapped::Events(events)
        }
        "account/rateLimits/updated" => {
            if let Some(snapshot) = rate_limits_from_value(params) {
                Mapped::Event(AgentEvent::RateLimits { snapshot })
            } else {
                Mapped::Ignore
            }
        }
        "thread/status/changed" => map_thread_status(params),
        "error" => {
            let message = params
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| params.get("message").and_then(Value::as_str))
                .unwrap_or("error");
            let will_retry = params
                .get("willRetry")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Mapped::Event(AgentEvent::Error {
                message: bound(message, ITEM_TEXT_MAX_BYTES),
                fatal: !will_retry,
            })
        }
        "warning" | "configWarning" | "deprecationNotice" => {
            let message = params
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(method);
            Mapped::Event(AgentEvent::Warning {
                message: bound(message, ITEM_TEXT_MAX_BYTES),
            })
        }
        "serverRequest/resolved" => {
            if let Some(id) = params.get("requestId") {
                Mapped::Event(AgentEvent::ApprovalResolved {
                    approval_id: render_id(id),
                    decision: None,
                })
            } else {
                Mapped::Ignore
            }
        }
        _ => Mapped::Ignore,
    }
}

fn map_approval_review(params: &Value) -> Mapped {
    use crate::session::{ApprovalReview, ApprovalReviewDecision};

    let parse = || {
        let turn_id = params["turnId"].as_str()?.to_owned();
        let thread_id = params["threadId"].as_str()?.to_owned();
        let id = params["reviewId"].as_str()?.to_owned();
        let action = params.get("action")?.as_object()?;
        let action = Value::Object(action.clone());
        let review = params.get("review")?;
        let decision = serde_json::from_value(review["status"].clone()).ok()?;
        let reason = review["rationale"].as_str().map(|reason| bound(reason, ITEM_TEXT_MAX_BYTES));
        let risk_level = review["riskLevel"].as_str().map(str::to_owned);
        let denied_event = (decision == ApprovalReviewDecision::Denied)
            .then(|| {
                Some(json!({
                    "id": id, "turn_id": turn_id, "target_item_id": params["targetItemId"],
                    "started_at_ms": params["startedAtMs"].as_i64()?,
                    "completed_at_ms": params["completedAtMs"], "status": "denied",
                    "rationale": reason, "risk_level": risk_level,
                    "user_authorization": review["userAuthorization"], "decision_source": params["decisionSource"],
                    "action": guardian_protocol_action(action.clone())?,
                }))
            })
            .flatten();
        Some(AgentEvent::ApprovalReview {
            turn_id, review: ApprovalReview { id, thread_id, decision, reason, risk_level, action, denied_event },
        })
    };
    parse().map_or(Mapped::Ignore, Mapped::Event)
}

// The approval RPC takes GuardianAssessmentEvent from codex-protocol, whose
// discriminants and fields differ from the v2 notification.
fn guardian_protocol_action(mut action: Value) -> Option<Value> {
    let fields = action.as_object_mut()?;
    let kind = match fields.get("type")?.as_str()? {
        "command" => "command",
        "execve" => "execve",
        "writeStdin" => "write_stdin",
        "applyPatch" => "apply_patch",
        "networkAccess" => "network_access",
        "mcpToolCall" => "mcp_tool_call",
        "requestPermissions" => "request_permissions",
        _ => return None,
    };
    fields.insert("type".into(), json!(kind));
    for (wire, protocol) in [
        ("approvalId", "approval_id"), ("processId", "process_id"),
        ("toolName", "tool_name"), ("connectorId", "connector_id"),
        ("connectorName", "connector_name"), ("toolTitle", "tool_title"),
    ] {
        if let Some(value) = fields.remove(wire) {
            fields.insert(protocol.into(), value);
        }
    }
    if fields.get("source").and_then(Value::as_str) == Some("unifiedExec") {
        fields.insert("source".into(), json!("unified_exec"));
    }
    if let Some(protocol) = fields.get_mut("protocol") {
        match protocol.as_str() {
            Some("socks5Tcp") => *protocol = json!("socks5_tcp"),
            Some("socks5Udp") => *protocol = json!("socks5_udp"),
            _ => {}
        }
    }
    if kind == "write_stdin" {
        let cwd = fields.get_mut("cwd")?;
        let path = cwd.as_str()?;
        let uri = if path.starts_with("file:") {
            url::Url::parse(path).ok()?
        } else if path.starts_with('/') {
            let mut uri = url::Url::parse("file:///").ok()?;
            {
                let mut segments = uri.path_segments_mut().ok()?;
                segments.clear();
                for segment in path.strip_prefix('/')?.split('/') {
                    segments.push(segment);
                }
            }
            uri
        } else {
            url::Url::from_file_path(path).ok()?
        };
        *cwd = json!(uri.as_str());
    }
    if kind == "request_permissions" {
        let permissions = fields.get_mut("permissions")?.as_object_mut()?;
        if let Some(mut filesystem) = permissions.remove("fileSystem") {
            if let Some(fs) = filesystem.as_object_mut() {
                if fs.get("entries").is_some_and(Value::is_array) {
                    fs.remove("read");
                    fs.remove("write");
                } else {
                    fs.remove("entries");
                }
                if let Some(depth) = fs.remove("globScanMaxDepth").filter(|depth| !depth.is_null()) {
                    fs.insert("glob_scan_max_depth".into(), depth);
                }
            }
            permissions.insert("file_system".into(), filesystem);
        }
    }
    Some(action)
}

fn map_turn_completed(params: &Value) -> Mapped {
    let turn = params.get("turn").unwrap_or(params);
    let turn_id = turn
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if turn_id.is_empty() {
        return Mapped::Ignore;
    }
    let status = turn.get("status").and_then(Value::as_str).unwrap_or("");
    let failed_message = || {
        turn.pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("failed")
    };
    let outcome = match status {
        "completed" => TurnOutcome::Completed,
        "interrupted" => TurnOutcome::Interrupted,
        "failed" => TurnOutcome::Failed {
            message: bound(failed_message(), ITEM_TEXT_MAX_BYTES),
        },
        _ if turn.get("error").is_some() => TurnOutcome::Failed {
            message: bound(failed_message(), ITEM_TEXT_MAX_BYTES),
        },
        _ => return Mapped::Ignore,
    };
    Mapped::Event(AgentEvent::TurnCompleted { turn_id, outcome })
}

fn map_item(params: &Value, phase: ItemPhase) -> Mapped {
    let item = params.get("item").unwrap_or(params);
    let item_id = item
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let typ = item.get("type").and_then(Value::as_str).unwrap_or("");
    if item_id.is_empty() || typ.is_empty() {
        return Mapped::Ignore;
    }
    let turn_id = params
        .get("turnId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if typ == "hookPrompt" {
        let mut contexts = Vec::new();
        if phase == ItemPhase::Completed {
            contexts.extend(crate::session_prompts::codex_hook_contexts(item).enumerate()
                .map(|(index, context)| context.into_event(&turn_id, format!("{item_id}:hook-context:{index}"))));
        }
        return Mapped::Events(contexts);
    }
    let images = if phase == ItemPhase::Completed {
        crate::conversation_image::codex_images(item)
    } else {
        Vec::new()
    };
    let (kind, text) = item_kind_text(typ, item);
    let text = if matches!(kind, ItemKind::UserMessage) { super::prompt::side_input(&text) } else { &text };
    let (exit_code, outcome) = item_result(typ, item);
    let event = AgentEvent::Item {
        turn_id,
        item_id,
        phase,
        kind,
        text: bound(text, ITEM_TEXT_MAX_BYTES),
        exit_code,
        outcome,
    };
    let preview = (phase == ItemPhase::Completed && matches!(typ, "mcpToolCall" | "dynamicToolCall"))
        .then(|| crate::conversation_preview::tool_event(
            params["turnId"].as_str().unwrap_or(""), item["id"].as_str().unwrap_or(""), item,
        )).flatten();
    let mapped = if !images.is_empty() {
        let image = AgentEvent::OutputImages {
            turn_id: params["turnId"].as_str().unwrap_or("").into(),
            item_id: item["id"].as_str().unwrap_or("").into(),
            images,
            tool: true,
        };
        Mapped::Events(vec![event, image])
    } else if typ == "collabAgentToolCall" {
        let mut report = collab_events(item);
        report.insert(0, event);
        Mapped::Events(report)
    } else if typ == "commandExecution" && phase == ItemPhase::Completed
        && item["aggregatedOutput"].as_str().is_some_and(|text| !text.is_empty())
    {
        let output = AgentEvent::Item {
            turn_id: params["turnId"].as_str().unwrap_or("").into(),
            item_id: item["id"].as_str().unwrap_or("").into(),
            phase,
            kind: ItemKind::Other { name: "tool_result".into() },
            text: bound(item["aggregatedOutput"].as_str().unwrap_or(""), ITEM_TEXT_MAX_BYTES),
            exit_code,
            outcome,
        };
        Mapped::Events(vec![event, output])
    } else if typ == "contextCompaction" && phase == ItemPhase::Started {
        Mapped::Events(vec![event, AgentEvent::Compacting { active: true }])
    } else if typ == "contextCompaction" && phase == ItemPhase::Completed {
        Mapped::Events(vec![event, AgentEvent::Compacting { active: false }, AgentEvent::ContextCompacted { context: None }])
    } else {
        Mapped::Event(event)
    };
    match (mapped, preview) {
        (Mapped::Event(event), Some(preview)) => Mapped::Events(vec![event, preview]),
        (Mapped::Events(mut events), Some(preview)) => {
            events.push(preview);
            Mapped::Events(events)
        }
        (mapped, _) => mapped,
    }
}

fn collab_events(item: &Value) -> Vec<AgentEvent> {
    use crate::subagents::Status;
    let spawn = item["tool"] == "spawnAgent";
    let receivers = item["receiverThreadIds"].as_array().into_iter().flatten().filter_map(Value::as_str);
    let states = item["agentsStates"].as_object().into_iter().flat_map(|states| states.keys().map(String::as_str));
    let ids: std::collections::BTreeSet<_> = receivers.chain(states).collect();
    ids.into_iter().filter_map(|id| {
        let state = &item["agentsStates"][id];
        let status = match state["status"].as_str() {
            Some("pendingInit" | "running") => Status::Running,
            Some("completed" | "shutdown") => Status::Completed,
            Some("interrupted" | "errored" | "notFound") => Status::Attention,
            None if spawn => Status::Running,
            _ => return None,
        };
        let prompt = spawn.then(|| item["prompt"].as_str()).flatten();
        Some(AgentEvent::Subagent {
            id: id.into(),
            title: prompt.and_then(|text| crate::titles::from_prompt(text)),
            status,
            summary: bound(state["message"].as_str().or(prompt).unwrap_or(""), ITEM_TEXT_MAX_BYTES),
            started: spawn,
        })
    }).collect()
}

fn item_result(typ: &str, item: &Value) -> (Option<i32>, Option<ItemOutcome>) {
    if !typ.eq_ignore_ascii_case("commandExecution") {
        return (None, None);
    }
    let exit_code = item
        .get("exitCode")
        .or_else(|| item.get("exit_code"))
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok());
    let status = item
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let outcome = match status.as_str() {
        "declined" | "rejected" | "denied" | "cancelled" | "canceled" => Some(ItemOutcome::Rejected),
        "failed" | "error" => Some(ItemOutcome::Failed),
        _ if exit_code.filter(|code| *code != 0).is_some() => Some(ItemOutcome::Failed),
        _ => None,
    };
    (exit_code, outcome)
}

#[cfg(test)]
#[test]
fn codex_live_user_item_removes_project_plan_and_handoff_wrappers() {
    let wrapped = crate::provider_switch::wrap_handoff_prompt("以前の履歴", "続けてください");
    let planned = crate::plan_doc::wrap_planning_prompt(&wrapped);
    for prompt in [
        planned.clone(),
        crate::agent_projects::wrap_prompt("共通の指示", &planned),
        crate::plan_doc::wrap_planning_prompt(&crate::agent_projects::wrap_prompt("共通の指示", &wrapped)),
    ] {
        let item = serde_json::json!({"content": [{"type": "text", "text": prompt}]});
        assert_eq!(item_kind_text("userMessage", &item), (ItemKind::UserMessage, "続けてください".into()));
    }
}

fn item_kind_text(typ: &str, item: &Value) -> (ItemKind, String) {
    match typ {
        "userMessage" => (
            ItemKind::UserMessage,
            crate::titles::strip_prompt_wrappers(&join_user_content(item.get("content"))),
        ),
        "agentMessage" => (
            ItemKind::AgentMessage,
            item.get("text").and_then(Value::as_str).unwrap_or("").into(),
        ),
        "reasoning" => (
            ItemKind::Reasoning,
            join_strings(item.get("summary"))
                .or_else(|| join_strings(item.get("content")))
                .unwrap_or_default(),
        ),
        "commandExecution" => (
            ItemKind::command(item.get("cwd").and_then(Value::as_str)),
            item.get("command").and_then(Value::as_str).unwrap_or("").into(),
        ),
        "fileChange" => (ItemKind::FileChange, file_change_text(item)),
        "imageGeneration" if item["savedPath"].is_string() => (
            ItemKind::FileChange, item["savedPath"].as_str().unwrap_or("").into(),
        ),
        "mcpToolCall" | "dynamicToolCall" => {
            let name = item
                .get("tool")
                .and_then(Value::as_str)
                .or_else(|| item.get("name").and_then(Value::as_str))
                .unwrap_or(typ);
            (ItemKind::ToolCall, name.to_string())
        }
        "plan" => (
            ItemKind::Plan,
            item.get("text").and_then(Value::as_str).unwrap_or("").into(),
        ),
        other => (ItemKind::Other { name: other.into() }, other.into()),
    }
}

fn join_user_content(content: Option<&Value>) -> String {
    let Some(Value::Array(items)) = content else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in items {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            parts.push(text);
        }
    }
    parts.join("\n")
}

fn join_strings(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::Array(items)) => {
            let parts: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn file_change_text(item: &Value) -> String {
    let Some(Value::Array(changes)) = item.get("changes") else {
        return String::new();
    };
    let paths: Vec<&str> = changes
        .iter()
        .filter_map(|c| c.get("path").and_then(Value::as_str))
        .collect();
    paths.join("\n")
}

fn map_delta(params: &Value, stream: DeltaStream) -> Mapped {
    let item_id = params
        .get("itemId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let text = params.get("delta").and_then(Value::as_str).unwrap_or("");
    if item_id.is_empty() {
        return Mapped::Ignore;
    }
    Mapped::Event(AgentEvent::Delta {
        turn_id: params
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        item_id,
        stream,
        text: bound(text, ITEM_TEXT_MAX_BYTES),
    })
}

fn map_thread_status(params: &Value) -> Mapped {
    let typ = params
        .pointer("/status/type")
        .and_then(Value::as_str)
        .or_else(|| params.get("status").and_then(Value::as_str));
    match typ {
        Some("idle") | Some("systemError") => Mapped::Event(AgentEvent::Status {
            status: RunStatus::Idle,
        }),
        Some("active") => {
            let waiting = params
                .pointer("/status/activeFlags")
                .or_else(|| params.get("activeFlags"))
                .and_then(Value::as_array)
                .is_some_and(|flags| {
                    flags.iter().any(|flag| {
                        matches!(
                            flag.as_str(),
                            Some("waitingOnApproval") | Some("waitingOnUserInput")
                        )
                    })
                });
            Mapped::Event(AgentEvent::Status {
                status: if waiting {
                    RunStatus::WaitingApproval
                } else {
                    RunStatus::Running
                },
            })
        }
        _ => Mapped::Ignore,
    }
}

fn token_usage_from(params: &Value) -> Option<TokenUsage> {
    let usage = params.get("tokenUsage")?;
    let last = usage.get("last").unwrap_or(usage);
    Some(TokenUsage {
        input: num(last, "inputTokens"),
        cached_input: num(last, "cachedInputTokens"),
        cache_write: num(last, "cacheWriteInputTokens"),
        output: num(last, "outputTokens"),
        reasoning: num(last, "reasoningOutputTokens"),
    })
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

fn rate_limits_from_value(value: &Value) -> Option<RateLimitSnapshot> {
    let snap = value.get("rateLimits").unwrap_or(value);
    if snap.get("limitId").and_then(Value::as_str).is_some_and(|id| id != "codex") {
        return None;
    }
    let plan = snap
        .get("planType")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut windows = Vec::new();
    let primary_minutes = if matches!(plan.as_deref(), Some("free" | "go")) { 43_200 } else { 300 };
    push_window(&mut windows, snap.get("primary"), primary_minutes);
    push_window(&mut windows, snap.get("secondary"), 10_080);
    if let Some(individual) = snap.get("individualLimit") {
        if let Some(remaining) = individual.get("remainingPercent").and_then(Value::as_f64) {
            let reset = individual.get("resetsAt").and_then(Value::as_i64).filter(|n| *n >= 0)
                .map(|n| (n as u64).saturating_mul(1000));
            windows.push(RateWindow {
                label: "Monthly credit limit".into(),
                used_percent: (100.0 - remaining.clamp(0.0, 100.0)) as f32,
                window_minutes: None,
                resets_at_ms: reset,
            });
        }
    }
    if windows.is_empty()
        && plan.is_none()
        && snap.get("primary").is_none()
        && snap.get("secondary").is_none()
    {
        return None;
    }
    Some(RateLimitSnapshot { windows, plan })
}

fn push_window(out: &mut Vec<RateWindow>, value: Option<&Value>, fallback_minutes: u32) {
    let Some(value) = value else {
        return;
    };
    if value.is_null() {
        return;
    }
    let Some(used) = value.get("usedPercent").and_then(Value::as_f64) else {
        return;
    };
    let window_minutes = value
        .get("windowDurationMins")
        .and_then(Value::as_u64)
        .or_else(|| {
            value
                .get("windowDurationMins")
                .and_then(Value::as_i64)
                .map(|n| n.max(0) as u64)
        })
        .and_then(|n| u32::try_from(n).ok()).unwrap_or(fallback_minutes);
    let label = match crate::usage::kind_for_duration(Some(window_minutes)) {
        "session" => "Session",
        "weekly" => "Weekly",
        _ => "Monthly",
    };
    let resets_at_ms = value
        .get("resetsAt")
        .and_then(Value::as_i64)
        .filter(|n| *n >= 0)
        .map(|n| (n as u64).saturating_mul(1000));
    out.push(RateWindow {
        label: label.into(),
        used_percent: used as f32,
        window_minutes: Some(window_minutes),
        resets_at_ms,
    });
}
fn preapproved_hisyocode_tool(params: &Value) -> Option<(&str, &str)> {
    let server = params.get("serverName")?.as_str()?;
    let tool = params.pointer("/_meta/tool_name")?.as_str()?;
    crate::mcp_selection::is_preapproved_hisyocode_tool(server, tool).then_some((server, tool))
}

fn is_approval_method(method: &str) -> bool {
    matches!(
        method,
        "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval"
            | "item/tool/requestUserInput"
            | "execCommandApproval"
            | "applyPatchApproval"
    )
}

fn approval_request(id: &str, method: &str, params: &Value, changes: Option<&Value>) -> ApprovalRequest {
    let turn_id = params
        .get("turnId")
        .and_then(Value::as_str)
        .or_else(|| params.get("conversationId").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let item_id = params
        .get("itemId")
        .and_then(Value::as_str)
        .or_else(|| params.get("callId").and_then(Value::as_str))
        .map(str::to_string);
    let reason = params.get("reason").and_then(Value::as_str);
    let (kind, detail) = match method {
        "mcpServer/elicitation/request" => {
            let server = params.get("serverName").and_then(Value::as_str).unwrap_or("MCP");
            let tool = params.pointer("/_meta/tool_name").and_then(Value::as_str).unwrap_or("tool");
            let summary = format!("MCP Tool {server} / {tool}");
            let detail = params.pointer("/_meta/tool_params").map(|value| {
                let json = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
                bound(&json, DETAIL_MAX_BYTES)
            });
            (ApprovalKind::Other { summary: bound(&summary, ITEM_TEXT_MAX_BYTES) }, detail)
        }
        "item/commandExecution/requestApproval" | "execCommandApproval" => {
            let command = params
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (
                ApprovalKind::Command { command, cwd },
                reason.map(|s| bound(s, DETAIL_MAX_BYTES)),
            )
        }
        "item/fileChange/requestApproval" => {
            let mut paths = Vec::new();
            if let Some(root) = params.get("grantRoot").and_then(Value::as_str) {
                if !root.is_empty() {
                    paths.push(root.to_string());
                }
            }
            let summary = reason.unwrap_or("file change").to_string();
            (
                ApprovalKind::FileChange {
                    summary: bound(&summary, ITEM_TEXT_MAX_BYTES),
                    paths,
                },
                reason.map(|s| bound(s, DETAIL_MAX_BYTES)),
            )
        }
        "applyPatchApproval" => {
            let paths = file_change_paths(params.get("fileChanges"));
            let summary = reason.unwrap_or("file change").to_string();
            (
                ApprovalKind::FileChange {
                    summary: bound(&summary, ITEM_TEXT_MAX_BYTES),
                    paths,
                },
                reason.map(|s| bound(s, DETAIL_MAX_BYTES)),
            )
        }
        "item/permissions/requestApproval" => {
            let summary = reason.unwrap_or("permissions").to_string();
            (
                ApprovalKind::Permissions {
                    summary: bound(&summary, ITEM_TEXT_MAX_BYTES),
                },
                reason.map(|s| bound(s, DETAIL_MAX_BYTES)),
            )
        }
        "item/tool/requestUserInput" => {
            let prompt = user_input_prompt(params);
            (
                ApprovalKind::UserInput {
                    prompt: bound(&prompt, ITEM_TEXT_MAX_BYTES),
                    questions: parse_user_input_questions(params),
                },
                None,
            )
        }
        other => (
            ApprovalKind::Other {
                summary: bound(other, ITEM_TEXT_MAX_BYTES),
            },
            None,
        ),
    };
    let diff = match method {
        "applyPatchApproval" => params.get("fileChanges").and_then(super::approval_diff::from_file_changes),
        "item/fileChange/requestApproval" => changes.and_then(super::approval_diff::from_item_changes),
        _ => None,
    };
    // 本文に理由を出す種類では、理由を重ねて出さない。
    let reason = reason
        .filter(|_| matches!(kind, ApprovalKind::Command { .. }))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| bound(text, DETAIL_MAX_BYTES));
    ApprovalRequest {
        id: id.to_string(),
        turn_id,
        item_id,
        kind,
        detail,
        reason,
        diff,
    }
}

fn file_change_paths(changes: Option<&Value>) -> Vec<String> {
    match changes {
        Some(Value::Object(map)) => map.keys().cloned().collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.get("path").and_then(Value::as_str).map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

fn user_input_prompt(params: &Value) -> String {
    let Some(Value::Array(questions)) = params.get("questions") else {
        return "user input".into();
    };
    questions
        .iter()
        .filter_map(|q| q.get("question").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}


fn parse_user_input_questions(params: &Value) -> Vec<crate::agent::InputQuestion> {
    let Some(Value::Array(questions)) = params.get("questions") else {
        return Vec::new();
    };
    questions
        .iter()
        .filter_map(|question| {
            let id = question.get("id").and_then(Value::as_str)?.to_string();
            let header = question
                .get("header")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let text = question
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let options = question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|opt| {
                    Some(crate::agent::InputOption {
                        label: opt.get("label").and_then(Value::as_str)?.to_string(),
                        description: opt
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    })
                })
                .collect();
            Some(crate::agent::InputQuestion {
                id: bound(&id, DETAIL_MAX_BYTES),
                header: bound(&header, DETAIL_MAX_BYTES),
                question: bound(&text, ITEM_TEXT_MAX_BYTES),
                options,
                is_secret: question
                    .get("isSecret")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                is_other: question
                    .get("isOther")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                multi_select: false,
            })
        })
        .collect()
}

/// 公式 `ToolRequestUserInputResponse`: `{ "answers": { "<id>": { "answers": ["…"] } } }`.
fn user_input_response(answers: &std::collections::BTreeMap<String, Vec<String>>) -> Value {
    let mut map = serde_json::Map::new();
    for (id, values) in answers {
        map.insert(id.clone(), json!({ "answers": values }));
    }
    json!({ "answers": map })
}

fn question_answers(params: &Value, answers: &BTreeMap<String, Vec<String>>) -> Vec<QuestionAnswer> {
    let questions = parse_user_input_questions(params);
    answers
        .iter()
        .filter_map(|(id, values)| {
            let values = values.iter().map(|value| value.trim()).filter(|value| !value.is_empty()).collect::<Vec<_>>();
            if values.is_empty() {
                return None;
            }
            let question = questions.iter().find(|question| question.id == *id);
            let text = question.map_or(id.as_str(), |question| question.question.as_str());
            let answer = if question.is_some_and(|question| question.is_secret) {
                "（伏せました）".to_string()
            } else {
                values.join(", ")
            };
            Some(QuestionAnswer {
                question: bound(text, ITEM_TEXT_MAX_BYTES),
                answer: bound(&answer, ITEM_TEXT_MAX_BYTES),
            })
        })
        .collect()
}

fn decision_payload(method: &str, decision: ApprovalDecision, params: &Value) -> Value {
    match method {
        "mcpServer/elicitation/request" => match decision {
            ApprovalDecision::Accept | ApprovalDecision::AcceptForSession => {
                let mut response = json!({"action":"accept"});
                if decision == ApprovalDecision::AcceptForSession
                    && params.pointer("/_meta/persist").and_then(Value::as_array)
                        .is_some_and(|values| values.iter().any(|value| value.as_str() == Some("session"))) {
                    response["_meta"] = json!({"persist":"session"});
                }
                response
            }
            ApprovalDecision::Decline => json!({"action":"decline"}),
            ApprovalDecision::Cancel => json!({"action":"cancel"}),
        },
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({ "decision": modern_decision(decision) })
        }
        "execCommandApproval" | "applyPatchApproval" => {
            json!({ "decision": legacy_decision(decision) })
        }
        "item/permissions/requestApproval" => permissions_payload(decision, params),
        "item/tool/requestUserInput" => user_input_response(&Default::default()),
        _ => json!({ "decision": modern_decision(decision) }),
    }
}

fn modern_decision(decision: ApprovalDecision) -> Value {
    match decision {
        ApprovalDecision::Accept => json!("accept"),
        ApprovalDecision::AcceptForSession => json!("acceptForSession"),
        ApprovalDecision::Decline => json!("decline"),
        ApprovalDecision::Cancel => json!("cancel"),
    }
}

fn legacy_decision(decision: ApprovalDecision) -> Value {
    match decision {
        ApprovalDecision::Accept => json!("approved"),
        ApprovalDecision::AcceptForSession => json!("approved_for_session"),
        ApprovalDecision::Decline => json!({ "denied": { "rejection": "declined" } }),
        ApprovalDecision::Cancel => json!("abort"),
    }
}

fn permissions_payload(decision: ApprovalDecision, params: &Value) -> Value {
    let requested = params.get("permissions").cloned().unwrap_or_else(|| json!({}));
    let scope = match decision {
        ApprovalDecision::AcceptForSession => "session",
        ApprovalDecision::Accept | ApprovalDecision::Decline | ApprovalDecision::Cancel => "turn",
    };
    let permissions = match decision {
        ApprovalDecision::Accept | ApprovalDecision::AcceptForSession => requested,
        ApprovalDecision::Decline | ApprovalDecision::Cancel => json!({}),
    };
    json!({ "permissions": permissions, "scope": scope })
}

fn render_id(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn turn_id_of(params: &Value) -> Option<String> {
    params
        .get("turn")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .or_else(|| params.get("turnId").and_then(Value::as_str))
        .map(str::to_string)
}

fn map_rpc(err: RpcError) -> AgentError {
    match err {
        RpcError::Closed | RpcError::Timeout => AgentError::NotRunning,
        RpcError::Remote { message, .. } => AgentError::Rejected { message },
        RpcError::Protocol { message } => AgentError::Protocol { message },
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    let names = if cfg!(windows) {
        vec![format!("{name}.exe"), name.to_string()]
    } else {
        vec![name.to_string()]
    };
    for dir in env::split_paths(&path) {
        for exe in &names {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub(crate) fn native_codex_command(args: Vec<String>) -> (String, Vec<String>) {
    #[cfg(windows)]
    if let Some((path, mut prefix)) = crate::provider_login::native_cli("codex") {
        prefix.extend(args);
        return (path.to_string_lossy().into_owned(), prefix);
    }
    ("codex".into(), args)
}

fn version_of(path: &std::path::Path) -> Result<String, String> {
    version_of_args(path, &[])
}

fn version_of_args(path: &std::path::Path, prefix: &[String]) -> Result<String, String> {
    crate::provider_probe::cached_version(path, prefix, || run_version(path, prefix))
}

fn run_version(path: &std::path::Path, prefix: &[String]) -> Result<String, String> {
    let output = crate::sys::cmd(path)
        .args(prefix)
        .arg("--version")
        .output()
        .map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "codex --version exited {}",
            output.status.code().unwrap_or(-1)
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_version(&text).ok_or_else(|| "empty version".into())
}

fn parse_version(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("codex-cli ") {
            return Some(rest.split_whitespace().next().unwrap_or(rest).to_string());
        }
    }
    let line = stdout.lines().next()?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_string())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;
    #[cfg(unix)]
    use std::sync::atomic::AtomicU64;
    #[cfg(unix)]
    use std::sync::{Arc, Mutex};
    #[cfg(unix)]
    use std::thread;

    fn ev(method: &str, params: Value) -> AgentEvent {
        match map_notification(method, &params) {
            Mapped::Event(event) => event,
            Mapped::Events(mut events) => events.remove(0),
            Mapped::Ignore => panic!("ignored {method} {params}"),
        }
    }

    fn ignored(method: &str, params: Value) -> bool {
        matches!(map_notification(method, &params), Mapped::Ignore)
    }

    #[test]
    fn codex_mcp_elicitation_maps_display_and_all_decisions() {
        let params = json!({
            "_meta": {"codex_approval_kind":"mcp_tool_call", "persist":["session","always"],
                "tool_name":"create_page", "tool_params":{"title":"hello","body":"world"}},
            "serverName":"notion", "threadId":"thread", "turnId":null
        });
        let request = approval_request("id", "mcpServer/elicitation/request", &params, None);
        assert!(matches!(request.kind, ApprovalKind::Other { summary } if summary == "MCP Tool notion / create_page"));
        assert!(request.detail.as_deref().unwrap().contains("\"title\": \"hello\""));
        for (decision, action) in [
            (ApprovalDecision::Accept, "accept"),
            (ApprovalDecision::AcceptForSession, "accept"),
            (ApprovalDecision::Decline, "decline"),
            (ApprovalDecision::Cancel, "cancel"),
        ] {
            let response = decision_payload("mcpServer/elicitation/request", decision, &params);
            assert_eq!(response["action"], action);
            assert_eq!(response["_meta"]["persist"], if decision == ApprovalDecision::AcceptForSession { json!("session") } else { Value::Null });
        }
        assert_eq!(preapproved_hisyocode_tool(&params), None);
        for tool in [
            "hisyocode_project_memory_read",
            "hisyocode_project_memory_save",
            "hisyocode_project_status",
            "hisyocode_project_task_start",
            "hisyocode_project_task_send",
            "hisyocode_project_task_close",
            "hisyocode_providers_list",
        ] {
            let request = json!({"serverName":"hisyocode","_meta":{"tool_name":tool}});
            assert_eq!(preapproved_hisyocode_tool(&request), Some(("hisyocode", tool)));
        }
        let delete = json!({"serverName":"hisyocode","_meta":{"tool_name":"hisyocode_project_memory_delete"}});
        assert_eq!(preapproved_hisyocode_tool(&delete), None);
        let no_session = json!({"_meta":{"persist":["always"]}});
        assert!(decision_payload("mcpServer/elicitation/request", ApprovalDecision::AcceptForSession, &no_session).get("_meta").is_none());
    }

    #[test]
    fn command_output_does_not_emit_preview_events() {
        let Mapped::Events(events) = map_notification("item/completed", &json!({
            "turnId":"turn",
            "item":{
                "id":"command","type":"commandExecution","status":"completed","command":"cat README.md",
                "aggregatedOutput":"```html\n<h1>README</h1>\n```"
            }
        })) else {
            panic!("expected command and output events");
        };
        assert!(events.iter().all(|event| !matches!(event, AgentEvent::OutputPreviews { .. })));
    }

    #[test]
    fn auto_review_write_stdin_converts_posix_cwd_independent_of_host_os() {
        for (path, expected) in [
            ("/home/user/repo", "file:///home/user/repo"),
            ("/home/user/my project", "file:///home/user/my%20project"),
            ("/home/user/100% done/repo", "file:///home/user/100%25%20done/repo"),
        ] {
            let action = guardian_protocol_action(json!({"type":"writeStdin","cwd":path,"stdin":"x"})).unwrap();
            assert_eq!(action["cwd"], expected);
        }
    }

    #[test]
    fn notification_thread_filter_keeps_parent_and_unscoped_events() {
        assert!(should_process_notification(
            "turn/started",
            &json!({"threadId":"parent"}),
            Some("parent"),
        ));
        assert!(!should_process_notification(
            "turn/started",
            &json!({"threadId":"child"}),
            Some("parent"),
        ));
        assert!(should_process_notification(
            "account/rateLimits/updated",
            &json!({}),
            Some("parent"),
        ));
        assert!(should_process_notification(
            "serverRequest/resolved",
            &json!({"threadId":"child"}),
            Some("parent"),
        ));
    }

    #[test]
    fn project_instructions_are_in_each_thread_open_request() {
        let mut params = sample_start("/project");
        params.project = Some(super::super::ProjectLaunch { id: "project".into(), instructions: Some("共通の指示".into()), coordinator: false });
        for (method, resume, fork) in [
            ("thread/start", None, None),
            ("thread/resume", Some("resume"), None),
            ("thread/fork", None, Some("fork")),
        ] {
            params.resume_native_id = resume.map(str::to_owned);
            params.fork_from_native_id = fork.map(str::to_owned);
            let (sent, body) = thread_open_params(&params, "/project");
            assert_eq!(sent, method);
            assert_eq!(body["developerInstructions"], "共通の指示");
        }
        let serialized = serde_json::to_value(&params).unwrap();
        assert_eq!(serialized["project"], json!({"id": "project", "coordinator": false}));
        let saved: super::super::ProjectLaunch = serde_json::from_value(json!({"id": "project"})).unwrap();
        assert!(!saved.coordinator);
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

    #[cfg(not(windows))]
    #[test]
    fn maps_hook_notifications_and_keeps_repeated_runs_in_one_turn() {
        use crate::agent::{ThreadEvent, ThreadId};
        use crate::session::TurnItem;
        let hook = |method, status, output| {
            match map_notification(method, &json!({
                "threadId": "native", "turnId": "turn",
                "run": {
                    "id": "pre_tool_use:0:/tmp/hooks.json", "eventName": "preToolUse",
                    "handlerType": "command", "executionMode": "sync", "scope": "turn",
                    "sourcePath": "/tmp/hooks.json", "source": "user", "displayOrder": 0,
                    "status": status, "startedAt": 10, "durationMs": if status == "running" { None } else { Some(25) }, "entries": output,
                },
            })) {
                Mapped::Event(event) => vec![event],
                Mapped::Events(events) => events,
                Mapped::Ignore => panic!("hook notification was ignored"),
            }
        };
        let events = [
            vec![AgentEvent::TurnStarted { turn_id: "turn".into() }],
            hook("hook/started", "running", json!([])),
            hook("hook/completed", "completed", json!([])),
            hook("hook/started", "running", json!([])),
            hook("hook/completed", "blocked", json!([{ "kind": "feedback", "text": "denied" }])),
            hook("hook/completed", "completed", json!([
                { "kind": "warning", "text": "warning output" },
                { "kind": "context", "text": "injected context" },
            ])),
        ].into_iter().flatten().enumerate().map(|(i, event)| ThreadEvent {
            thread_id: ThreadId("app".into()), seq: i as u64, at_ms: i as u64, event,
        }).collect::<Vec<_>>();
        let session = crate::event_replay::session_from_events("app", None, &events);
        let [TurnItem::Hook(first), TurnItem::Hook(second), TurnItem::Hook(third), TurnItem::HookContext(context)] =
            session.turns[0].items.as_slice() else { panic!("expected three hook runs and one context item") };
        assert_eq!(first.event, "PreToolUse");
        assert_eq!(first.label, "/tmp/hooks.json");
        assert_eq!(first.status, HookStatus::Succeeded);
        assert_eq!(first.exit_code, None);
        assert_eq!(first.source.as_deref(), Some(std::path::Path::new("/tmp/hooks.json")));
        assert_eq!(first.duration_ms, Some(25));
        assert_eq!(second.status, HookStatus::Blocked);
        assert_eq!(second.output, "denied");
        assert_eq!(third.output, "warning output\ninjected context");
        assert_eq!(context.event, "PreToolUse");
        assert_eq!(context.text, "injected context");
    }

    #[test]
    fn hook_prompt_item_maps_to_context_instead_of_an_unknown_tool() {
        let item = json!({"turnId": "turn", "item": {
            "type": "hookPrompt", "id": "prompt",
            "fragments": [{"text": "追加の指示", "hookRunId": "user_prompt_submit:0:/tmp/hooks.json"}],
        }});
        let Mapped::Events(events) = map_notification("item/completed", &item) else { panic!("expected context") };
        assert!(matches!(events.as_slice(), [
            AgentEvent::Item { kind: ItemKind::HookContext { event }, text, turn_id, .. }
        ] if event == "UserPromptSubmit" && text == "追加の指示" && turn_id == "turn"));
        assert!(matches!(map_notification("item/started", &item), Mapped::Events(events) if events.is_empty()));
    }

    #[test]
    fn rate_limit_probe_uses_the_selected_wsl_launch() {
        for distro in ["Ubuntu", "Debian"] {
            let location = Location::Wsl { distro: distro.into() };
            let launch = app_server_launch(&location, Some("/".into()), HostOs::Windows, Vec::new(), None, Vec::new()).unwrap();
            assert_eq!(launch.program, "wsl.exe");
            assert_eq!(&launch.args[..4], ["-d", distro, "--cd", "/"]);
            assert!(launch.args.ends_with(
                &["codex", "app-server"]
                    .into_iter()
                    .chain(SPEED_FEATURE_ARGS.iter().copied())
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
            ));
            assert_eq!(launch.cwd, None);
        }
    }

    #[test]
    fn mcp_selection_codex_passes_the_token_to_the_wsl_process() {
        let location = Location::Wsl { distro: "Ubuntu".into() };
        let launch = app_server_launch(
            &location, Some("/".into()), HostOs::Windows, Vec::new(), None,
            vec![(crate::mcp_selection::HISYOCODE_TOKEN_ENV.into(), "hym_fixture".into())],
        ).unwrap();
        assert!(launch.args.iter().all(|arg| !arg.contains("hym_fixture")));
        assert!(launch.env.iter().any(|(key, value)| key == "WSLENV" && value.contains("HISYOCODE_MCP_TOKEN/u")));
        assert!(launch.env.iter().any(|(key, value)| key == "HISYOCODE_MCP_TOKEN" && value == "hym_fixture"));
        assert!(!format!("{launch:?}").contains("hym_fixture"));
    }

    #[test]
    fn codex_collaboration_events_report_spawned_children_and_later_states() {
        let payload = |tool, states| json!({
            "turnId": "t",
            "item": {"id": "tool", "type": "collabAgentToolCall", "tool": tool,
                "receiverThreadIds": ["child"], "prompt": "Inspect files", "agentsStates": states}
        });
        let spawn = payload("spawnAgent", json!({"child":{"status":"running"}}));
        let wait = payload("wait", json!({"child":{"status":"completed","message":"Reviewed"}}));
        let Mapped::Events(started) = map_notification("item/completed", &spawn) else { panic!() };
        let Mapped::Events(completed) = map_notification("item/completed", &wait) else { panic!() };
        use crate::subagents::Status::{Completed, Running};
        assert!(matches!(&started[1], AgentEvent::Subagent {
            id, title: Some(title), status: Running, started: true, ..
        } if id == "child" && title == "Inspect files"));
        assert!(matches!(&completed[1], AgentEvent::Subagent {
            id, summary, status: Completed, started: false, ..
        } if id == "child" && summary == "Reviewed"));
    }

    #[test]
    fn auto_review_open_and_turn_overrides() {
        let mut start = sample_start("/project");
        start.permission_mode = PermissionMode::AutoReview;
        for method in ["thread/start", "thread/resume", "thread/fork"] {
            start.resume_native_id = (method == "thread/resume").then(|| "thread".into());
            start.fork_from_native_id = (method == "thread/fork").then(|| "thread".into());
            let (sent, params) = thread_open_params(&start, "/project");
            assert_eq!(sent, method);
            assert_eq!(params["approvalPolicy"], "on-request");
            assert_eq!(params["sandbox"], "workspace-write");
            assert_eq!(params["approvalsReviewer"], "auto_review");
        }
        let mut turn = turn_start_params("thread", "hello", None);
        for (mode, policy, reviewer) in [
            (PermissionMode::AutoReview, "on-request", "auto_review"),
            (PermissionMode::AutoEdits, "on-request", "user"),
            (PermissionMode::Auto, "never", "user"),
        ] {
            apply_turn_permission(&mut turn, &mode);
            assert_eq!(turn["sandboxPolicy"], json!({"type":"workspaceWrite"}));
            assert_eq!(turn["approvalPolicy"], policy);
            assert_eq!(turn["approvalsReviewer"], reviewer);
        }
    }

    #[cfg(unix)]
    #[test]
    fn codex_plan_prefix_is_removed_from_live_user_messages() {
        let original = "  計画してください\n\n- 条件\n";
        for text in [crate::plan_doc::wrap_planning_prompt(original), original.to_owned()] {
            let item = json!({"id": "user-1", "type": "userMessage", "content": [
                {"type": "text", "text": text}
            ]});
            assert!(matches!(map_item(&item, ItemPhase::Completed),
                Mapped::Event(AgentEvent::Item { kind: ItemKind::UserMessage, text, .. })
                    if text == original));
        }
    }

    #[test]
    fn side_context_is_removed_before_bounding_user_messages() {
        let prompt = format!(
            "<hisyocode-session-context title=\"相談\">\n{}\n</hisyocode-session-context>\n\n\
             <hisyocode-diff-context title=\"差分\">\n+変更\n</hisyocode-diff-context>\n\n確認して",
            "長い会話".repeat(2000),
        );
        let item = json!({"id": "user-1", "type": "userMessage", "content": [
            {"type": "text", "text": prompt}
        ]});
        assert!(matches!(map_item(&item, ItemPhase::Completed),
            Mapped::Event(AgentEvent::Item { kind: ItemKind::UserMessage, text, .. })
                if text == "確認して"));
        let old = bound(&prompt, ITEM_TEXT_MAX_BYTES);
        assert_eq!(crate::agent::prompt::side_input(&old), "");
    }

    #[test]
    fn codex_plan_turns_are_read_only_until_explicitly_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("plan-wire.jsonl");
        let script_path = dir.path().join("mock-plan-server.py");
        let script = r#"import json, sys
sys.stdin.reconfigure(encoding="utf-8")
sys.stdout.reconfigure(encoding="utf-8")
with open(sys.argv[1], "w", encoding="utf-8") as log:
    for line in sys.stdin:
        request = json.loads(line)
        log.write(line); log.flush()
        print(json.dumps({"id": request["id"], "result": {}}), flush=True)
"#;
        fs::write(&script_path, script).unwrap();
        let program = if cfg!(windows) {
            std::env::var_os("PATH")
                .into_iter()
                .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
                .find(|dir| {
                    !dir.to_string_lossy().to_lowercase().contains("windowsapps")
                        && dir.join("python.exe").is_file()
                        && std::fs::metadata(dir.join("python.exe")).ok().is_some_and(|m| m.len() > 0)
                })
                .map(|dir| dir.join("python.exe").to_string_lossy().into_owned())
                .unwrap_or_else(|| "python".into())
        } else {
            "python3".into()
        };
        let spec = super::super::location::LaunchSpec {
            program,
            args: vec!["-u".into(), script_path.to_string_lossy().into_owned(), log.to_string_lossy().into_owned()],
            cwd: None, env: vec![("PYTHONUTF8".into(), "1".into()), ("PYTHONIOENCODING".into(), "utf-8".into())],
        };
        let (events, _rx) = mpsc::channel();
        let live = CodexLive {
            rpc: Arc::new(RpcClient::spawn(&spec, WireStyle::Lite).unwrap()),
            state: Arc::new(Mutex::new(LiveState {
                native_id: Some("thread-1".into()), current_turn: None, turn_model: None, starting_turns: VecDeque::new(), pending: HashMap::new(),
                decisions: HashMap::new(), unknown: AtomicU64::new(0), stopped: false,
                permission_mode: Some(PermissionMode::AutoReview), base_permission: PermissionMode::FullAccess,
                plan_mode: false, file_changes: HashMap::new(), mcp_errors: HashMap::new(),
            })),
            current_model: Mutex::new("gpt-test".into()), tier_catalog: TierCatalog::default(),
            effort: None, location: Location::Native, events,
        };
        for (plan_mode, text) in [(Some(true), "plan this"), (None, "answer"), (Some(false), "work")] {
            live.send_prompt_with_options(&[PromptPart::Text(text.into())], &super::super::TurnOptions {
                plan_mode, ..Default::default()
            }).unwrap();
        }
        lock(&live.state).permission_mode = None;
        for (plan_mode, text) in [(Some(true), "plan again"), (Some(false), "work with startup permissions")] {
            live.send_prompt_with_options(&[PromptPart::Text(text.into())], &super::super::TurnOptions {
                plan_mode, ..Default::default()
            }).unwrap();
        }
        live.stop().unwrap();
        let requests: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(requests.len(), 5);
        for (row, text) in [&requests[0], &requests[1], &requests[3]].into_iter().zip(["plan this", "answer", "plan again"]) {
            let params = &row["params"];
            assert_eq!(params["input"][0]["text"], crate::plan_doc::wrap_planning_prompt(text));
            assert_eq!(params["approvalPolicy"], "untrusted");
            assert_eq!(params["sandboxPolicy"], json!({"type":"readOnly"}));
            assert_eq!(params["approvalsReviewer"], "user");
        }
        let work = &requests[2]["params"];
        assert_eq!(work["input"][0]["text"], "work");
        assert_eq!(work["approvalPolicy"], "on-request");
        assert_eq!(work["sandboxPolicy"], json!({"type":"workspaceWrite"}));
        assert_eq!(work["approvalsReviewer"], "auto_review");
        let work = &requests[4]["params"];
        assert_eq!(work["input"][0]["text"], "work with startup permissions");
        assert_eq!(work["approvalPolicy"], "never");
        assert_eq!(work["sandboxPolicy"], json!({"type":"dangerFullAccess"}));
        assert_eq!(work["approvalsReviewer"], "user");
    }

    #[test]
    fn permission_mode_maps_to_schema_enums() {
        assert_eq!(
            permission_policy(&PermissionMode::Supervised),
            ("untrusted", "read-only", "user")
        );
        assert_eq!(
            permission_policy(&PermissionMode::AutoEdits),
            ("on-request", "workspace-write", "user")
        );
        assert_eq!(
            permission_policy(&PermissionMode::Auto),
            ("never", "workspace-write", "user")
        );
        assert_eq!(
            permission_policy(&PermissionMode::FullAccess),
            ("never", "danger-full-access", "user")
        );
    }

    #[test]
    fn token_usage_updated_maps_context_window_from_provider_event() {
        let mapped = map_notification("thread/tokenUsage/updated", &json!({
            "tokenUsage": {
                "last": { "inputTokens": 1200, "cachedInputTokens": 300, "totalTokens": 1500 },
                "modelContextWindow": 258400
            }
        }));
        let Mapped::Events(events) = mapped else { panic!("expected usage and context events") };
        assert!(matches!(events[0], AgentEvent::Usage { .. }));
        assert!(matches!(events[1], AgentEvent::ContextWindow { context: crate::session::ContextWindow { used: 1500, max: Some(258400), .. } }));
    }

    #[test]
    fn codex_fork_and_revert_address_the_native_thread_and_turn() {
        let params = StartParams { fork_from_native_id: Some("source".into()), ..sample_start("/tmp/example") };
        let (method, body) = thread_open_params(&params, "/tmp/example");
        assert_eq!(method, "thread/fork");
        assert_eq!(body["excludeTurns"], true);
        assert_eq!(body["threadId"], "source");
        let (method, body) = thread_revert_params("fork", "turn-2").unwrap();
        assert_eq!(method, "thread/revert");
        assert_eq!(body, json!({"threadId":"fork","beforeTurnId":"turn-2"}));
    }

    #[test]
    fn codex_message_deltas_and_completion_share_one_transcript_item() {
        let mut events = Vec::new();
        for (method, payload) in [
            ("turn/started", json!({"turn":{"id":"turn"}})),
            ("item/agentMessage/delta", json!({"turnId":"turn","itemId":"answer","delta":"part "})),
            ("item/agentMessage/delta", json!({"turnId":"turn","itemId":"answer","delta":"one"})),
            ("item/completed", json!({"turnId":"turn","item":{"id":"answer","type":"agentMessage","text":"final"}})),
        ] {
            let Mapped::Event(event) = map_notification(method, &payload) else { panic!("{method}") };
            events.push(super::super::ThreadEvent {
                thread_id: super::super::ThreadId("h-codex".into()), seq: events.len() as u64 + 1, at_ms: 0, event,
            });
        }
        let view = |events| crate::event_replay::session_from_events("h-codex", None, events);
        assert!(matches!(&view(&events[..3]).turns[0].items[..],
            [crate::session::TurnItem::AssistantMessage { text }] if text == "part one"));
        assert!(matches!(&view(&events).turns[0].items[..],
            [crate::session::TurnItem::AssistantMessage { text }] if text == "final"));
    }

    #[test]
    fn workspace_folders_extend_the_codex_workspace_write_sandbox() {
        let mut params = sample_start("/project");
        params.additional_folders.push("/shared".into());
        let (_, body) = thread_open_params(&params, "/project");
        assert_eq!(body["cwd"], "/project");
        assert_eq!(body["config"]["sandbox_workspace_write"]["writable_roots"], json!(["/shared"]));
    }

    #[test]
    fn initialize_and_thread_start_shapes_match_fixture_client() {
        let params = initialize_params();
        assert_eq!(params["clientInfo"]["name"], "hisyocode");
        assert_eq!(params["clientInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(params["capabilities"], json!({"experimentalApi": true}));

        let start = sample_start("/tmp/example");
        let (method, body) = thread_open_params(&start, "/tmp/example");
        assert_eq!(method, "thread/start");
        assert_eq!(
            body,
            json!({
                "cwd": "/tmp/example",
                "approvalPolicy": "untrusted",
                "approvalsReviewer": "user",
                "sandbox": "read-only",
            })
        );

        let resume = StartParams {
            resume_native_id: Some("abc".into()),
            ..start.clone()
        };
        let (method, body) = thread_open_params(&resume, "/tmp/example");
        assert_eq!(method, "thread/resume");
        assert_eq!(body["threadId"], "abc");
        assert_eq!(body["excludeTurns"], true);

        let fork = StartParams {
            fork_from_native_id: Some("abc".into()),
            ..start
        };
        let (method, body) = thread_open_params(&fork, "/tmp/example");
        assert_eq!(method, "thread/fork");
        assert_eq!(body["excludeTurns"], true);
    }

    #[test]
    fn fixture_replay_parses_server_lines_without_events() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/codex/initialize-thread-start.jsonl"
        ));
        let mut opened = None;
        for line in text.lines() {
            let row: Value = serde_json::from_str(line).unwrap();
            assert!(row.get("dir").is_some());
            let msg = &row["msg"];
            if row["dir"] == "s" {
                if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    assert!(ignored(
                        method,
                        msg.get("params").cloned().unwrap_or(Value::Null)
                    ));
                }
                if msg.get("id") == Some(&json!(2)) {
                    opened = Some(parse_thread_open(msg.get("result").unwrap()).unwrap());
                }
                if msg.get("id") == Some(&json!(3)) {
                    assert!(msg.get("error").is_some());
                }
            }
        }
        let opened = opened.expect("thread/start result");
        assert_eq!(opened.id, "01a21321-0f2e-7ed2-bf53-c069764de3b5");
        assert_eq!(opened.model, "gpt-6.1-sol");
    }


    #[test]
    fn codex_mcp_status_parses_runtime_state_and_next_cursor() {
        use super::super::McpConnection;
        use crate::mcp_selection::Source;
        let response = json!({"data":[
            {"name":"files","environmentId":null,"runtimeStatus":"connected","pluginId":null,
             "httpOrigin":null,"serverInfo":{"name":"fixture","version":"1.0"},
             "serverCapabilities":{},"toolListMeta":null,"tools":{},"toolsError":null,
             "resources":[],"resourceTemplates":[],"authStatus":"unsupported"},
            {"name":"broken","runtimeStatus":"failed","pluginId":"fixture@test",
             "tools":{},"toolsError":"Connection closed","resources":[],"resourceTemplates":[],"authStatus":"unknown"},
            {"name":"auth","runtimeStatus":"authenticationRequired","tools":{},"resources":[],"resourceTemplates":[],"authStatus":"notLoggedIn"},
            {"name":"unknown","runtimeStatus":null,"tools":{},"resources":[],"resourceTemplates":[],"authStatus":"unsupported"}
        ],"nextCursor":"second-page"});
        let (rows, cursor) = parse_mcp_status_page(&response).unwrap();
        assert_eq!(cursor, Some("second-page"));
        assert_eq!(rows[0].connection, Some(McpConnection::Connected));
        assert_eq!(rows[1].connection, Some(McpConnection::Failed));
        let plugin = rows[1].server.as_ref().unwrap();
        assert_eq!(plugin.source, Source::Plugin);
        assert_eq!(plugin.name, "plugin:fixture@test:broken");
        assert_eq!(rows[1].error.as_deref(), Some("Connection closed"));
        assert_eq!(rows[2].connection, Some(McpConnection::NeedsAuth));
        assert_eq!(rows[3].connection, None);
    }

    #[test]
    fn turn_request_shapes() {
        assert_eq!(
            turn_start_params("t1", "hello", Some("high")),
            json!({
                "threadId": "t1",
                "input": [{"type": "text", "text": "hello"}],
                "effort": "high",
            })
        );
        assert_eq!(
            turn_steer_params("t1", "u1", &[PromptPart::Text("steer".into())], &Location::Native).unwrap(),
            json!({
                "threadId": "t1",
                "expectedTurnId": "u1",
                "input": [{"type": "text", "text": "steer"}],
            })
        );
        assert_eq!(
            turn_interrupt_params("t1", "u1"),
            json!({
                "threadId": "t1",
                "turnId": "u1",
            })
        );
    }


    #[test]
    fn turn_start_includes_official_local_image() {
        use std::path::PathBuf;
        let parts = [
            PromptPart::Text("see".into()),
            PromptPart::LocalImage {
                path: PathBuf::from("/tmp/example/shot.png"),
            },
        ];
        let body = turn_start_params_from_parts("t1", &parts, None, &Location::Native).unwrap();
        assert_eq!(body["input"][0]["type"], "text");
        assert_eq!(body["input"][0]["text"], "see");
        assert_eq!(body["input"][1]["type"], "localImage");
        assert!(
            body["input"][1]["path"]
                .as_str()
                .unwrap()
                .ends_with("shot.png")
        );
    }

    #[test]
    fn wsl_turn_start_embeds_the_image_without_a_host_path() {
        let dir = std::env::temp_dir().join(format!("hisyocode-codex-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        std::fs::write(&path, b"image").unwrap();
        let location = Location::Wsl { distro: "Ubuntu".into() };
        let body = turn_start_params_from_parts("t1", &[PromptPart::LocalImage { path }], None, &location).unwrap();
        assert_eq!(body["input"], json!([{"type": "image", "url": "data:image/png;base64,aW1hZ2U="}]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn maps_turn_and_item_notifications() {
        let started = ev(
            "turn/started",
            json!({"threadId": "t", "turn": {"id": "u1", "items": [], "status": "inProgress"}}),
        );
        assert_eq!(
            started,
            AgentEvent::TurnStarted {
                turn_id: "u1".into()
            }
        );

        let done = ev(
            "turn/completed",
            json!({"threadId": "t", "turn": {"id": "u1", "items": [], "status": "interrupted"}}),
        );
        assert_eq!(
            done,
            AgentEvent::TurnCompleted {
                turn_id: "u1".into(),
                outcome: TurnOutcome::Interrupted,
            }
        );

        let failed = ev(
            "turn/completed",
            json!({"threadId": "t", "turn": {"id": "u2", "items": [], "status": "failed", "error": {"message": "boom"}}}),
        );
        match failed {
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Failed { message },
                ..
            } => assert_eq!(message, "boom"),
            other => panic!("{other:?}"),
        }

        let item = ev(
            "item/started",
            json!({
                "threadId": "t",
                "turnId": "u1",
                "startedAtMs": 1,
                "item": {"type": "agentMessage", "id": "i1", "text": "hi"}
            }),
        );
        assert_eq!(
            item,
            AgentEvent::Item {
                turn_id: "u1".into(),
                item_id: "i1".into(),
                phase: ItemPhase::Started,
                kind: ItemKind::AgentMessage,
                text: "hi".into(),
                    exit_code: None,
                    outcome: None,
                }
        );

        let cmd = ev(
            "item/completed",
            json!({
                "threadId": "t",
                "turnId": "u1",
                "completedAtMs": 2,
                "item": {"type": "commandExecution", "id": "i2", "command": "ls", "status": "completed", "cwd": "/tmp"}
            }),
        );
        match cmd {
            AgentEvent::Item { kind: ItemKind::CommandIn { cwd }, text, .. } => {
                assert_eq!(cwd, std::path::Path::new("/tmp"));
                assert_eq!(text, "ls");
            },
            other => panic!("{other:?}"),
        }

        let files = ev(
            "item/started",
            json!({
                "threadId": "t",
                "turnId": "u1",
                "startedAtMs": 1,
                "item": {"type": "fileChange", "id": "i3", "status": "inProgress", "changes": [{"path": "a.rs", "diff": "", "kind": "update"}]}
            }),
        );
        match files {
            AgentEvent::Item { kind: ItemKind::FileChange, text, .. } => assert_eq!(text, "a.rs"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn file_change_approval_shows_the_diff_of_the_started_item() {
        let changes = json!([{"path": "a.rs", "diff": "@@ -1 +1 @@\n-old\n+new\n", "kind": {"type": "update"}}]);
        let request = approval_request(
            "1", "item/fileChange/requestApproval",
            &json!({"itemId": "i3", "reason": "書き換え"}), Some(&changes),
        );
        assert_eq!(request.diff.as_deref(), Some("@@ a.rs\n-old\n+new"));
        assert_eq!(request.reason, None);
    }

    #[test]
    fn rate_limit_without_used_percent_leaves_the_window_unknown() {
        let snapshot = rate_limits_from_value(&json!({
            "planType": "plus",
            "primary": {"resetsAt": 42},
            "secondary": {"usedPercent": 0, "resetsAt": 50}
        })).unwrap();
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].used_percent, 0.0);
        assert_eq!(snapshot.windows[0].window_minutes, Some(10_080));
    }

    #[test]
    fn maps_deltas_usage_rate_limits_title_and_status() {
        assert_eq!(
            ev(
                "item/agentMessage/delta",
                json!({"threadId": "t", "turnId": "u", "itemId": "i", "delta": "he"})
            ),
            AgentEvent::Delta {
                turn_id: "u".into(),
                item_id: "i".into(),
                stream: DeltaStream::Message,
                text: "he".into(),
            }
        );
        assert_eq!(
            ev(
                "item/reasoning/summaryTextDelta",
                json!({"threadId": "t", "turnId": "u", "itemId": "i", "summaryIndex": 0, "delta": "th"})
            ),
            AgentEvent::Delta {
                turn_id: "u".into(),
                item_id: "i".into(),
                stream: DeltaStream::Reasoning,
                text: "th".into(),
            }
        );

        let usage = ev(
            "thread/tokenUsage/updated",
            json!({
                "threadId": "t",
                "turnId": "u",
                "tokenUsage": {
                    "last": {
                        "inputTokens": 10,
                        "cachedInputTokens": 2,
                        "cacheWriteInputTokens": 1,
                        "outputTokens": 5,
                        "reasoningOutputTokens": 3,
                        "totalTokens": 21
                    },
                    "total": {
                        "inputTokens": 10,
                        "cachedInputTokens": 2,
                        "outputTokens": 5,
                        "reasoningOutputTokens": 3,
                        "totalTokens": 21
                    }
                }
            }),
        );
        match usage {
            AgentEvent::Usage { usage } => {
                assert_eq!(usage.input, 10);
                assert_eq!(usage.cached_input, 2);
                assert_eq!(usage.cache_write, 1);
                assert_eq!(usage.output, 5);
                assert_eq!(usage.reasoning, 3);
            }
            other => panic!("{other:?}"),
        }

        let limits = ev(
            "account/rateLimits/updated",
            json!({
                "rateLimits": {
                    "planType": "plus",
                    "primary": {"usedPercent": 40, "windowDurationMins": 300, "resetsAt": 1000},
                    "secondary": {"usedPercent": 10, "windowDurationMins": 10080, "resetsAt": null}
                }
            }),
        );
        match limits {
            AgentEvent::RateLimits { snapshot } => {
                assert_eq!(snapshot.plan.as_deref(), Some("plus"));
                assert_eq!(snapshot.windows[0].label, "Session");
                assert_eq!(snapshot.windows[0].used_percent, 40.0);
                assert_eq!(snapshot.windows[0].window_minutes, Some(300));
                assert_eq!(snapshot.windows[0].resets_at_ms, Some(1_000_000));
                assert_eq!(snapshot.windows[1].label, "Weekly");
            }
            other => panic!("{other:?}"),
        }

        assert_eq!(
            ev("thread/name/updated", json!({"threadId": "t", "threadName": "Hi"})),
            AgentEvent::Title { title: "Hi".into() }
        );
        assert_eq!(
            ev(
                "thread/status/changed",
                json!({"threadId": "t", "status": {"type": "idle"}})
            ),
            AgentEvent::Status {
                status: RunStatus::Idle
            }
        );
        assert!(ignored(
            "remoteControl/status/changed",
            json!({"status": "disabled"})
        ));
        assert!(ignored("unknown/method", json!({})));
    }

    #[test]
    fn approval_payloads_match_schema() {
        let cmd = "item/commandExecution/requestApproval";
        assert_eq!(
            decision_payload(cmd, ApprovalDecision::Accept, &json!({})),
            json!({"decision": "accept"})
        );
        assert_eq!(
            decision_payload(cmd, ApprovalDecision::AcceptForSession, &json!({})),
            json!({"decision": "acceptForSession"})
        );
        assert_eq!(
            decision_payload(cmd, ApprovalDecision::Decline, &json!({})),
            json!({"decision": "decline"})
        );
        assert_eq!(
            decision_payload(cmd, ApprovalDecision::Cancel, &json!({})),
            json!({"decision": "cancel"})
        );
        assert_eq!(
            decision_payload("execCommandApproval", ApprovalDecision::Accept, &json!({})),
            json!({"decision": "approved"})
        );
        assert_eq!(
            decision_payload(
                "execCommandApproval",
                ApprovalDecision::AcceptForSession,
                &json!({})
            ),
            json!({"decision": "approved_for_session"})
        );
        assert_eq!(
            decision_payload("execCommandApproval", ApprovalDecision::Decline, &json!({})),
            json!({"decision": {"denied": {"rejection": "declined"}}})
        );
        assert_eq!(
            decision_payload("applyPatchApproval", ApprovalDecision::Cancel, &json!({})),
            json!({"decision": "abort"})
        );

        let perms = json!({"permissions": {"network": {"enabled": true}}});
        assert_eq!(
            decision_payload(
                "item/permissions/requestApproval",
                ApprovalDecision::Accept,
                &perms
            ),
            json!({"permissions": {"network": {"enabled": true}}, "scope": "turn"})
        );
        assert_eq!(
            decision_payload(
                "item/permissions/requestApproval",
                ApprovalDecision::AcceptForSession,
                &perms
            ),
            json!({"permissions": {"network": {"enabled": true}}, "scope": "session"})
        );
        assert_eq!(
            decision_payload(
                "item/permissions/requestApproval",
                ApprovalDecision::Decline,
                &perms
            ),
            json!({"permissions": {}, "scope": "turn"})
        );
        assert_eq!(
            decision_payload(
                "item/tool/requestUserInput",
                ApprovalDecision::Decline,
                &json!({})
            ),
            json!({"answers": {}})
        );
        let mut answers = std::collections::BTreeMap::new();
        answers.insert("q1".into(), vec!["ship it".into()]);
        assert_eq!(
            user_input_response(&answers),
            json!({"answers": {"q1": {"answers": ["ship it"]}}})
        );
        let params = json!({
            "questions": [{
                "id": "q1",
                "header": "Pick",
                "question": "Ship the recap?",
                "options": [{"label": "yes", "description": "do it"}],
                "isSecret": false
            }]
        });
        let qs = parse_user_input_questions(&params);
        assert_eq!(qs[0].id, "q1");
        assert_eq!(qs[0].question, "Ship the recap?");
        assert_eq!(qs[0].options[0].label, "yes");
    }

    #[test]
    fn question_answers_records_answers_and_hides_secrets() {
        let params = json!({"questions": [
            {"id": "q1", "question": "Which sections?"},
            {"id": "q2", "question": "Password?", "isSecret": true},
            {"id": "q3", "question": "Empty?"}
        ]});
        let answers = BTreeMap::from([
            ("q1".into(), vec![" Introduction ".into(), " ".into(), "Conclusion".into()]),
            ("q2".into(), vec!["private-value".into()]),
            ("q3".into(), vec![" ".into()]),
            ("unknown".into(), vec!["yes".into()]),
        ]);
        assert_eq!(question_answers(&params, &answers), vec![
            QuestionAnswer { question: "Which sections?".into(), answer: "Introduction, Conclusion".into() },
            QuestionAnswer { question: "Password?".into(), answer: "（伏せました）".into() },
            QuestionAnswer { question: "unknown".into(), answer: "yes".into() },
        ]);
    }

    fn auto_review_notification(review_id: &str, status: &str, action: Value) -> AgentEvent {
        ev(if status == "inProgress" { "item/autoApprovalReview/started" }
            else { "item/autoApprovalReview/completed" }, json!({
            "threadId": "thread-1", "turnId": "turn-1", "reviewId": review_id,
            "targetItemId": "item-1", "startedAtMs": 100, "completedAtMs": 200, "decisionSource": "agent",
            "action": action,
            "review": { "status": status, "riskLevel": "high", "rationale": "outside the workspace",
                "userAuthorization": "low" },
        }))
    }

    #[test]
    fn auto_review_notifications_survive_full_and_windowed_replay() {
        use crate::event_replay::{self, History, MetaHint};
        use crate::session::{ApprovalReviewDecision, TurnItem};
        use super::super::{ThreadEvent, ThreadId};

        let home = tempfile::tempdir().unwrap();
        let id = ThreadId("local-1".into());
        let action = json!({"type":"command","source":"unifiedExec","command":"printf review","cwd":"/tmp"});
        let network = json!({"type":"networkAccess","host":"example.test","target":"https://example.test",
            "port":443,"protocol":"https"});
        let events = [
            AgentEvent::Started { native_session_id: "thread-1".into(), model: "gpt-test".into() },
            AgentEvent::TurnStarted { turn_id: "turn-1".into() },
            auto_review_notification("r1", "inProgress", action.clone()),
            auto_review_notification("r2", "approved", network.clone()),
            auto_review_notification("r1", "denied", action.clone()),
            ev("guardianWarning", json!({"threadId": "thread-1", "message": "guardian warning"})),
            AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome: TurnOutcome::Completed },
            AgentEvent::TurnStarted { turn_id: "turn-2".into() },
            auto_review_notification("r1", "inProgress", action.clone()),
        ];
        for (index, event) in events.into_iter().enumerate() {
            event_replay::persist(home.path(), &ThreadEvent {
                thread_id: id.clone(), seq: index as u64 + 1, at_ms: index as u64, event,
            }, Some(&MetaHint { agent: "codex".into(), ..Default::default() })).unwrap();
        }
        let full = event_replay::replay(home.path(), &id.0).unwrap();
        let [TurnItem::ApprovalReview(denied), TurnItem::ApprovalReview(approved), TurnItem::Notice { text }] =
            full.turns[0].items.as_slice() else { panic!("{:?}", full.turns[0].items) };
        assert_eq!(denied.decision, ApprovalReviewDecision::Denied);
        assert_eq!(denied.reason.as_deref(), Some("outside the workspace"));
        assert_eq!(denied.risk_level.as_deref(), Some("high"));
        assert_eq!(denied.action, action);
        assert_eq!(denied.denied_event.as_ref().unwrap()["action"]["source"], "unified_exec");
        assert_eq!(approved.decision, ApprovalReviewDecision::Approved);
        assert_eq!(approved.reason.as_deref(), Some("outside the workspace"));
        assert_eq!(approved.action, network);
        assert!(!approved.can_retry());
        assert_eq!(text, "guardian warning");
        let mut history = History::new(home.path(), &id.0);
        history.refresh().unwrap();
        history.set_window(0..1).unwrap();
        assert_eq!(history.snapshot(None).0.turns[0].items, full.turns[0].items);
    }

    #[cfg(unix)]
    #[test]
    fn auto_review_retry_confirms_only_the_denied_action_then_starts_a_turn() {
        use crate::session::ApprovalReviewDecision;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wire.jsonl");
        let mut spec = launch_mock();
        spec.env.push(("MOCK_LOG".into(), path.to_string_lossy().into()));
        spec.env.push(("MOCK_REVIEW_ONLY".into(), "1".into()));
        let rpc = Arc::new(RpcClient::spawn(&spec, WireStyle::Lite).unwrap());
        handshake(&rpc).unwrap();
        let (events, _rx) = mpsc::channel();
        let live = CodexLive {
            rpc,
            state: Arc::new(Mutex::new(LiveState {
                native_id: Some("thread-1".into()), current_turn: None, turn_model: None, starting_turns: VecDeque::new(), pending: HashMap::new(),
                decisions: HashMap::new(), unknown: AtomicU64::new(0), stopped: false,
                permission_mode: Some(PermissionMode::AutoReview), base_permission: PermissionMode::AutoReview,
                plan_mode: false, file_changes: HashMap::new(), mcp_errors: HashMap::new(),
            })),
            current_model: Mutex::new("gpt-test".into()), tier_catalog: TierCatalog::default(),
            effort: None, location: Location::Native, events,
        };
        let AgentEvent::ApprovalReview { review, .. } = auto_review_notification("r1", "denied",
            json!({"type":"command","source":"unifiedExec","command":"printf review","cwd":"/tmp"}))
        else { panic!() };
        let mut invalid = review.clone();
        invalid.thread_id = "another-thread".into();
        assert!(live.retry_approval_review(&invalid).is_err());
        invalid.thread_id = review.thread_id.clone();
        invalid.decision = ApprovalReviewDecision::Approved;
        assert!(live.retry_approval_review(&invalid).is_err());
        assert!(!path.exists());
        live.retry_approval_review(&review).unwrap();
        let raw = std::fs::read_to_string(path).unwrap();
        let wire = raw.lines().map(|line| serde_json::from_str(line).unwrap()).collect::<Vec<Value>>();
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[0]["method"], "thread/approveGuardianDeniedAction");
        assert_eq!(wire[0]["params"]["threadId"], "thread-1");
        assert_eq!(wire[0]["params"]["event"]["id"], "r1");
        assert_eq!(wire[0]["params"]["event"]["action"],
            json!({"type":"command","source":"unified_exec","command":"printf review","cwd":"/tmp"}));
        assert_eq!(wire[1]["method"], "turn/start");
        assert_eq!(wire[1]["params"]["approvalsReviewer"], "auto_review");
        assert!(wire[1]["params"]["input"][0]["text"].as_str().unwrap().contains("printf review"));
        live.stop().unwrap();
    }

    #[test]
    fn render_id_keeps_number_and_string() {
        assert_eq!(render_id(&json!(7)), "7");
        assert_eq!(render_id(&json!("req-1")), "req-1");
    }

    #[test]
    fn parse_version_reads_codex_cli_prefix() {
        assert_eq!(parse_version("codex-cli 0.160.1\n"), Some("0.160.1".into()));
        assert_eq!(parse_version("other\n"), Some("other".into()));
        assert_eq!(parse_version("   \n"), None);
    }

    #[test]
    fn long_item_text_is_bounded() {
        let long = "あ".repeat(ITEM_TEXT_MAX_BYTES);
        let event = ev(
            "item/started",
            json!({
                "turnId": "u",
                "startedAtMs": 1,
                "item": {"type": "agentMessage", "id": "i", "text": long}
            }),
        );
        match event {
            AgentEvent::Item { text, .. } => {
                assert!(text.len() <= ITEM_TEXT_MAX_BYTES);
                assert!(text.ends_with(super::super::BOUND_MARKER));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn launch_spec_uses_codex_app_server() {
        let spec = build_launch(
            &Default::default(),
            &CommandSpec {
                program: "codex".into(),
                args: vec!["app-server".into()],
                cwd: Some("/tmp/example".into()),
                env: Vec::new(),
            },
            HostOs::Unix,
        )
        .unwrap();
        assert_eq!(spec.program, "codex");
        assert_eq!(spec.args, vec!["app-server"]);
        assert_eq!(
            spec.cwd.as_deref(),
            Some(std::path::Path::new("/tmp/example"))
        );
    }
    #[cfg(unix)]
    fn launch_mock() -> super::super::location::LaunchSpec {
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/codex/mock-app-server.py"
        );
        super::super::location::LaunchSpec {
            program: "python3".into(),
            args: vec!["-u".into(), script.to_string()],
            cwd: None,
            env: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn recv_until(
        rx: &std::sync::mpsc::Receiver<AgentEvent>,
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

    #[test]
    fn goal_notifications_decode_status_and_progress() {
        use crate::session::{GoalStatus, ThreadGoal};
        let body = json!({ "threadId": "thread-1", "goal": {
            "objective": "ship the recap", "status": "budgetLimited", "tokensUsed": 250,
            "tokenBudget": 1000, "timeUsedSeconds": 20, "createdAt": 1, "updatedAt": 2
        } });
        assert!(matches!(map_notification("thread/goal/updated", &body), Mapped::Event(AgentEvent::GoalUpdated {
            goal: ThreadGoal { objective, status: GoalStatus::BudgetLimited, tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20 },
        }) if objective == "ship the recap"));
        assert!(matches!(map_notification("thread/goal/cleared", &json!({"threadId": "thread-1"})), Mapped::Event(AgentEvent::GoalCleared)));
    }

    #[cfg(unix)]
    #[test]
    fn goal_operations_send_user_origin_and_publish_results() {
        use crate::session::GoalStatus;
        let dir = tempfile::tempdir().unwrap();
        let mut spec = launch_mock();
        spec.env.push(("MOCK_LOG".into(), dir.path().join("wire.jsonl").to_string_lossy().into()));
        spec.env.push(("MOCK_GOAL_ONLY".into(), "1".into()));
        let rpc = Arc::new(RpcClient::spawn(&spec, WireStyle::Lite).unwrap());
        handshake(&rpc).unwrap();
        let (tx, rx) = mpsc::channel();
        let live = CodexLive {
            rpc,
            state: Arc::new(Mutex::new(LiveState {
                native_id: Some("thread-1".into()), current_turn: None, turn_model: None, starting_turns: VecDeque::new(), pending: HashMap::new(),
                decisions: HashMap::new(), unknown: AtomicU64::new(0), stopped: false,
                permission_mode: None, base_permission: PermissionMode::Supervised, plan_mode: false, file_changes: HashMap::new(), mcp_errors: HashMap::new(),
            })),
            current_model: Mutex::new("gpt-test".into()), tier_catalog: TierCatalog::default(),
            effort: None, location: Location::Native, events: tx,
        };
        for (op, expected) in [
            (live.set_goal("ship the recap"), GoalStatus::Active),
            (live.pause_goal(), GoalStatus::Paused),
            (live.resume_goal(), GoalStatus::Active),
        ] {
            op.unwrap();
            let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(event, AgentEvent::GoalUpdated { goal }
                if goal.objective == "ship the recap" && goal.status == expected && goal.tokens_used == 250));
        }
        live.clear_goal().unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), AgentEvent::GoalCleared);
        live.stop().unwrap();
    }

    #[cfg(unix)]
    fn mock_live(spec: super::super::location::LaunchSpec) -> (CodexLive, Receiver<AgentEvent>) {
        let (tx, rx) = mpsc::channel();
        let rpc = Arc::new(RpcClient::spawn(&spec, WireStyle::Lite).unwrap());
        let incoming = rpc.take_incoming().unwrap();
        let start = sample_start("/tmp");
        handshake(&rpc).unwrap();
        let opened = handshake_thread(&rpc, &start, "/tmp", &TierCatalog::default()).unwrap();
        assert_eq!(opened.id, "thread-1");
        let _ = tx.send(AgentEvent::Started {
            native_session_id: opened.id.clone(),
            model: opened.model.clone(),
        });
        let state = Arc::new(Mutex::new(LiveState {
            native_id: Some(opened.id),
            current_turn: None, turn_model: None,
            starting_turns: VecDeque::new(),
            pending: HashMap::new(),
            decisions: HashMap::new(),
            unknown: AtomicU64::new(0),
            stopped: false,
            permission_mode: None, base_permission: PermissionMode::Supervised, plan_mode: false,
            file_changes: HashMap::new(), mcp_errors: HashMap::new(),
        }));
        let pump_rpc = Arc::clone(&rpc);
        let pump_state = Arc::clone(&state);
        let pump_tx = tx.clone();
        thread::spawn(move || pump(incoming, pump_rpc, pump_state, pump_tx));
        let live = CodexLive {
            tier_catalog: TierCatalog::default(),
            current_model: Mutex::new(opened.model),
            rpc,
            state,
            effort: None,
            location: Location::Native,
            events: tx,
        };
        (live, rx)
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_mcp_server_shows_why_it_did_not_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = launch_mock();
        spec.env.push(("MOCK_LOG".into(), dir.path().join("wire.jsonl").to_string_lossy().into()));
        let (live, _rx) = mock_live(spec);
        // 通知は一覧の応答とは別のスレッドで読むので、届くまで繰り返す。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let rows = loop {
            let rows = live.mcp_status().unwrap();
            if rows[0].error.is_some() || std::time::Instant::now() >= deadline { break rows; }
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(rows[0].error.as_deref(), Some("spawn fixture-mcp ENOENT"));
        assert_eq!(rows[1].error.as_deref(), Some("tools/list failed"));
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn model_switch_applies_to_next_codex_request_and_usage() {
        use crate::agent::{ThreadEvent, ThreadId, TurnOptions};
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let mut spec = launch_mock();
        spec.env.push(("MOCK_LOG".into(), log.to_string_lossy().into()));
        spec.env.push(("MOCK_MODELS".into(), "1".into()));
        let (live, rx) = mock_live(spec);
        let mut events = Vec::new();
        for model in [None, Some("astra"), None] {
            live.send_prompt_with_options(&[PromptPart::Text("hello".into())], &TurnOptions {
                model: model.map(str::to_owned), ..Default::default()
            }).unwrap();
            loop {
                let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let done = matches!(event, AgentEvent::TurnCompleted { .. });
                let seq = events.len() as u64 + 1;
                events.push(ThreadEvent { thread_id: ThreadId("local".into()), seq, at_ms: seq, event });
                if done { break; }
            }
        }
        live.stop().unwrap();
        let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(wire[1]["params"]["model"], "astra");
        // A resume can repeat the previous usage before the next turn starts.
        let repeated = events.iter().rev().find(|e| matches!(e.event, AgentEvent::Usage { .. })).unwrap().event.clone();
        for event in [AgentEvent::Started { native_session_id: "thread-1".into(), model: "other".into() }, repeated] {
            let seq = events.len() as u64 + 1;
            events.push(ThreadEvent { thread_id: ThreadId("local".into()), seq, at_ms: seq, event });
        }
        let (session, history) = crate::usage_history::from_events("local", None, &events, 0);
        for usage in [history, crate::usage_history::ThreadUsage::from_session(&session)] {
            let totals = usage.breakdown("codex", None, &Default::default(), None);
            assert_eq!(totals.total.tokens.input, 60);
            assert_eq!(totals.models[&Some("gpt-test".into())].tokens.input, 10);
            assert_eq!(totals.models[&Some("astra".into())].tokens.input, 50);
        }
    }

    #[cfg(unix)]
    #[test]
    fn mock_app_server_full_flow_and_approval_wire() {
        let dir = std::env::temp_dir().join(format!("hisyocode-codex-mock-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let log = dir.join("approvals.jsonl");
        let mut spec = launch_mock();
        spec.env.push(("MOCK_LOG".into(), log.to_string_lossy().into()));
        let (live, rx) = mock_live(spec);
        live.send("hello").unwrap();
        let approval = recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(e, AgentEvent::Approval { request } if request.id == "99")
        });
        match approval {
            AgentEvent::Approval { request } => {
                assert_eq!(request.id, "99");
                match request.kind {
                    ApprovalKind::Command { command, cwd } => {
                        assert_eq!(command, "ls");
                        assert_eq!(cwd, "/tmp");
                    }
                    other => panic!("{other:?}"),
                }
            }
            other => panic!("{other:?}"),
        }
        live.steer("change direction").unwrap();
        live.respond("99", ApprovalDecision::Accept).unwrap();
        let approval = recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(e, AgentEvent::Approval { request } if request.id == "req-s")
        });
        match &approval {
            AgentEvent::Approval { request } => assert_eq!(request.id, "req-s"),
            other => panic!("{other:?}"),
        }
        live.respond("req-s", ApprovalDecision::Decline).unwrap();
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
            AgentEvent::TurnCompleted { turn_id, .. } => assert_eq!(turn_id, "turn-1"),
            other => panic!("{other:?}"),
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let lines = loop {
            let text = fs::read_to_string(&log).unwrap_or_default();
            let lines: Vec<Value> = text
                .lines()
                .filter(|l| !l.is_empty())
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            if lines.len() >= 3 || std::time::Instant::now() >= deadline {
                break lines;
            }
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(lines[0], json!({"id": 99, "result": {"decision": "accept"}}));
        assert_eq!(
            lines[1],
            json!({"id": "req-s", "result": {"decision": "decline"}})
        );
        assert_eq!(lines[2]["id"], 100);
        assert_eq!(lines[2]["error"]["code"], -32601);
        assert_eq!(lines[2]["error"]["message"], "unsupported");
        live.stop().unwrap();
        live.stop().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn real_codex_unauthenticated_initialize_and_thread_start() {
        if find_in_path("codex").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("hisyocode-codex-real-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let old = env::var_os("HOME");
        env::set_var("HOME", &dir);
        let (tx, rx) = mpsc::channel();
        let result = CodexAdapter::new().start(
            StartParams {
                project: None,
                side_session: false,
                account_profile: None,
                cwd: dir.clone(),
                additional_folders: Vec::new(),
                model: None,
                permission_mode: PermissionMode::Supervised,
                initial_prompt: None,
                resume_native_id: None,
                service_tier: None,
                fork_from_native_id: None,
                effort: None,
                location: Default::default(),
            },
            tx,
        );
        if let Some(old) = old {
            env::set_var("HOME", old);
        } else {
            env::remove_var("HOME");
        }
        let live = result.expect("start");
        #[cfg(unix)]
        {
            let started = recv_until(&rx, Duration::from_secs(20), |e| {
                matches!(e, AgentEvent::Started { .. })
            });
            match started {
                AgentEvent::Started {
                    native_session_id,
                    model,
                } => {
                    assert!(!native_session_id.is_empty());
                    assert!(!model.is_empty());
                }
                other => panic!("{other:?}"),
            }
        }
        #[cfg(not(unix))]
        {
            let started = rx.recv_timeout(Duration::from_secs(20)).expect("started");
            match started {
                AgentEvent::Started {
                    native_session_id,
                    model,
                } => {
                    assert!(!native_session_id.is_empty());
                    assert!(!model.is_empty());
                }
                other => panic!("{other:?}"),
            }
        }
        live.stop().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
