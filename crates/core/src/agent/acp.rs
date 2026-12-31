//! Agent Client Protocol (ACP) v1 の共有クライアント。
//!
//! 通信は stdio の改行区切り JSON-RPC 2.0。メッセージの形は公式スキーマ
//! <https://agentclientprotocol.com/protocol/v1/schema> と、同サイトの
//! Initialization / Session Setup / Prompt Turn に合わせる。
//!
//! OpenCode と Agy（`agy acp`）は、それぞれの公式ドキュメントで ACP v1 を話すと
//! している。ベンダー固有の起動引数と、公式に書かれた能力の差だけを外側で分ける。
//!
//! 認証は起動した CLI 自身に任せる。他ツールの認証ファイルは読まない。
//! `authenticate` は送らない（資格情報を集めない）。必要なときは CLI 側のログインを
//! 先に済ませる。失敗は ACP の `auth_required`（-32000）として扱う。
//!
//! 公式 ACP v1 スキーマに `session/fork` は無い。OpenCode のドキュメントは
//! `session/fork` に触れるが、リクエスト形が公式スキーマに無いので fork は未実装。

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{dlog, providers::model_catalog::Model, providers::provider_login};
use crate::session::PermissionMode;

use super::acp_config::{Selector, SessionConfig};
use super::command_approval::command_session_prefix;
use super::location::{self, build_launch, location_cwd, CommandSpec, HostOs, LaunchSpec, Location};
use super::rpc::{Incoming, RpcClient, RpcError, WireStyle};
use super::{
    prompt::{encode_image, PromptPart},
    bound, Adapter, AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest,
    Availability, Capabilities, DeltaStream, DETAIL_MAX_BYTES, ItemKind, ItemOutcome, ItemPhase,
    ITEM_TEXT_MAX_BYTES, Live, ProviderId, RunStatus, StartParams, TurnOutcome,
    SlashCommand, ThreadId,
};

mod agy;
mod permission;
mod session;
mod stream;

use agy::{agy_exit_reason, agy_stop_hook_file_len, sync_agy_stop_hook, AgyStopHookWatcher};
#[cfg(test)]
use agy::{agy_log_reason, agy_transcript_path, extract_agy_stop_hook_reason};
use permission::{auto_approve, handle_permission, has_allow_always, permission_result};
#[cfg(test)]
use permission::{
    approval_from_permission, is_mcp_tool_request, is_preapproved_hisyocode_tool_call, session_allow_key,
};
#[cfg(test)]
use permission::approval_from_tool;
use session::{
    acp_blocks, apply_permission_mode, apply_session_options, can_close, handshake, initialize,
    opened_session_id, planning_blocks, session_open_params,
};
#[cfg(test)]
use session::hisyocode_mcp_server;
use stream::{emit_user_prompt, finish_turn, location_paths, pump};
#[cfg(test)]
use stream::{acp_exit_message, handle_update};
#[cfg(all(test, unix))]
use stream::USAGE_READ_GATE;

/// 起動直後の応答と、会話を開く・読み込む応答を待つ長さ。混んでいると 20 秒を超えることがある。
const OPEN_TIMEOUT: Duration = Duration::from_secs(45);
const SESSION_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_GRACE: Duration = Duration::from_secs(2);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(4);
const AUTH_REQUIRED: i64 = -32000;
const ACP_VERSION: u64 = 1;
static NEXT_STEER_ITEM: AtomicU64 = AtomicU64::new(1);

/// 一つの ACP プロバイダの起動と、公式ドキュメントに書かれた能力。
#[derive(Debug, Clone)]
pub struct AcpProfile {
    pub native_instructions: bool,
    pub id: &'static str,
    pub program: &'static str,
    pub steer: AcpSteer,
    pub resume_method: Option<&'static str>,
    pub images: bool,
    /// 公式 ACP v1 に method が無いので、現状は常に false。
    pub fork: bool,
    pub rate_limits: bool,
    /// `args` の後ろに足す固定の引数。登録した ACP コマンドの引数。
    pub fixed_args: Vec<String>,
    /// 子プロセスへ渡す引数の全体（サブコマンドを含む）。
    pub args: fn(&StartParams) -> Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpSteer {
    None,
    Prompt,
    SendNow,
    Extension(&'static str),
}

pub struct AcpAdapter {
    profile: AcpProfile,
}

impl AcpAdapter {
    pub fn cursor() -> Self {
        Self::new(AcpProfile {
            native_instructions: false,
            id: "cursor",
            program: "cursor-agent",
            steer: AcpSteer::None,
            resume_method: Some("session/load"),
            images: true,
            fork: false,
            rate_limits: false,
            fixed_args: Vec::new(),
            args: |params| {
                let mut args: Vec<String> = params.additional_folders.iter()
                    .flat_map(|dir| ["--add-dir".into(), dir.clone()]).collect();
                args.push("acp".into());
                args
            },
        })
    }

    pub fn devin() -> Self {
        Self::new(AcpProfile {
            native_instructions: false,
            id: "devin",
            program: "devin",
            steer: AcpSteer::Prompt,
            resume_method: Some("session/load"),
            images: true,
            fork: false,
            rate_limits: false,
            fixed_args: Vec::new(),
            args: |_| vec!["acp".into()],
        })
    }

    pub fn new(profile: AcpProfile) -> Self {
        Self { profile }
    }

    /// 登録済みの ACP 対応 AI のアダプター。表示名もここで覚える。
    pub fn registered(home: &Path) -> Vec<Arc<dyn Adapter>> {
        let agents = crate::providers::acp_agents::list(home);
        crate::providers::acp_agents::remember_labels(&agents);
        agents.iter().map(|agent| Arc::new(Self::custom(agent)) as Arc<dyn Adapter>).collect()
    }

    /// 登録した任意の ACP コマンド。
    pub fn custom(agent: &crate::providers::acp_agents::AcpAgent) -> Self {
        Self::new(AcpProfile {
            native_instructions: false,
            id: crate::providers::acp_agents::interned(&agent.id),
            program: crate::providers::acp_agents::interned(&agent.command),
            steer: AcpSteer::None,
            resume_method: Some("session/load"),
            images: false,
            fork: false,
            rate_limits: false,
            fixed_args: agent.args.clone(),
            args: |_| Vec::new(),
        })
    }
}

impl Adapter for AcpAdapter {
    fn native_instructions(&self) -> bool { self.profile.native_instructions }

    fn id(&self) -> ProviderId {
        ProviderId(self.profile.id.into())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume: self.profile.resume_method.is_some(),
            images: self.profile.images,
            fork: self.profile.fork,
            steer: self.profile.steer != AcpSteer::None,
            interrupt: true,
            rollback: false,
            subagents: false,
            approvals: true,
            rate_limits: self.profile.rate_limits,
            models: true,
            mid_turn_prompt: false,
            goal_pause: false,
        }
    }

    fn probe(&self) -> Availability {
        let program = self.native_program();
        match provider_login::program_path(&program) {
            Some(path) => match version_of(&program, &path) {
                Ok(version) => Availability::Ready { version },
                Err(reason) => Availability::Broken { reason },
            },
            None => match super::location::find_program_in_wsl(self.profile.program) {
                Some(found) => Availability::Ready { version: found.availability_version() },
                None => Availability::Missing,
            },
        }
    }

    fn start(
        &self,
        params: StartParams,
        events: Sender<AgentEvent>,
    ) -> Result<Box<dyn Live>, AgentError> {
        if params.fork_from_native_id.is_some() {
            return Err(AgentError::Unsupported { op: "fork".into() });
        }
        if params.resume_native_id.is_some() && self.profile.resume_method.is_none() {
            return Err(AgentError::Unsupported { op: "resume".into() });
        }
        let raw = params.cwd.to_string_lossy();
        if matches!(params.location, Location::Native) && !Path::new(raw.as_ref()).is_absolute() {
            return Err(AgentError::Protocol {
                message: "cwd must be an absolute path".into(),
            });
        }
        let cwd = location_cwd(&raw, &params.location, HostOs::current()).map_err(|err| AgentError::Io {
            message: err.to_string(),
        })?;
        let spec = self.launch_with_mode(&params, &cwd, true)?;
        let rpc = RpcClient::spawn_for(&spec, WireStyle::JsonRpc2, self.profile.id, &params)?;
        Ok(start_live(spec, rpc, params, cwd, self.profile.clone(), events)?)
    }
}

impl AcpAdapter {
    fn launch_with_mode(&self, params: &StartParams, cwd: &str, explicit: bool) -> Result<LaunchSpec, AgentError> {
        let converted;
        let effective = if matches!(params.location, Location::Wsl { .. })
            && !params.additional_folders.is_empty()
        {
            converted = StartParams {
                additional_folders: params
                    .additional_folders
                    .iter()
                    .map(|dir| {
                        location_cwd(dir, &params.location, HostOs::current())
                            .unwrap_or_else(|_| dir.clone())
                    })
                    .collect(),
                ..params.clone()
            };
            &converted
        } else {
            params
        };
        let mut args = (self.profile.args)(effective);
        args.extend(self.profile.fixed_args.iter().cloned());
        let (program, args) = if matches!(params.location, Location::Native) {
            native_command(self.native_program(), args)?
        } else {
            (self.profile.program.into(), args)
        };
        let env = if explicit { location::agent_env(&params.location) } else { location::agent_env_cached(&params.location) }
            .map_err(|err| AgentError::Io { message: err.to_string() })?;
        build_launch(
            &params.location,
            &CommandSpec {
                program,
                args,
                cwd: Some(cwd.to_owned()),
                env,
            },
            HostOs::current(),
        )
        .map_err(|err| AgentError::Io { message: err.to_string() })
    }

    /// 作業フォルダを一時に作り、セッションを開かない ACP プロセスを起動する。
    fn open_probe(&self, location: &Location) -> Result<(tempfile::TempDir, RpcClient, String), &'static str> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("hisyocode-acp-");
        let workspace = match location {
            Location::Native => {
                if provider_login::program_path(&self.native_program()).is_none() {
                    return Err("not_installed");
                }
                builder.tempdir()
            }
            Location::Wsl { distro } => {
                if location::wsl_program_path(distro, self.profile.program)
                    .map_err(|_| "location")?.is_none()
                {
                    return Err("not_installed");
                }
                let tmp = location::wsl_unc("/tmp", distro).map_err(|_| "location")?;
                builder.tempdir_in(tmp)
            }
        }
        .map_err(|_| "location")?;
        let cwd = location_cwd(&workspace.path().to_string_lossy(), location, HostOs::current())
            .map_err(|_| "location")?;
        let params = StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: workspace.path().to_owned(),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: crate::session::PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: None,
            fork_from_native_id: None,
            effort: None,
            location: location.clone(),
        };
        let spec = self.launch_with_mode(&params, &cwd, false).map_err(|_| "spawn")?;
        let rpc = RpcClient::spawn(&spec, WireStyle::JsonRpc2).map_err(|_| "spawn")?;
        Ok((workspace, rpc, cwd))
    }

    pub(crate) fn discover_models(&self, location: &Location) -> Result<Vec<Model>, &'static str> {
        let (_workspace, rpc, cwd) = self.open_probe(location)?;
        let cursor = self.profile.id == "cursor";
        let caps = initialize(&rpc, cursor).map_err(|error| catalog_error(error, "initialize"))?;
        let opened = rpc.request("session/new", session_open_params(&cwd), SESSION_TIMEOUT)
            .map_err(|error| catalog_error(error, "model_list_response"))?;
        let session_id = opened_session_id(&opened, None).map_err(|_| "model_list_response")?;
        let mut config = SessionConfig::new(cursor);
        config.update(&opened);
        // Cursor はモデルを切り替えるたびに利用者の既定モデルを書き換えるので、一覧の応答を先に使う。
        let listed = cursor.then(|| rpc.request("cursor/list_available_models", json!({}), SESSION_TIMEOUT).ok()).flatten()
            .and_then(|response| config.listed_models(&response));
        let models = listed.unwrap_or_else(|| discover_efforts(&rpc, &session_id, config, self.profile.id));
        if can_close(&caps) {
            let _ = rpc.request("session/close", json!({ "sessionId": session_id }), STOP_GRACE);
        }
        let _ = rpc.stop(STOP_GRACE);
        Ok(models)
    }

    /// `initialize` の後に拡張メソッドを一度だけ呼ぶ。セッションは作らない。
    pub(crate) fn probe_ext(&self, location: &Location, method: &str) -> Result<Value, &'static str> {
        let (_workspace, rpc, _cwd) = self.open_probe(location)?;
        let result = initialize(&rpc, false)
            .map_err(|error| catalog_error(error, "initialize"))
            .and_then(|_| rpc.request(method, json!({}), SESSION_TIMEOUT).map_err(|error| catalog_error(error, "ext_response")));
        let _ = rpc.stop(STOP_GRACE);
        result
    }
}

fn catalog_error(error: RpcError, protocol: &'static str) -> &'static str {
    match error {
        RpcError::Remote { code: AUTH_REQUIRED, .. } => "auth_required",
        RpcError::Timeout => "timeout",
        RpcError::Closed => "cli_exit",
        _ => protocol,
    }
}

fn discover_efforts(
    rpc: &RpcClient,
    session_id: &str,
    mut config: SessionConfig,
    provider: &str,
) -> Vec<Model> {
    let mut models = config.models();
    if let Some(current) = models.iter_mut().find(|model| model.is_default) {
        config.fill_effort(current);
    }
    let deadline = Instant::now() + SESSION_TIMEOUT;
    let mut failed = 0;
    for model in models.iter_mut().filter(|model| !model.is_default) {
        let Ok(Some(request)) = config.request(session_id, Selector::Model, &model.id) else {
            continue;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            failed += 1;
            break;
        }
        match request.send(rpc, remaining) {
            Ok(response) => {
                config.apply(&request, &response);
                // The replacement config state describes the newly selected model.
                if response["configOptions"].is_array() {
                    config.fill_effort(model);
                }
            }
            Err(RpcError::Timeout | RpcError::Closed | RpcError::Remote { code: -32601, .. }) => {
                failed += 1;
                break;
            }
            Err(_) => failed += 1,
        }
    }
    if failed > 0 {
        dlog::kv("acp-model-options-incomplete", &[
            ("provider", provider),
            ("rejected_or_interrupted", &failed.to_string()),
        ]);
    }
    models
}

struct PendingApproval {
    id: Value,
    options: Vec<Value>,
    session_id: String,
    kind: String,
    is_command: bool,
    is_escalated: bool,
    is_plan_mode_tool: bool,
    session_key: Option<String>,
}

struct PromptTurn {
    id: String,
    initial_request: u64,
    requests: Vec<u64>,
    outcome: Option<TurnOutcome>,
    cancel_done: Option<Sender<()>>,
    /// OpenCode: ターン開始前の記録の末尾（OpenCode の時計）。これより後のメッセージがこのターンの分。
    usage_baseline: Option<u64>,
}

#[derive(PartialEq, Eq)]
enum ConnectionStatus {
    Opening,
    Open,
    Closed,
}

struct LiveState {
    native_id: Option<String>,
    agy_stop_baseline: Option<(String, u64)>,
    pending: HashMap<String, PendingApproval>,
    /// 「このセッションで許可」を選んだ操作の `(session_id, key)`。ACP サーバーが allow_always を持たない場合だけ記録し、同一セッション中は再確認しない。
    session_allowed: HashSet<(String, String)>,
    permission_mode: PermissionMode,
    base_permission: PermissionMode,
    plan_mode: bool,
    work_mode_before_plan: Option<super::acp_config::OptionRequest>,
    unknown: AtomicU64,
    stopped: bool,
    status: ConnectionStatus,
    turn: Option<PromptTurn>,
    loading: Option<(u64, Sender<Result<Value, RpcError>>)>,
    can_close: bool,
    config: SessionConfig,
    commands: Option<(String, Vec<SlashCommand>)>,
    builtin_compact: bool,
    /// OpenCode: 次のターンの区切り。セッションを開くときと前のターンの終わりに読み、送信では読まない。
    next_usage_baseline: Option<u64>,
}

struct AcpConnection {
    rpc: Arc<RpcClient>,
    state: Arc<Mutex<LiveState>>,
    pump: Mutex<Option<thread::JoinHandle<()>>>,
    retired: Arc<AtomicBool>,
    images: bool,
}

struct AcpLive {
    connection: Mutex<Arc<AcpConnection>>,
    spec: LaunchSpec,
    params: StartParams,
    cwd: String,
    profile: AcpProfile,
    events: Sender<AgentEvent>,
    turn_seq: AtomicU64,
    control_gate: Mutex<()>,
    prompt_gate: Mutex<()>,
}

impl Live for AcpLive {
    fn has_active_work(&self) -> bool {
        let connection = self.connection();
        let state = lock(&connection.state);
        state.turn.is_some() || !state.pending.is_empty()
    }

    fn process_ids(&self) -> Option<(u32, Option<u32>)> {
        Some(self.connection().rpc.process_ids())
    }

    fn native_session_id(&self) -> Option<String> {
        lock(&self.connection().state).native_id.clone()
    }

    fn supports_images(&self) -> bool { self.connection().images }

    fn set_permission_mode(&self, mode: &PermissionMode) -> Result<(), AgentError> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|error| error.into_inner());
        let connection = self.connection_after_control();
        let session_id = {
            let mut state = lock(&connection.state);
            let session_id = state.native_id.clone().ok_or(AgentError::NotRunning)?;
            state.base_permission = mode.clone();
            if state.plan_mode {
                return Ok(());
            }
            session_id
        };
        apply_permission_mode(&connection.rpc, &connection.state, &session_id, mode, &self.events)
    }

    fn send(&self, text: &str) -> Result<(), AgentError> {
        self.submit_blocks(&[json!({ "type": "text", "text": text })], false)
    }

    fn send_prompt(&self, parts: &[PromptPart]) -> Result<(), AgentError> {
        self.send_prompt_with_options(parts, &super::TurnOptions::default())
    }

    fn send_prompt_with_options(&self, parts: &[PromptPart], options: &super::TurnOptions) -> Result<(), AgentError> {
        let images = self.supports_images();
        self.submit_blocks_with_options(&acp_blocks(parts, images)?, false, options, None)
    }

    fn set_goal(&self, objective: &str) -> Result<(), AgentError> {
        if !self.has_command("goal") {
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
        if !self.has_command("compact") && !lock(&self.connection().state).builtin_compact {
            return Err(AgentError::Unsupported { op: "compact".into() });
        }
        self.send("/compact")
    }

    fn steer(&self, text: &str) -> Result<(), AgentError> {
        self.steer_prompt(&[PromptPart::Text(text.into())])
    }

    fn steer_prompt(&self, parts: &[PromptPart]) -> Result<(), AgentError> {
        let images = self.supports_images();
        let blocks = acp_blocks(parts, images)?;
        match self.profile.steer {
            AcpSteer::None => Err(AgentError::Unsupported { op: "steer".into() }),
            AcpSteer::Prompt => self.submit_blocks(&blocks, true),
            AcpSteer::SendNow => self.submit_blocks_with_options(
                &blocks, true, &super::TurnOptions::default(), Some(json!({"sendNow": true})),
            ),
            AcpSteer::Extension(method) => self.steer_extension(method, &blocks),
        }
    }

    fn interrupt(&self) -> Result<(), AgentError> {
        self.cancel(None)
    }

    fn interrupt_thread(&self, thread: &ThreadId) -> Result<(), AgentError> {
        self.cancel(Some(thread))
    }

    fn respond(&self, approval_id: &str, decision: ApprovalDecision) -> Result<(), AgentError> {
        let connection = self.connection();
        let mut state = lock(&connection.state);
        let pending = state.pending.get(approval_id).ok_or_else(|| AgentError::NotFound {
            what: approval_id.to_string(),
        })?;
        let result = permission_result(&pending.options, decision)?;
        connection.rpc.respond(&pending.id, result).map_err(map_rpc)?;
        let resolved = state.pending.remove(approval_id);
        let mut auto_resolved = Vec::new();
        if let Some(resolved) = resolved {
            // allow_always を返すサーバーは許可範囲を自分で管理するため、こちらでは記憶しない。
            if decision == ApprovalDecision::AcceptForSession && !has_allow_always(&resolved.options) {
                if let Some(key) = resolved.session_key.clone() {
                    state.session_allowed.insert((resolved.session_id.clone(), key));
                    let st = &mut *state;
                    let mode = &st.permission_mode;
                    let allowed = &st.session_allowed;
                    let native_id = st.native_id.as_deref();
                    let plan_mode = st.plan_mode;
                    st.pending.retain(|id, other| {
                        if other.session_id != resolved.session_id { return true; }
                        let is_primary_session = native_id == Some(other.session_id.as_str());
                        let Some(auto) = auto_approve(
                            &connection.rpc, other, mode, allowed, plan_mode, is_primary_session,
                        ) else {
                            return true;
                        };
                        auto_resolved.push((id.clone(), auto));
                        false
                    });
                }
            }
        }
        if state.stopped || state.status == ConnectionStatus::Closed {
            return Err(AgentError::NotRunning);
        }
        let _ = self.events.send(AgentEvent::ApprovalResolved {
            approval_id: approval_id.to_string(),
            decision: Some(decision),
        });
        for (approval_id, auto) in auto_resolved {
            let _ = self.events.send(AgentEvent::ApprovalResolved {
                approval_id, decision: Some(auto),
            });
        }
        if state.turn.is_some() && state.pending.is_empty() {
            let _ = self.events.send(AgentEvent::Status {
                status: RunStatus::Running,
            });
        }
        Ok(())
    }

    fn stop(&self) -> Result<(), AgentError> {
        let _control = self.control_gate.lock().unwrap_or_else(|error| error.into_inner());
        let connection = self.connection();
        let (session_id, can_close) = {
            let mut state = lock(&connection.state);
            if state.stopped {
                return Ok(());
            }
            state.stopped = true;
            (state.native_id.clone(), state.can_close && state.status == ConnectionStatus::Open)
        };
        if can_close {
            if let Some(id) = session_id {
                let _ = connection.rpc.request(
                    "session/close",
                    json!({ "sessionId": id }),
                    SESSION_TIMEOUT,
                );
            }
        }
        connection.rpc.stop(STOP_GRACE)
    }
}

impl Drop for AcpLive {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn start_live(
    spec: LaunchSpec,
    rpc: RpcClient,
    params: StartParams,
    cwd: String,
    profile: AcpProfile,
    events: Sender<AgentEvent>,
) -> Result<Box<AcpLive>, AgentError> {
    let connection = AcpConnection::open(rpc, &params, &cwd, &profile, &events)?;
    let live = AcpLive {
        connection: Mutex::new(Arc::new(connection)),
        spec,
        params,
        cwd,
        profile,
        events,
        turn_seq: AtomicU64::new(1),
        control_gate: Mutex::new(()),
        prompt_gate: Mutex::new(()),
    };
    if let Some(prompt) = live.params.initial_prompt.as_deref() {
        if let Err(err) = live.send(prompt) {
            let _ = live.stop();
            return Err(err);
        }
    }
    Ok(Box::new(live))
}

impl AcpConnection {
    fn open(
        rpc: RpcClient,
        params: &StartParams,
        cwd: &str,
        profile: &AcpProfile,
        events: &Sender<AgentEvent>,
    ) -> Result<Self, AgentError> {
        let rpc = Arc::new(rpc);
        let incoming = match rpc.take_incoming() {
            Some(rx) => rx,
            None => {
                let _ = rpc.stop(Duration::ZERO);
                return Err(AgentError::Io {
                    message: "ACP の受信を開始できません".into(),
                });
            }
        };
        let state = Arc::new(Mutex::new(LiveState {
            native_id: None,
            agy_stop_baseline: None,
            pending: HashMap::new(),
            session_allowed: HashSet::new(),
            permission_mode: params.permission_mode.clone(),
            base_permission: params.permission_mode.clone(),
            plan_mode: false,
            work_mode_before_plan: None,
            unknown: AtomicU64::new(0),
            stopped: false,
            status: ConnectionStatus::Opening,
            turn: None,
            loading: None,
            can_close: false,
            config: SessionConfig::new(profile.id == "cursor"),
            commands: None,
            builtin_compact: profile.id == "opencode",
            next_usage_baseline: None,
        }));
        let pump_rpc = Arc::clone(&rpc);
        let pump_state = Arc::clone(&state);
        let pump_events = events.clone();
        let retired = Arc::new(AtomicBool::new(false));
        let pump_retired = Arc::clone(&retired);
        let agy_location = (profile.id == "agy").then(|| params.location.clone());
        let opencode_location = (profile.id == "opencode").then(|| params.location.clone());
        let pump = thread::Builder::new()
            .name(format!("{}-acp-pump", profile.id))
            .spawn(move || pump(incoming, pump_rpc, pump_state, pump_events, pump_retired, agy_location, opencode_location))
            .map_err(|error| rpc.failed_start(AgentError::Io { message: error.to_string() }))?;

        let images = match handshake(&rpc, &state, params, cwd, profile, events) {
            Ok(images) => images,
            Err(error) => {
                retired.store(true, Ordering::Release);
                return Err(rpc.failed_start(error));
            }
        };
        Ok(Self { rpc, state, pump: Mutex::new(Some(pump)), retired, images })
    }
}

impl AcpLive {
    fn connection(&self) -> Arc<AcpConnection> {
        Arc::clone(&self.connection.lock().unwrap_or_else(|error| error.into_inner()))
    }

    fn connection_after_control(&self) -> Arc<AcpConnection> {
        let _control = self.control_gate.lock().unwrap_or_else(|error| error.into_inner());
        self.connection()
    }

    fn cancel(&self, thread_id: Option<&ThreadId>) -> Result<(), AgentError> {
        let _control = self.control_gate.lock().unwrap_or_else(|error| error.into_inner());
        let connection = self.connection();
        let (done, result) = mpsc::channel();
        let worker = Arc::clone(&connection);
        let events = self.events.clone();
        let started = Instant::now();
        // A wedged agent can also stop reading stdin. Give the cancel write
        // and the prompt response one deadline, independent of the stdin lock.
        thread::Builder::new().name("acp-cancel".into()).spawn(move || {
            let _ = done.send(worker.cancel_and_wait(&events));
        }).map_err(|error| AgentError::Io { message: error.to_string() })?;
        match result.recv_timeout(CANCEL_TIMEOUT.saturating_sub(started.elapsed())) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(AgentError::Io { message: "ACP の中断処理が停止しました".into() });
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let thread_id = thread_id.map_or("", |id| id.0.as_str());
        dlog::kv("agent.cancel.timeout", &[
            ("thread", thread_id), ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        connection.retired.store(true, Ordering::Release);
        let stopped = connection.rpc.abort();
        // Drain the old pump before publishing Idle or accepting any updates
        // from the replacement connection.
        connection.join_pump();
        let mut state = lock(&connection.state);
        if state.status == ConnectionStatus::Closed {
            // The normal close won the race with the cancel deadline.
            return Err(AgentError::NotRunning);
        }
        state.stopped = true;
        finish_turn(&mut state, &self.events, Some(TurnOutcome::Interrupted));
        let mut params = self.params.clone();
        params.initial_prompt = None;
        params.resume_native_id = state.native_id.clone();
        // Reconnect to the same conversation without reapplying the launch-time instructions.
        params.project = None;
        params.permission_mode = state.permission_mode.clone();
        params.model = state.config.current_model_id();
        params.effort = state.config.current_effort().map(str::to_owned);
        // 同じ native session の再開なので、記憶済みの許可と計画モードの状態を新しい接続へ引き継ぐ。
        let session_allowed = std::mem::take(&mut state.session_allowed);
        let (plan_mode, base_permission) = (state.plan_mode, state.base_permission.clone());
        drop(state);
        dlog::kv("agent.cancel.forced", &[
            ("thread", thread_id), ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        // The owned process releases its lease on reap. Reacquiring it cleans up
        // the previous WSL monitor before a replacement can load the session.
        let restored = stopped.and_then(|()| {
            let rpc = RpcClient::spawn_for(&self.spec, WireStyle::JsonRpc2, self.profile.id, &params)?;
            AcpConnection::open(rpc, &params, &self.cwd, &self.profile, &self.events)
        });
        match restored {
            Ok(connection) => {
                {
                    let mut state = lock(&connection.state);
                    state.session_allowed = session_allowed;
                    state.plan_mode = plan_mode;
                    state.base_permission = base_permission;
                }
                *self.connection.lock().unwrap_or_else(|error| error.into_inner()) = Arc::new(connection);
                Ok(())
            }
            Err(error) => {
                let _ = self.events.send(AgentEvent::Exited { code: None });
                Err(error)
            }
        }
    }

    fn has_command(&self, name: &str) -> bool {
        lock(&self.connection().state)
            .commands
            .as_ref()
            .is_some_and(|(_, commands)| commands.iter().any(|item| item.name == name))
    }

    fn submit_blocks(&self, blocks: &[Value], is_steer: bool) -> Result<(), AgentError> {
        self.submit_blocks_with_options(blocks, is_steer, &super::TurnOptions::default(), None)
    }

    fn submit_blocks_with_options(
        &self, blocks: &[Value], is_steer: bool, options: &super::TurnOptions, meta: Option<Value>,
    ) -> Result<(), AgentError> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|error| error.into_inner());
        let connection = self.connection_after_control();
        let session_id = {
            let state = lock(&connection.state);
            if state.stopped {
                return Err(AgentError::NotRunning);
            }
            state.native_id.clone().ok_or(AgentError::NotRunning)?
        };
        if !is_steer {
            if lock(&connection.state).turn.is_some() {
                return Err(AgentError::Rejected { message: "a prompt is already active".into() });
            }
            let (planning, native, was_planning, base) = {
                let state = lock(&connection.state);
                (
                    options.plan_mode.unwrap_or(state.plan_mode),
                    state.config.supports_plan_mode(),
                    state.plan_mode,
                    options.permission_mode.clone().unwrap_or_else(|| state.base_permission.clone()),
                )
            };
            if planning {
                if native {
                    let request = {
                        let mut state = lock(&connection.state);
                        if !was_planning {
                            state.work_mode_before_plan = state.config.current_work_mode(&session_id);
                        }
                        state.config.plan_mode_request(&session_id)
                    };
                    if let Some(request) = request {
                        let response = request.send(&connection.rpc, SESSION_TIMEOUT).map_err(map_rpc)?;
                        lock(&connection.state).config.apply(&request, &response);
                    }
                    lock(&connection.state).permission_mode = PermissionMode::Supervised;
                } else {
                    apply_permission_mode(&connection.rpc, &connection.state, &session_id, &PermissionMode::Supervised, &self.events)?;
                }
            } else if was_planning || options.permission_mode.is_some() {
                let restore = {
                    let state = lock(&connection.state);
                    if was_planning && state.config.is_in_plan_mode()
                        && state.config.permission_request(&session_id, &base).is_none() {
                        state.work_mode_before_plan.clone()
                    } else { None }
                };
                if let Some(request) = restore {
                    let response = request.send(&connection.rpc, SESSION_TIMEOUT).map_err(map_rpc)?;
                    lock(&connection.state).config.apply(&request, &response);
                }
                apply_permission_mode(&connection.rpc, &connection.state, &session_id, &base, &self.events)?;
            }
            {
                let mut state = lock(&connection.state);
                state.plan_mode = planning;
                state.base_permission = base;
                if !planning { state.work_mode_before_plan = None; }
            }
            apply_session_options(
                &connection.rpc, &connection.state, &session_id,
                options.model.as_deref(), options.effort.as_deref(),
            )?;
        }

        let mut state = lock(&connection.state);
        if state.stopped || connection.retired.load(Ordering::Acquire) || (is_steer && state.turn.is_none()) {
            return Err(AgentError::NotRunning);
        }
        let prompt = if state.plan_mode && !state.config.supports_plan_mode() {
            planning_blocks(blocks)
        } else {
            blocks.to_vec()
        };
        let mut params = json!({ "sessionId": session_id, "prompt": prompt });
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        let request = connection.rpc.request_stream(
            "session/prompt",
            params,
        ).map_err(map_rpc)?;
        let turn_id = if let Some(turn) = &mut state.turn {
            turn.requests.push(request);
            turn.id.clone()
        } else {
            let n = self.turn_seq.fetch_add(1, Ordering::Relaxed);
            let turn_id = format!("turn-{n}");
            state.turn = Some(PromptTurn {
                id: turn_id.clone(),
                initial_request: request,
                requests: vec![request],
                outcome: None,
                cancel_done: None,
                usage_baseline: state.next_usage_baseline.take(),
            });
            let _ = self.events.send(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
            turn_id
        };
        emit_user_prompt(&self.events, &turn_id, blocks, format!("prompt-{request}"));
        if !is_steer {
            let _ = self.events.send(AgentEvent::Status { status: RunStatus::Running });
        }
        Ok(())
    }

    fn steer_extension(&self, method: &str, blocks: &[Value]) -> Result<(), AgentError> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|error| error.into_inner());
        let connection = self.connection_after_control();
        let (session_id, turn_id, fallback_plan) = {
            let state = lock(&connection.state);
            if state.stopped || connection.retired.load(Ordering::Acquire) || state.turn.is_none() {
                return Err(AgentError::NotRunning);
            }
            (
                state.native_id.clone().ok_or(AgentError::NotRunning)?,
                state.turn.as_ref().ok_or(AgentError::NotRunning)?.id.clone(),
                state.plan_mode && !state.config.supports_plan_mode(),
            )
        };
        let prompt = if fallback_plan { planning_blocks(blocks) } else { blocks.to_vec() };
        let result = connection.rpc.request(
            method, json!({ "sessionId": session_id, "prompt": prompt }), SESSION_TIMEOUT,
        ).map_err(|error| match error {
            RpcError::Remote { code: -32601, .. } => AgentError::Unsupported { op: "steer".into() },
            error => map_rpc(error),
        })?;
        match result.get("outcome").and_then(Value::as_str) {
            Some("injected") => {
                emit_user_prompt(&self.events, &turn_id, blocks, format!(
                    "steer-{}", NEXT_STEER_ITEM.fetch_add(1, Ordering::Relaxed),
                ));
                Ok(())
            }
            Some("promptRequired") => Err(AgentError::NotRunning),
            _ => Err(AgentError::Protocol { message: "invalid steering response".into() }),
        }
    }
}

impl AcpConnection {
    fn cancel_and_wait(&self, events: &Sender<AgentEvent>) -> Result<(), AgentError> {
        let (session_id, pending, completed) = {
            let mut state = lock(&self.state);
            if state.stopped || state.status == ConnectionStatus::Closed || self.retired.load(Ordering::Acquire) {
                return Err(AgentError::NotRunning);
            }
            let id = state.native_id.clone().ok_or(AgentError::NotRunning)?;
            let completed = state.turn.as_mut().map(|turn| {
                let (done, completed) = mpsc::channel();
                turn.cancel_done = Some(done);
                completed
            });
            let pending: Vec<_> = state.pending.drain().collect();
            (id, pending, completed)
        };
        for (approval_id, approval) in pending {
            if self.rpc.respond(&approval.id, json!({ "outcome": { "outcome": "cancelled" } })).is_ok() {
                let state = lock(&self.state);
                if state.stopped || state.status == ConnectionStatus::Closed {
                    return Err(AgentError::NotRunning);
                }
                let _ = events.send(AgentEvent::ApprovalResolved {
                    approval_id, decision: Some(ApprovalDecision::Cancel),
                });
            }
        }
        let notified = self.rpc.notify("session/cancel", json!({ "sessionId": session_id }));
        // Dropping the sender also wakes us when the transport closes.
        if let Some(completed) = completed {
            let _ = completed.recv();
        }
        notified.map_err(map_rpc)
    }

    fn join_pump(&self) {
        if let Some(pump) = self.pump.lock().unwrap_or_else(|error| error.into_inner()).take() {
            let _ = pump.join();
        }
    }
}

fn render_id(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn map_rpc(err: RpcError) -> AgentError {
    match err {
        RpcError::Remote { code, message, .. } if code == AUTH_REQUIRED => AgentError::Rejected {
            message: format!("auth_required: {message}"),
        },
        RpcError::Remote { message, .. } => AgentError::Protocol { message },
        RpcError::Timeout => AgentError::Io {
            message: "timeout".into(),
        },
        RpcError::Closed => AgentError::NotRunning,
        RpcError::Protocol { message } => AgentError::Protocol { message },
    }
}

impl AcpAdapter {
    fn native_program(&self) -> String {
        provider_login::from_name(self.profile.id)
            .map(|kind| provider_login::login_cmd(kind).program)
            .unwrap_or_else(|| self.profile.program.into())
    }
}

fn native_command(program: String, args: Vec<String>) -> Result<(String, Vec<String>), AgentError> {
    #[cfg(windows)]
    {
        let (path, mut prefix) = provider_login::native_cli(&program).ok_or(AgentError::NotFound { what: program })?;
        prefix.extend(args);
        Ok((path.to_string_lossy().into_owned(), prefix))
    }
    #[cfg(not(windows))]
    Ok((program, args))
}

fn version_of(program: &str, path: &Path) -> Result<String, String> {
    let (program, args) = native_command(program.into(), vec!["--version".into()]).map_err(|err| err.to_string())?;
    let path = if Path::new(&program).is_absolute() { Path::new(&program) } else { path };
    crate::providers::provider_probe::cached_version(path, &args, || run_version(&program, &args))
}

fn run_version(program: &str, args: &[String]) -> Result<String, String> {
    let out = crate::sys::cmd(program).args(args).output().map_err(|err| err.to_string())?;
    if !out.status.success() {
        return Err(format!("{program} --version exited {}", out.status));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return Err("empty --version output".into());
    }
    Ok(line.to_string())
}

fn lock(state: &Arc<Mutex<LiveState>>) -> MutexGuard<'_, LiveState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(all(test, unix))]
fn start_live_for_test(
    spec: LaunchSpec,
    params: StartParams,
    cwd: String,
    profile: AcpProfile,
    events: Sender<AgentEvent>,
) -> Result<Box<AcpLive>, AgentError> {
    let rpc = RpcClient::spawn(&spec, WireStyle::JsonRpc2)?;
    start_live(spec, rpc, params, cwd, profile, events)
}

#[cfg(test)]
fn map_session_update_for_test(params: &Value) -> Vec<AgentEvent> {
    let (tx, rx) = std::sync::mpsc::channel();
    let state = Arc::new(Mutex::new(LiveState {
        native_id: Some("sess-1".into()),
        agy_stop_baseline: None,
        pending: HashMap::new(),
        session_allowed: HashSet::new(),
        permission_mode: PermissionMode::Supervised,
        base_permission: PermissionMode::Supervised,
        plan_mode: false,
        work_mode_before_plan: None,
        unknown: AtomicU64::new(0),
        stopped: false,
        status: ConnectionStatus::Open,
        turn: None,
        loading: None,
        can_close: false,
        config: SessionConfig::default(),
        commands: None,
        builtin_compact: false,
        next_usage_baseline: None,
    }));
    handle_update(params, &state, &tx);
    drop(tx);
    rx.iter().collect()
}

#[cfg(test)]
mod tests;
