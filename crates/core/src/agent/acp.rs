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

use crate::{dlog, model_catalog::Model, provider_login};
use crate::session::PermissionMode;

use super::acp_config::{Selector, SessionConfig};
use super::location::{self, build_launch, location_cwd, CommandSpec, HostOs, LaunchSpec, Location};
use super::rpc::{Incoming, RpcClient, RpcError, WireStyle};
use super::{
    prompt::{encode_image, PromptPart},
    bound, Adapter, AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest,
    Availability, Capabilities, DeltaStream, DETAIL_MAX_BYTES, ItemKind, ItemOutcome, ItemPhase,
    ITEM_TEXT_MAX_BYTES, Live, ProviderId, RunStatus, StartParams, TurnOutcome,
    SlashCommand, ThreadId,
};

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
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
        let agents = crate::acp_agents::list(home);
        crate::acp_agents::remember_labels(&agents);
        agents.iter().map(|agent| Arc::new(Self::custom(agent)) as Arc<dyn Adapter>).collect()
    }

    /// 登録した任意の ACP コマンド。
    pub fn custom(agent: &crate::acp_agents::AcpAgent) -> Self {
        Self::new(AcpProfile {
            native_instructions: false,
            id: crate::acp_agents::interned(&agent.id),
            program: crate::acp_agents::interned(&agent.command),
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
            Some(_) => match version_of(&program) {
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
        let spec = self.launch(&params, &cwd)?;
        let rpc = RpcClient::spawn_for(&spec, WireStyle::JsonRpc2, self.profile.id, &params)?;
        Ok(start_live(spec, rpc, params, cwd, self.profile.clone(), events)?)
    }
}

impl AcpAdapter {
    fn launch(&self, params: &StartParams, cwd: &str) -> Result<LaunchSpec, AgentError> {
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
        let env = match &params.location {
            Location::Wsl { distro } => location::wsl_login_path(distro)
                .map(|path| vec![("PATH".to_string(), path)])
                .unwrap_or_default(),
            Location::Native => Vec::new(),
        };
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
        let spec = self.launch(&params, &cwd).map_err(|_| "spawn")?;
        let rpc = RpcClient::spawn(&spec, WireStyle::JsonRpc2).map_err(|_| "spawn")?;
        Ok((workspace, rpc, cwd))
    }

    pub(crate) fn discover_models(&self, location: &Location) -> Result<Vec<Model>, &'static str> {
        let (_workspace, rpc, cwd) = self.open_probe(location)?;
        let caps = initialize(&rpc).map_err(|error| catalog_error(error, "initialize"))?;
        let opened = rpc.request("session/new", session_open_params(&cwd), SESSION_TIMEOUT)
            .map_err(|error| catalog_error(error, "model_list_response"))?;
        let session_id = opened_session_id(&opened, None).map_err(|_| "model_list_response")?;
        let mut config = SessionConfig::default();
        config.update(&opened);
        let models = discover_efforts(&rpc, &session_id, config, self.profile.id);
        if can_close(&caps) {
            let _ = rpc.request("session/close", json!({ "sessionId": session_id }), STOP_GRACE);
        }
        let _ = rpc.stop(STOP_GRACE);
        Ok(models)
    }

    /// `initialize` の後に拡張メソッドを一度だけ呼ぶ。セッションは作らない。
    pub(crate) fn probe_ext(&self, location: &Location, method: &str) -> Result<Value, &'static str> {
        let (_workspace, rpc, _cwd) = self.open_probe(location)?;
        let result = initialize(&rpc)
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

const AGY_TRANSCRIPT_READ_MAX: u64 = 1024 * 1024;
const AGY_TRANSCRIPT_SYNC_MAX: u64 = 32 * 1024 * 1024;
const AGY_TRANSCRIPT_LINE_MAX: usize = 1024 * 1024;

#[derive(Default)]
struct AgyStopHookWatcher {
    native_id: Option<String>,
    path: Option<PathBuf>,
    offset: u64,
    read_offset: u64,
    pending: Vec<u8>,
    discarding_line: bool,
    discarded_line_bytes: u64,
    seen: HashSet<String>,
}

fn agy_transcript_path(location: &Location, native_id: &str) -> Option<PathBuf> {
    if native_id.is_empty() || native_id.chars().any(|character| matches!(character, '/' | '\\' | '.')) {
        return None;
    }
    let home = match location {
        Location::Native => crate::sys::home_dir(),
        Location::Wsl { distro } => {
            let home = location::wsl_home(distro).ok()?;
            PathBuf::from(location::wsl_unc(&home, distro).ok()?)
        }
    };
    Some(home.join(".gemini/antigravity-cli/brain").join(native_id)
        .join(".system_generated/logs/transcript.jsonl"))
}

fn agy_stop_hook_file_len(location: &Location, native_id: &str) -> Option<u64> {
    match std::fs::metadata(agy_transcript_path(location, native_id)?) {
        Ok(metadata) => Some(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(_) => None,
    }
}

fn extract_agy_stop_hook_reason(content: &str) -> Option<String> {
    let content = if let Some(start) = content.rfind("<SYSTEM_MESSAGE>") {
        let inner = &content[start + "<SYSTEM_MESSAGE>".len()..];
        inner.find("</SYSTEM_MESSAGE>").map_or(inner, |end| &inner[..end])
    } else {
        content
    };
    let content = content.trim();
    let reason = content.strip_prefix("Stop hook blocked termination:")?.trim();
    Some(bound(reason, ITEM_TEXT_MAX_BYTES))
}

fn sync_agy_stop_hook(
    watcher: &mut AgyStopHookWatcher,
    location: &Location,
    state: &Arc<Mutex<LiveState>>,
    events: &Sender<AgentEvent>,
) {
    let (native_id, baseline) = {
        let state = lock(state);
        (state.native_id.clone(), state.agy_stop_baseline.clone())
    };
    let Some(native_id) = native_id else { return };
    let native_id_changed = watcher.native_id.as_deref() != Some(&native_id);
    if native_id_changed || watcher.path.is_none() {
        let Some(path) = agy_transcript_path(location, &native_id) else { return };
        watcher.path = Some(path);
    }
    if native_id_changed {
        let path = watcher.path.as_ref().expect("transcript path was resolved");
        watcher.offset = baseline.as_ref().filter(|(id, _)| id == &native_id).map_or_else(
            || std::fs::metadata(&path).map_or(0, |metadata| metadata.len()),
            |(_, offset)| *offset,
        );
        watcher.read_offset = watcher.offset;
        watcher.native_id = Some(native_id);
        watcher.pending.clear();
        watcher.discarding_line = false;
        watcher.discarded_line_bytes = 0;
        watcher.seen.clear();
    }
    let Some(path) = watcher.path.as_ref() else { return };
    let Ok(metadata) = std::fs::metadata(path) else { return };
    let len = metadata.len();
    if len == watcher.read_offset { return; }
    if len < watcher.read_offset {
        watcher.offset = 0;
        watcher.read_offset = 0;
        watcher.pending.clear();
        watcher.discarding_line = false;
        watcher.discarded_line_bytes = 0;
    }
    let Ok(mut file) = std::fs::File::open(path) else { return };
    if file.seek(SeekFrom::Start(watcher.read_offset)).is_err() { return; }
    let mut records = Vec::new();
    let mut synced_bytes = 0;
    while watcher.read_offset < len && synced_bytes < AGY_TRANSCRIPT_SYNC_MAX {
        let chunk_len = AGY_TRANSCRIPT_READ_MAX.min(AGY_TRANSCRIPT_SYNC_MAX - synced_bytes);
        let mut bytes = Vec::with_capacity(chunk_len as usize);
        if (&mut file).take(chunk_len).read_to_end(&mut bytes).is_err() { break; }
        if bytes.is_empty() { break; }
        let bytes_read = bytes.len() as u64;
        watcher.read_offset = watcher.read_offset.saturating_add(bytes_read);
        synced_bytes = synced_bytes.saturating_add(bytes_read);
        watcher.pending.extend_from_slice(&bytes);
        loop {
            if watcher.discarding_line {
                let Some(end) = watcher.pending.iter().position(|byte| *byte == b'\n') else {
                    watcher.discarded_line_bytes = watcher.discarded_line_bytes.saturating_add(watcher.pending.len() as u64);
                    watcher.pending.clear();
                    break;
                };
                watcher.pending.drain(..=end);
                watcher.offset = watcher.offset.saturating_add(watcher.discarded_line_bytes).saturating_add(end as u64 + 1);
                watcher.discarded_line_bytes = 0;
                watcher.discarding_line = false;
                continue;
            }
            let Some(end) = watcher.pending.iter().position(|byte| *byte == b'\n') else {
                if watcher.pending.len() > AGY_TRANSCRIPT_LINE_MAX {
                    watcher.discarded_line_bytes = watcher.pending.len() as u64;
                    watcher.pending.clear();
                    watcher.discarding_line = true;
                }
                break;
            };
            let line: Vec<_> = watcher.pending.drain(..=end).collect();
            let line_start = watcher.offset;
            watcher.offset = watcher.offset.saturating_add(line.len() as u64);
            if line.len() > AGY_TRANSCRIPT_LINE_MAX { continue; }
            if let Ok(record) = serde_json::from_slice::<Value>(&line[..line.len().saturating_sub(1)]) {
                if record.get("type").and_then(Value::as_str) == Some("SYSTEM_MESSAGE") {
                    if let Some(reason) = record.get("content").and_then(Value::as_str).and_then(extract_agy_stop_hook_reason) {
                        let key = record.get("step_index").and_then(Value::as_u64)
                            .map(|step| format!("step:{step}"))
                            .unwrap_or_else(|| format!("offset:{line_start}"));
                        if watcher.seen.insert(key.clone()) {
                            records.push((key, reason));
                        }
                    }
                }
            }
        }
    }
    for (key, reason) in records {
        dlog::kv("agy.stop-hook.continuation", &[
            ("session", watcher.native_id.as_deref().unwrap_or("")),
            ("key", &key),
            ("reason_bytes", &reason.len().to_string()),
        ]);
        let turn_id = {
            let state = lock(state);
            state.turn.as_ref().map(|turn| turn.id.clone())
                .or_else(|| state.native_id.clone()).unwrap_or_default()
        };
        let _ = events.send(AgentEvent::Item {
            turn_id,
            item_id: format!("agy-stop-hook:{key}"),
            phase: ItemPhase::Completed,
            kind: ItemKind::Hook {
                event: "Stop".into(),
                label: "Stop".into(),
                status: super::HookStatus::Blocked,
                source: None,
                duration_ms: None,
            },
            text: reason,
            exit_code: None,
            outcome: None,
        });
    }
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
            config: SessionConfig::default(),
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

fn initialize(rpc: &RpcClient) -> Result<Value, RpcError> {
    let init = rpc.request(
        "initialize",
        json!({
            "protocolVersion": ACP_VERSION,
            "clientCapabilities": {
                "fs": { "readTextFile": false, "writeTextFile": false },
                "terminal": false
            },
            "clientInfo": {
                "name": "hisyocode",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
        INIT_TIMEOUT,
    )?;
    let version = init["protocolVersion"].as_u64();
    if version != Some(ACP_VERSION) {
        return Err(RpcError::Protocol {
            message: format!("unsupported ACP protocolVersion: {version:?}"),
        });
    }
    Ok(init["agentCapabilities"].clone())
}

fn can_close(caps: &Value) -> bool {
    caps.pointer("/sessionCapabilities/close").is_some_and(|value| !value.is_null())
}

fn can_resume(caps: &Value) -> bool {
    caps.pointer("/sessionCapabilities/resume").is_some_and(|value| !value.is_null())
}

fn session_open_params(cwd: &str) -> Value {
    json!({ "cwd": cwd, "mcpServers": [] })
}

/// hisyocode の MCP を、HTTP の MCP を受けると通知した ACP エージェントへ渡す。
fn hisyocode_mcp_server(caps: &Value, params: &StartParams) -> Option<Value> {
    if caps.pointer("/mcpCapabilities/http") != Some(&Value::Bool(true)) {
        return None;
    }
    let endpoint = crate::mcp_selection::agent_endpoint(params)?;
    Some(json!({
        "type": "http",
        "name": crate::mcp_selection::HISYOCODE_SERVER,
        "url": endpoint.url,
        "headers": [{"name": "Authorization", "value": format!("Bearer {}", endpoint.token)}],
    }))
}

fn handshake(
    rpc: &RpcClient,
    state: &Arc<Mutex<LiveState>>,
    params: &StartParams,
    cwd: &str,
    profile: &AcpProfile,
    events: &Sender<AgentEvent>,
) -> Result<bool, AgentError> {
    let caps = initialize(rpc).map_err(map_rpc)?;
    lock(state).can_close = can_close(&caps);
    // Grok accepts image blocks in session/prompt even though initialize omits image support.
    let images = profile.id == "grok" || caps.pointer("/promptCapabilities/image") == Some(&Value::Bool(true));

    let resume = params.resume_native_id.as_deref().zip(profile.resume_method);
    let mut body = session_open_params(cwd);
    if profile.native_instructions {
        if let Some(instructions) = params.project_instructions() {
            body["_meta"] = json!({"antigravity": {"systemPrompt": {"append": instructions}}});
        }
    }
    if let Some(server) = hisyocode_mcp_server(&caps, params) {
        body["mcpServers"] = json!([server]);
    }
    if let Some((id, _)) = resume {
        body["sessionId"] = json!(id);
    }
    if matches!(profile.id, "opencode" | "devin") && !params.additional_folders.is_empty() {
        // ACP の additionalDirectories は対応を通知した CLI にだけ送る。
        let supported = caps.pointer("/sessionCapabilities/additionalDirectories").is_some_and(Value::is_object);
        dlog::kv("acp-workspace-folders", &[
            ("provider", profile.id),
            ("requested", &params.additional_folders.len().to_string()),
            ("supported", &supported.to_string()),
        ]);
        if supported {
            let folders = params.additional_folders.iter()
                .map(|folder| location_cwd(folder, &params.location, HostOs::current()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| AgentError::Io { message: err.to_string() })?;
            body["additionalDirectories"] = json!(folders);
        }
    }
    let opened = match resume {
        Some((_, method)) if method != "session/load" && can_resume(&caps) => {
            match rpc.request(method, body.clone(), SESSION_TIMEOUT) {
                Err(RpcError::Remote { code: -32601, .. }) if caps["loadSession"] == true => {
                    load_session(rpc, state, body)
                }
                result => result,
            }
        }
        Some((_, method)) if caps["loadSession"] == true => {
            match load_session(rpc, state, body.clone()) {
                Err(RpcError::Remote { code: -32601, .. }) if method != "session/load" => {
                    rpc.request(method, body, SESSION_TIMEOUT)
                }
                result => result,
            }
        }
        Some((_, "session/load")) => return Err(AgentError::Unsupported { op: "session/load".into() }),
        Some((_, method)) => rpc.request(method, body, SESSION_TIMEOUT),
        None => rpc.request("session/new", body, SESSION_TIMEOUT),
    }.map_err(map_rpc)?;
    let session_id = opened_session_id(&opened, resume.map(|(id, _)| id))?;
    rpc.bind_session(&session_id)?;
    let agy_stop_baseline = if profile.id == "agy" {
        agy_stop_hook_file_len(&params.location, &session_id).map(|len| (session_id.clone(), len))
    } else {
        None
    };
    {
        let mut st = lock(state);
        st.native_id = Some(session_id.clone());
        st.agy_stop_baseline = agy_stop_baseline;
        st.commands = st.commands.take().filter(|(id, _)| id == &session_id);
        st.config.update(&opened);
    }
    apply_permission_mode(rpc, state, &session_id, &params.permission_mode, events)?;
    apply_session_options(rpc, state, &session_id, params.model.as_deref(), params.effort.as_deref())?;
    let usage_baseline = if profile.id != "opencode" {
        None
    } else if resume.is_some() {
        crate::scan::opencode_usage_baseline(&crate::sys::home_dir(), &params.location, &session_id)
    } else {
        Some(0)
    };

    let mut state = lock(state);
    state.next_usage_baseline = usage_baseline;
    if state.status == ConnectionStatus::Closed {
        return Err(AgentError::NotRunning);
    }
    state.status = ConnectionStatus::Open;
    let model = state.config.current_model().unwrap_or_default().to_owned();
    let _ = events.send(AgentEvent::Started { native_session_id: session_id, model });
    if let Some((_, commands)) = &state.commands {
        let _ = events.send(AgentEvent::AvailableCommands { commands: commands.clone() });
    }
    Ok(images)
}

fn load_session(rpc: &RpcClient, state: &Arc<Mutex<LiveState>>, params: Value) -> Result<Value, RpcError> {
    let (tx, rx) = mpsc::channel();
    {
        let mut state = lock(state);
        let id = rpc.request_stream("session/load", params)?;
        state.loading = Some((id, tx));
    }
    rx.recv_timeout(SESSION_TIMEOUT).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => RpcError::Timeout,
        mpsc::RecvTimeoutError::Disconnected => RpcError::Closed,
    })?
}

/// ACP v1 の session/resume と session/load の応答は sessionId を返さない（新規の session/new だけが返す）。
/// 再開のときは要求した id をそのまま使う。
fn opened_session_id(opened: &Value, resumed: Option<&str>) -> Result<String, AgentError> {
    if let Some(id) = opened.get("sessionId").and_then(Value::as_str) {
        return Ok(id.to_string());
    }
    match resumed.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => Ok(id.to_string()),
        None => Err(AgentError::Protocol {
            message: "session response missing sessionId".into(),
        }),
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
        params.model = state.config.current_model().map(str::to_owned);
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

/// OpenCode の ACP は使用量を返さないので、ターンの終わりに OpenCode の記録から読んで履歴へ残す。
/// 状態のロックは持たずに呼ぶ。読めたときは次のターンの区切りも返す。
fn read_opencode_usage(
    location: &Location, native_id: &str, baseline: Option<u64>,
) -> (Vec<crate::session::ReportedUsage>, Option<u64>) {
    #[cfg(test)]
    {
        let gate = USAGE_READ_GATE.lock().unwrap_or_else(|error| error.into_inner())
            .take_if(|(id, _, _)| id == native_id);
        if let Some((_, started, release)) = gate {
            let _ = started.send(());
            let _ = release.recv();
        }
    }
    match crate::scan::opencode_turn_usage(&crate::sys::home_dir(), location, native_id, baseline) {
        Ok(read) => (read.records, read.last_message_ms),
        Err(error) => {
            dlog::err("agent.opencode.usage", &format!("session={native_id} {error}"));
            (Vec::new(), None)
        }
    }
}

/// テストで OpenCode の記録の読み込みを止めておくための、セッション単位の一回きりの門。
#[cfg(test)]
static USAGE_READ_GATE: Mutex<Option<(String, Sender<()>, Receiver<()>)>> = Mutex::new(None);

fn send_opencode_usage(records: Vec<crate::session::ReportedUsage>, events: &Sender<AgentEvent>) {
    if records.is_empty() {
        return;
    }
    let mut total = crate::session::TokenUsage::default();
    for record in &records {
        total.add(&record.usage);
    }
    let _ = events.send(AgentEvent::Usage { usage: total });
    let _ = events.send(AgentEvent::ReportedUsage { records });
}

fn finish_turn(state: &mut LiveState, events: &Sender<AgentEvent>, outcome: Option<TurnOutcome>) {
    state.pending.clear();
    let Some(turn) = state.turn.take() else { return };
    let _ = events.send(AgentEvent::TurnCompleted {
        turn_id: turn.id,
        outcome: outcome.or(turn.outcome).unwrap_or(TurnOutcome::Interrupted),
    });
    let _ = events.send(AgentEvent::Status { status: RunStatus::Idle });
    if let Some(done) = turn.cancel_done {
        let _ = done.send(());
    }
}

fn emit_user_prompt(events: &Sender<AgentEvent>, turn_id: &str, blocks: &[Value], item_id: String) {
    let text = blocks.iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>().join("\n");
    if !text.is_empty() {
        let _ = events.send(AgentEvent::Item {
            turn_id: turn_id.to_owned(), item_id, phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage,
            text: bound(&crate::provider_switch::strip_handoff_prompt(crate::agent_projects::strip_prompt(&text)), ITEM_TEXT_MAX_BYTES),
            exit_code: None, outcome: None,
        });
    }
}

fn prompt_outcome(result: Result<Value, RpcError>) -> TurnOutcome {
    match result {
        Ok(value) => match value.get("stopReason").and_then(Value::as_str) {
            Some("end_turn") => TurnOutcome::Completed,
            Some("cancelled") => TurnOutcome::Interrupted,
            reason => TurnOutcome::Failed {
                message: bound(reason.filter(|reason| !reason.is_empty()).unwrap_or("prompt ended"), ITEM_TEXT_MAX_BYTES),
            },
        },
        Err(error) => {
            let message = match error {
                RpcError::Remote { code: AUTH_REQUIRED, message, .. } => format!("auth_required: {message}"),
                RpcError::Remote { message, data, .. } => {
                    let detail = data.as_ref().and_then(|data| {
                        data.get("message").and_then(Value::as_str).or_else(|| data.as_str())
                    }).filter(|detail| !detail.is_empty() && *detail != message);
                    detail.map_or(message.clone(), |detail| format!("{message}: {detail}"))
                }
                error => error.to_string(),
            };
            TurnOutcome::Failed { message: bound(&message, ITEM_TEXT_MAX_BYTES) }
        }
    }
}

fn apply_session_options(
    rpc: &RpcClient,
    state: &Arc<Mutex<LiveState>>,
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(), AgentError> {
    for (selector, value) in [(Selector::Model, model), (Selector::Effort, effort)] {
        let Some(value) = value else { continue };
        let request = lock(state).config.request(session_id, selector, value)?;
        if let Some(request) = request {
            let response = request.send(rpc, SESSION_TIMEOUT).map_err(map_rpc)?;
            lock(state).config.apply(&request, &response);
        }
    }
    Ok(())
}

fn acp_blocks(parts: &[PromptPart], images: bool) -> Result<Vec<Value>, AgentError> {
    if parts.is_empty() {
        return Err(AgentError::Rejected { message: "空".into() });
    }
    let mut blocks = Vec::new();
    for part in parts {
        match part {
            PromptPart::Text(text) => {
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
            }
            PromptPart::LocalImage { path } => {
                if !images {
                    return Err(AgentError::Unsupported { op: "image".into() });
                }
                let (mime, data) = encode_image(path)?;
                blocks.push(json!({
                    "type": "image",
                    "mimeType": mime,
                    "data": data,
                }));
            }
        }
    }
    if blocks.is_empty() {
        return Err(AgentError::Rejected { message: "空".into() });
    }
    Ok(blocks)
}


fn pump(
    incoming: Receiver<Incoming>,
    rpc: Arc<RpcClient>,
    state: Arc<Mutex<LiveState>>,
    events: Sender<AgentEvent>,
    retired: Arc<AtomicBool>,
    agy_location: Option<location::Location>,
    opencode_location: Option<location::Location>,
) {
    let mut agy_stop_watcher = AgyStopHookWatcher::default();
    for item in incoming {
        if retired.load(Ordering::Acquire) {
            break;
        }
        match item {
            Incoming::Notification { method, params } => match method.as_str() {
                "session/update" => {
                    let params = params.as_ref().unwrap_or(&Value::Null);
                    // session/load replays history we already have in the thread log.
                    let history = lock(&state).loading.is_some() && matches!(
                        params.pointer("/update/sessionUpdate").and_then(Value::as_str),
                        Some("user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk"
                            | "tool_call" | "tool_call_update" | "plan")
                    );
                    if !history {
                        let update_kind = params.pointer("/update/sessionUpdate").and_then(Value::as_str).unwrap_or("");
                        if matches!(update_kind,
                            "agent_thought_chunk" | "agent_message_chunk" | "tool_call" | "tool_call_update" | "plan" | "usage_update")
                        {
                            if let Some(location) = agy_location.as_ref() {
                                sync_agy_stop_hook(&mut agy_stop_watcher, location, &state, &events);
                            }
                        }
                        handle_update(params, &state, &events);
                    }
                }
                _ => {
                    lock(&state).unknown.fetch_add(1, Ordering::Relaxed);
                }
            },
            Incoming::Request { id, method, params } => match method.as_str() {
                "session/request_permission" => {
                    handle_permission(id, params.unwrap_or(Value::Null), &rpc, &state, &events);
                }
                _ => {
                    lock(&state).unknown.fetch_add(1, Ordering::Relaxed);
                    let _ = rpc.respond_error(&id, -32601, "method not found");
                }
            },
            Incoming::Response { id, result } => {
                let shared = &state;
                let mut state = lock(shared);
                if state.loading.as_ref().is_some_and(|(loading, _)| *loading == id) {
                    if let Some((_, reply)) = state.loading.take() {
                        let _ = reply.send(result);
                    }
                    continue;
                }
                let native_id = state.native_id.clone();
                let Some(turn) = &mut state.turn else { continue };
                if !turn.requests.contains(&id) {
                    continue;
                }
                turn.requests.retain(|request| *request != id);
                let auth_required = matches!(&result, Err(RpcError::Remote { code: AUTH_REQUIRED, .. }));
                let outcome = prompt_outcome(result);
                if id == turn.initial_request {
                    if auth_required {
                        if let TurnOutcome::Failed { message } = &outcome {
                            let _ = events.send(AgentEvent::Error { message: message.clone(), fatal: false });
                        }
                    }
                    turn.outcome = Some(outcome);
                } else {
                    match outcome {
                        TurnOutcome::Failed { message } => {
                            let _ = events.send(AgentEvent::Error {
                                message: format!("割り込み送信に失敗: {message}"), fatal: false,
                            });
                        }
                        outcome => turn.outcome = Some(outcome),
                    }
                }
                if turn.requests.is_empty() {
                    let report = opencode_location.as_ref().zip(native_id).map(|(location, native_id)| {
                        (location, native_id, turn.usage_baseline)
                    });
                    if let Some((location, native_id, baseline)) = report {
                        // 記録を読むあいだはロックを手放す。割り込み送信が入ったらターンは続き、終わりにまた読む。
                        drop(state);
                        let (records, next_baseline) = read_opencode_usage(location, &native_id, baseline);
                        state = lock(shared);
                        if state.turn.as_ref().is_none_or(|turn| !turn.requests.is_empty()) {
                            continue;
                        }
                        state.next_usage_baseline = next_baseline;
                        send_opencode_usage(records, &events);
                    }
                    let agy_sync = agy_location.as_ref().map(|location| (location.clone(), state.native_id.clone()));
                    if let Some((location, Some(_))) = agy_sync {
                        drop(state);
                        sync_agy_stop_hook(&mut agy_stop_watcher, &location, &shared, &events);
                        state = lock(shared);
                        if state.turn.as_ref().is_none_or(|turn| !turn.requests.is_empty()) {
                            continue;
                        }
                    }
                    finish_turn(&mut state, &events, None);
                }
            }
            Incoming::Closed { code, stderr_tail } => {
                let mut state = lock(&state);
                state.loading.take();
                let was_open = state.status == ConnectionStatus::Open;
                let unexpected = was_open && !state.stopped;
                state.status = ConnectionStatus::Closed;
                state.turn.take();
                state.pending.clear();
                drop(state);
                if unexpected {
                    let reason = if stderr_tail.trim().is_empty() {
                        agy_location.as_ref().and_then(|location| {
                            agy_exit_reason(rpc.provider_pid()?, location)
                        })
                    } else {
                        Some(stderr_tail)
                    };
                    let _ = events.send(AgentEvent::Error {
                        message: acp_exit_message(code, reason.as_deref()),
                        fatal: true,
                    });
                }
                if was_open {
                    let _ = events.send(AgentEvent::Exited { code });
                }
                break;
            }
        }
    }
}

fn agy_exit_reason(pid: u32, location: &location::Location) -> Option<String> {
    let home = crate::sys::home_dir();
    let log_dir = home.join(".gemini/antigravity-cli/log");
    match location {
        location::Location::Wsl { distro } if cfg!(windows) => {
            let command = format!(
                "cat ~/.gemini/antigravity-cli/log/acp-server-*-{pid}.log 2>/dev/null | tail -c 65536"
            );
            let output = crate::sys::cmd("wsl.exe")
                .args(["-d", distro, "--exec", "sh", "-lc", &command])
                .output()
                .ok()?;
            output.status.success()
                .then(|| agy_reason_from_log(&String::from_utf8_lossy(&output.stdout)))
                .flatten()
        }
        _ => agy_log_reason(&log_dir, pid),
    }
}

fn latest_agy_log(dir: &Path, pid: u32) -> Option<PathBuf> {
    let suffix = format!("-{pid}.log");
    std::fs::read_dir(dir).ok()?.filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("acp-server-") && entry.file_name().to_string_lossy().ends_with(&suffix))
        .max_by_key(|entry| entry.metadata().and_then(|meta| meta.modified()).ok())
        .map(|entry| entry.path())
}

fn acp_exit_message(code: Option<i32>, reason: Option<&str>) -> String {
    let mut message = match code {
        Some(code) => format!("エージェントが終了（コード {code}）"),
        None => "エージェントが終了".into(),
    };
    if let Some(reason) = reason.filter(|reason| !reason.trim().is_empty()) {
        let reason = if reason.to_ascii_lowercase().contains("no space left on device") {
            "ディスクの空きがありません".to_string()
        } else {
            bound(reason, ITEM_TEXT_MAX_BYTES)
        };
        message.push('：');
        message.push_str(&reason);
    }
    message
}

fn agy_log_reason(dir: &Path, pid: u32) -> Option<String> {
    let path = latest_agy_log(dir, pid)?;
    let mut file = std::fs::File::open(path).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(65_536);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.take(65_536).read_to_end(&mut tail).ok()?;
    agy_reason_from_log(&String::from_utf8_lossy(&tail))
}

fn agy_reason_from_log(log: &str) -> Option<String> {
    let mut errors: Vec<_> = log.lines().rev().filter_map(|line| {
        let line = line.trim_start();
        let (prefix, message) = line.split_once("] ")?;
        let stamp = prefix.split_whitespace().next()?.as_bytes();
        (stamp.len() == 5 && matches!(stamp[0], b'E' | b'F')
            && stamp[1..].iter().all(u8::is_ascii_digit))
            .then_some(message.trim())
            .filter(|message| !message.is_empty())
    }).take(5).collect();
    errors.reverse();
    (!errors.is_empty()).then(|| errors.join("\n"))
}

fn handle_update(params: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let update = params.get("update").unwrap_or(params);
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        // The submitted prompt is already recorded locally, even when the agent does not echo it.
        "user_message_chunk" => {}
        "agent_message_chunk" => emit_chunk(
            &session_id,
            update,
            "message",
            DeltaStream::Message,
            events,
        ),
        "agent_thought_chunk" => emit_chunk(
            &session_id,
            update,
            "thought",
            DeltaStream::Reasoning,
            events,
        ),
        "tool_call" | "tool_call_update" => emit_tool(session_id, update, kind == "tool_call", events),
        "plan" => emit_plan(&session_id, update, events),
        "usage_update" => {
            if let Some(used) = update["used"].as_u64() {
                let _ = events.send(AgentEvent::ContextWindow {
                    context: crate::session::ContextWindow {
                        used,
                        max: update["size"].as_u64(),
                        auto_compact_threshold: None,
                    },
                });
            }
        }
        "session_info_update" => {
            if let Some(title) = update.get("title").and_then(Value::as_str) {
                if !title.is_empty() {
                    let _ = events.send(AgentEvent::Title {
                        title: bound(title, ITEM_TEXT_MAX_BYTES),
                    });
                }
            }
            if let Some(meta) = update.get("_meta") {
                if meta.get("opencode/child-session").is_none()
                    && meta.pointer("/opencode~1compaction/status").and_then(Value::as_str) == Some("completed")
                {
                    let _ = events.send(AgentEvent::ContextCompacted { context: None });
                }
                if let Some(retry) = meta.get("opencode/retry") {
                    if !retry.is_null() {
                        let message = retry
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .or_else(|| retry.get("error").and_then(Value::as_str))
                            .unwrap_or("retry");
                        let _ = events.send(AgentEvent::Warning {
                            message: bound(message, ITEM_TEXT_MAX_BYTES),
                        });
                    }
                }
            }
        }
        "available_commands_update" => {
            let Some(commands) = update["availableCommands"].as_array() else { return };
            let commands = commands.iter().filter_map(|item| {
                Some(SlashCommand {
                    name: item["name"].as_str()?.to_owned(),
                    description: item["description"].as_str().unwrap_or_default().to_owned(),
                })
            }).collect::<Vec<_>>();
            let mut st = lock(state);
            if st.native_id.as_ref().is_none_or(|active| active == &session_id) {
                if st.status == ConnectionStatus::Open {
                    let _ = events.send(AgentEvent::AvailableCommands { commands: commands.clone() });
                }
                st.commands = Some((session_id, commands));
            }
        }
        "config_option_update" => {
            let mut st = lock(state);
            if st.native_id.as_ref().is_none_or(|active| active == &session_id) {
                st.config.update(update);
            }
        }
        "current_mode_update"
        | "notice"
        | "compaction_update"
        | "compaction_summary_chunk"
        | "subagent_update"
        | "session_message"
        | "session_message_chunk"
        | "plan_update"
        | "plan_removed" => {}
        _ => {
            lock(state).unknown.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn emit_chunk(
    turn_id: &str,
    update: &Value,
    fallback_id: &str,
    stream: DeltaStream,
    events: &Sender<AgentEvent>,
) {
    let item_id = update
        .get("messageId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map_or_else(|| fallback_id.to_string(), |id| {
            if stream == DeltaStream::Reasoning {
                format!("{fallback_id}:{id}")
            } else {
                id.to_string()
            }
        });
    if stream == DeltaStream::Message {
        let images = crate::conversation_image::content_images(&update["content"]);
        if !images.is_empty() {
            let _ = events.send(AgentEvent::OutputImages {
                turn_id: turn_id.to_string(), item_id: item_id.clone(), images, tool: false,
            });
        }
    }
    let text = content_text(update.get("content"));
    if text.is_empty() { return; }
    let _ = events.send(AgentEvent::Delta {
        turn_id: turn_id.to_string(),
        item_id,
        stream,
        text: bound(&text, ITEM_TEXT_MAX_BYTES),
    });
}

fn emit_tool(turn_id: String, update: &Value, started: bool, events: &Sender<AgentEvent>) {
    let item_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string();
    let tool_kind = update.get("kind").and_then(Value::as_str).unwrap_or("");
    let title = update.get("title").and_then(Value::as_str).unwrap_or("");
    let status = update.get("status").and_then(Value::as_str).unwrap_or("");
    let kind = match tool_kind {
        "execute" => ItemKind::command(
            ["/rawInput/workdir", "/rawInput/cwd"]
                .into_iter().find_map(|key| update.pointer(key).and_then(Value::as_str)),
        ),
        "edit" | "delete" | "move" => ItemKind::FileChange,
        "read" => ItemKind::FileRead,
        "think" => ItemKind::Reasoning,
        "other" | "" if title.is_empty() => ItemKind::ToolCall,
        _ => ItemKind::ToolCall,
    };
    let mut text = if title.is_empty() && started {
        tool_kind.to_string()
    } else {
        title.to_string()
    };
    if let Some(cmd) = update.pointer("/rawInput/command").and_then(Value::as_str) {
        text = cmd.to_string();
    } else if let Some(paths) = location_paths(update.get("locations")) {
        if !paths.is_empty() {
            text = paths.join("\n");
        }
    }
    let phase = match status {
        "pending" | "" if started => ItemPhase::Started,
        "in_progress" => ItemPhase::Updated,
        "completed" | "failed" => ItemPhase::Completed,
        _ if started => ItemPhase::Started,
        _ => ItemPhase::Updated,
    };
    let _ = events.send(AgentEvent::Item {
        turn_id: turn_id.clone(),
        item_id: item_id.clone(),
        phase,
        kind,
        text: bound(&text, ITEM_TEXT_MAX_BYTES),
        exit_code: None,
        outcome: (status == "failed").then_some(ItemOutcome::Failed),
    });
    let mut images = crate::conversation_image::content_images(&update["content"]);
    if images.is_empty() {
        images = crate::conversation_image::content_images(&update["rawOutput"]["content"]);
    }
    if phase == ItemPhase::Completed {
        if let Some(event) = crate::conversation_preview::tool_event(&turn_id, &item_id, update) {
            let _ = events.send(event);
        }
    }
    if !images.is_empty() {
        let _ = events.send(AgentEvent::OutputImages { turn_id, item_id, images, tool: true });
    }
}

fn emit_plan(turn_id: &str, update: &Value, events: &Sender<AgentEvent>) {
    let mut lines = Vec::new();
    if let Some(Value::Array(entries)) = update.get("entries") {
        for entry in entries {
            if let Some(content) = entry.get("content").and_then(Value::as_str) {
                let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
                if status.is_empty() {
                    lines.push(content.to_string());
                } else {
                    lines.push(format!("[{status}] {content}"));
                }
            }
        }
    }
    let _ = events.send(AgentEvent::Item {
        turn_id: turn_id.to_string(),
        item_id: "plan".into(),
        phase: ItemPhase::Updated,
        kind: ItemKind::Plan,
        text: bound(&lines.join("\n"), ITEM_TEXT_MAX_BYTES),
                    exit_code: None,
                    outcome: None,
                });
}

fn handle_permission(
    id: Value,
    params: Value,
    rpc: &RpcClient,
    state: &Arc<Mutex<LiveState>>,
    events: &Sender<AgentEvent>,
) {
    let approval_id = render_id(&id);
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let tool = params.get("toolCall").cloned().unwrap_or(Value::Null);
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if is_preapproved_hisyocode_tool_call(&tool) {
        if let Ok(result) = permission_result(&options, ApprovalDecision::Accept) {
            let option_id = result["outcome"]["optionId"].as_str().unwrap_or("").to_owned();
            if rpc.respond(&id, result).is_ok() {
                crate::dlog::kv("acp-auto-approval", &[
                    ("session", &session_id), ("request", &approval_id),
                    ("tool_kind", "mcp_tool_call"), ("mode", "auto"), ("option", &option_id),
                ]);
                return;
            }
        }
        crate::dlog::kv("acp-auto-approval-failed", &[
            ("session", &session_id), ("request", &approval_id), ("tool_kind", "mcp_tool_call"),
        ]);
    }
    let is_mcp_tool = is_mcp_tool_request(&tool);
    let pending = PendingApproval {
        id, options, session_id: session_id.clone(),
        kind: tool["kind"].as_str().unwrap_or("").to_owned(),
        is_command: is_command_request(&tool),
        is_escalated: is_auto_review_escalated(&params, &tool),
        is_plan_mode_tool: is_plan_mode_switch_request(&tool),
        session_key: session_allow_key(&tool, is_mcp_tool),
    };
    let mut st = lock(state);
    let is_primary_session = st.native_id.as_deref() == Some(&session_id);
    if auto_approve(
        rpc, &pending, &st.permission_mode, &st.session_allowed, st.plan_mode, is_primary_session,
    ).is_some() {
        return;
    }
    st.pending.insert(approval_id.clone(), pending);
    let _ = events.send(AgentEvent::Status {
        status: RunStatus::WaitingApproval,
    });
    let _ = events.send(AgentEvent::Approval {
        request: approval_from_permission(approval_id, session_id, &params, &tool),
    });
}

fn is_preapproved_hisyocode_tool_call(tool: &Value) -> bool {
    if let Some(rule) = tool.pointer("/_meta/cognition.ai~1permissionRule")
        .and_then(Value::as_str)
    {
        if let Some((server, name)) = rule
            .strip_prefix("mcp__")
            .and_then(|rest| rest.split_once("__"))
        {
            if crate::mcp_selection::is_preapproved_hisyocode_tool(server, name) {
                return true;
            }
        }
    }
    if tool.get("name").and_then(Value::as_str) != Some("call_mcp_tool") {
        return false;
    }
    let Some(input) = tool.get("rawInput") else {
        return false;
    };
    let (Some(server), Some(name)) = (
        input.get("ServerName").and_then(Value::as_str),
        input.get("ToolName").and_then(Value::as_str),
    ) else {
        return false;
    };
    crate::mcp_selection::is_preapproved_hisyocode_tool(server, name)
}

fn planning_blocks(blocks: &[Value]) -> Vec<Value> {
    let mut prompt = blocks.to_vec();
    if let Some(block) = prompt.iter_mut().find(|block| block["type"] == "text") {
        block["text"] = json!(crate::plan_doc::wrap_planning_prompt(block["text"].as_str().unwrap_or_default()));
    } else {
        prompt.insert(0, json!({"type": "text", "text": crate::plan_doc::wrap_planning_prompt("")}));
    }
    prompt
}

fn apply_permission_mode(
    rpc: &RpcClient, state: &Arc<Mutex<LiveState>>, session_id: &str, mode: &PermissionMode,
    events: &Sender<AgentEvent>,
) -> Result<(), AgentError> {
    let request = {
        let mut st = lock(state);
        if st.stopped { return Err(AgentError::NotRunning); }
        st.permission_mode = mode.clone();
        let had_pending = !st.pending.is_empty();
        let session_allowed = st.session_allowed.clone();
        let native_id = st.native_id.clone();
        let plan_mode = st.plan_mode;
        st.pending.retain(|id, pending| {
            if pending.session_id != session_id { return true; }
            let is_primary_session = native_id.as_deref() == Some(pending.session_id.as_str());
            let Some(decision) = auto_approve(
                rpc, pending, mode, &session_allowed, plan_mode, is_primary_session,
            ) else { return true; };
            let _ = events.send(AgentEvent::ApprovalResolved {
                approval_id: id.clone(), decision: Some(decision),
            });
            false
        });
        if had_pending && st.pending.is_empty() {
            let _ = events.send(AgentEvent::Status { status: RunStatus::Running });
        }
        st.config.permission_request(session_id, mode)
    };
    if let Some(request) = request {
        let response = request.send(rpc, SESSION_TIMEOUT).map_err(map_rpc)?;
        lock(state).config.apply(&request, &response);
    }
    Ok(())
}

/// 実行系ツールのコマンド文字列。`rawInput` の `command`（標準）か `CommandLine`（`agy acp`）の最初の非空文字列。
fn tool_command_text(tool: &Value) -> Option<&str> {
    ["/rawInput/command", "/rawInput/CommandLine"].iter()
        .find_map(|path| tool.pointer(path).and_then(Value::as_str).filter(|text| !text.is_empty()))
}

fn tool_command_cwd(tool: &Value) -> &str {
    ["/rawInput/cwd", "/rawInput/Cwd", "/rawInput/workdir"].iter()
        .find_map(|path| tool.pointer(path).and_then(Value::as_str))
        .unwrap_or("")
}

/// コマンド入力のキーがあれば（値が文字列でなくても）シェル実行とみなす。
fn has_command_input(tool: &Value) -> bool {
    tool.pointer("/rawInput/command").is_some() || tool.pointer("/rawInput/CommandLine").is_some()
}

fn is_command_request(tool: &Value) -> bool {
    tool.get("name").and_then(Value::as_str) == Some("run_command") || has_command_input(tool)
}

/// `agy acp` の MCP ツール確認は title が `MCP Tool <名前>` になる。
/// `run_command` やコマンド入力を持つ本物のシェル実行は MCP とみなさない。
fn is_mcp_tool_request(tool: &Value) -> bool {
    if is_command_request(tool) {
        return false;
    }
    let title = tool.get("title").and_then(Value::as_str).unwrap_or("").trim();
    title.strip_prefix("MCP Tool ").map(str::trim).is_some_and(|name| !name.is_empty())
}

fn is_plan_mode_switch_request(tool: &Value) -> bool {
    if is_command_request(tool) {
        return false;
    }
    if tool.get("kind").and_then(Value::as_str) == Some("switch_mode") {
        return true;
    }
    let name = tool.get("name").and_then(Value::as_str).map(str::trim);
    if matches!(name, Some("enter_plan_mode" | "exit_plan_mode")) {
        return true;
    }
    let title = tool.get("title").and_then(Value::as_str).unwrap_or("").trim();
    matches!(
        title,
        "enter_plan_mode" | "exit_plan_mode" | "Run enter_plan_mode" | "Run exit_plan_mode"
    )
}

fn is_auto_review_escalated(params: &Value, tool: &Value) -> bool {
    [
        params.pointer("/_meta/antigravity/autoReview"),
        tool.pointer("/_meta/antigravity/autoReview"),
        params.pointer("/_meta/autoReview"),
        tool.pointer("/_meta/autoReview"),
    ]
    .into_iter()
    .flatten()
    .any(|review| format_auto_review_reason(review).is_some())
}

fn requires_auto_confirmation(pending: &PendingApproval) -> bool {
    pending.is_command || pending.is_escalated || matches!(pending.kind.as_str(), "delete" | "move")
}

fn has_allow_always(options: &[Value]) -> bool {
    options.iter().any(|option| option.get("kind").and_then(Value::as_str) == Some("allow_always"))
}

/// 「このセッションで許可」を記憶する操作のキー。操作対象を特定できない要求は記憶しない。
fn session_allow_key(tool: &Value, is_mcp_tool: bool) -> Option<String> {
    let title = tool.get("title").and_then(Value::as_str).unwrap_or("").trim();
    let kind = tool.get("kind").and_then(Value::as_str).unwrap_or("");
    if is_mcp_tool {
        return title.strip_prefix("MCP Tool ").map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| format!("mcp:{name}"));
    }
    if kind == "execute" {
        let command = tool_command_text(tool)?;
        let cwd = tool_command_cwd(tool);
        if let Some(prefix) = command_session_prefix(command) {
            return Some(format!("exec-prefix:{cwd}\0{prefix}"));
        }
        return Some(format!("exec:{cwd}\0{command}"));
    }
    if matches!(kind, "edit" | "delete" | "move") {
        let mut paths = location_paths(tool.get("locations")).unwrap_or_default();
        if paths.is_empty() { return None; }
        paths.sort();
        return Some(format!("{kind}:{}", paths.join("\0")));
    }
    None
}

fn is_shell_meta(ch: char) -> bool {
    matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')' | '{' | '}' | '`' | '$' | '#')
}

/// 単一の単純コマンドのみをトークン化する。シェル制御構文・置換・展開の可能性がある場合は `None`。
fn tokenize_simple_command(command: &str) -> Option<Vec<String>> {
    if command.chars().any(|ch| matches!(ch, '\n' | '\r' | '\0')) {
        return None;
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote = Quote::None;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Quote::None => {
                if ch.is_whitespace() {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                } else if ch == '\'' {
                    quote = Quote::Single;
                    has_token = true;
                } else if ch == '"' {
                    quote = Quote::Double;
                    has_token = true;
                } else if ch == '\\' {
                    let next = chars.next()?;
                    if is_shell_meta(next) {
                        return None;
                    }
                    current.push(next);
                    has_token = true;
                } else if is_shell_meta(ch) {
                    return None;
                } else {
                    current.push(ch);
                    has_token = true;
                }
            }
            Quote::Single => {
                if ch == '\'' {
                    quote = Quote::None;
                } else {
                    current.push(ch);
                }
            }
            Quote::Double => {
                if ch == '"' {
                    quote = Quote::None;
                } else if ch == '$' || ch == '`' {
                    return None;
                } else if ch == '\\' {
                    let next = chars.next()?;
                    match next {
                        '"' | '\\' => current.push(next),
                        '$' | '`' => return None,
                        _ => {
                            current.push('\\');
                            current.push(next);
                        }
                    }
                } else {
                    current.push(ch);
                }
            }
        }
    }
    if quote != Quote::None {
        return None;
    }
    if has_token {
        tokens.push(current);
    }
    if tokens.is_empty() || tokens[0].contains('=') {
        return None;
    }
    Some(tokens)
}

fn command_basename(program: &str) -> Option<String> {
    let base = program.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    (!base.is_empty()).then(|| base.to_owned())
}

fn is_script_interpreter(prog: &str) -> bool {
    matches!(
        prog,
        "python" | "python3" | "node" | "deno" | "bun" | "ruby" | "perl" | "php" | "sh" | "bash" | "zsh"
    ) || prog
        .strip_prefix("python3.")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn is_safe_script_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('-') {
        return false;
    }
    if path.split(['/', '\\']).any(|seg| seg == "..") {
        return false;
    }
    if path.contains('/') || path.contains('\\') {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    [
        ".py", ".pyw", ".js", ".mjs", ".cjs", ".ts", ".mts", ".cts", ".rb", ".pl", ".php", ".sh",
        ".bash", ".zsh",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn is_safe_subcommand(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && arg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':'))
}

fn is_dangerous_git_arg(arg: &str) -> bool {
    if matches!(
        arg,
        "-f" | "--force"
            | "--force-with-lease"
            | "--force-if-includes"
            | "--hard"
            | "-D"
            | "--delete"
            | "--mirror"
            | "--prune"
            | "--exec"
            | "-x"
            | "-c"
            | "--config"
            | "--upload-pack"
            | "--receive-pack"
    ) {
        return true;
    }
    if [
        "--exec=",
        "--upload-pack=",
        "--receive-pack=",
        "--config=",
        "--force-with-lease=",
        "--force-if-includes=",
    ]
    .iter()
    .any(|prefix| arg.starts_with(prefix))
    {
        return true;
    }
    if arg.starts_with('+') {
        return true;
    }
    arg.starts_with('-')
        && !arg.starts_with("--")
        && arg.len() > 1
        && arg[1..].chars().any(|c| matches!(c, 'f' | 'D' | 'x' | 'c'))
}

/// セッション許可を引数変化に耐えるプレフィックス単位へ安全に一般化する。
fn command_session_prefix(command: &str) -> Option<String> {
    let argv = tokenize_simple_command(command)?;
    let prog = command_basename(&argv[0])?;

    if is_script_interpreter(&prog) && argv.len() >= 2 && is_safe_script_path(&argv[1]) {
        return Some(format!("{}\0{}", argv[0], argv[1]));
    }

    match prog.as_str() {
        "git" => {
            let mut sub_idx = 1;
            while sub_idx < argv.len() && argv[sub_idx] == "-C" {
                let dir = argv.get(sub_idx + 1)?;
                if dir.is_empty() || dir.starts_with('-') {
                    return None;
                }
                sub_idx += 2;
            }
            let sub = argv.get(sub_idx)?.as_str();
            if sub.starts_with('-') {
                return None;
            }
            if !matches!(
                sub,
                "status"
                    | "diff"
                    | "log"
                    | "show"
                    | "branch"
                    | "fetch"
                    | "pull"
                    | "push"
                    | "add"
                    | "commit"
                    | "switch"
                    | "checkout"
                    | "merge"
                    | "rebase"
                    | "stash"
                    | "worktree"
                    | "ls-remote"
                    | "rev-parse"
                    | "ls-files"
                    | "tag"
                    | "cherry-pick"
                    | "remote"
                    | "submodule"
            ) {
                return None;
            }
            if argv[sub_idx + 1..].iter().any(|arg| is_dangerous_git_arg(arg)) {
                return None;
            }
            Some(format!("git\0{sub}"))
        }
        "cargo" => {
            let sub = argv.get(1)?.as_str();
            matches!(
                sub,
                "check"
                    | "test"
                    | "build"
                    | "clippy"
                    | "fmt"
                    | "doc"
                    | "bench"
                    | "tree"
                    | "metadata"
                    | "fetch"
                    | "nextest"
            )
            .then(|| format!("cargo\0{sub}"))
        }
        "go" => {
            let sub = argv.get(1)?.as_str();
            matches!(sub, "test" | "build" | "vet" | "fmt" | "list" | "doc" | "env" | "version")
                .then(|| format!("go\0{sub}"))
        }
        "npm" | "pnpm" | "yarn" | "bun" => {
            let sub = argv.get(1)?.as_str();
            if matches!(
                sub,
                "test"
                    | "build"
                    | "lint"
                    | "check"
                    | "typecheck"
                    | "format"
                    | "install"
                    | "ci"
                    | "audit"
                    | "list"
                    | "ls"
            ) {
                return Some(format!("{prog}\0{sub}"));
            }
            if sub == "run" {
                let script = argv.get(2)?;
                if is_safe_subcommand(script) {
                    return Some(format!("{prog}\0run\0{script}"));
                }
            }
            None
        }
        "gh" => {
            let group = argv.get(1)?.as_str();
            let action = argv.get(2)?.as_str();
            (matches!(group, "pr" | "issue" | "run" | "workflow")
                && matches!(action, "view" | "list" | "status" | "diff" | "checks" | "watch"))
            .then(|| format!("gh\0{group}\0{action}"))
        }
        _ => None,
    }
}

fn auto_approve(
    rpc: &RpcClient, pending: &PendingApproval, mode: &PermissionMode,
    session_allowed: &HashSet<(String, String)>, plan_mode: bool, is_primary_session: bool,
) -> Option<ApprovalDecision> {
    // An allow-once reply leaves the next request subject to the thread's current mode.
    let remembered = !plan_mode && pending.session_key.as_ref()
        .is_some_and(|key| session_allowed.contains(&(pending.session_id.clone(), key.clone())));
    let log_mode = if pending.is_plan_mode_tool && !pending.is_escalated {
        "auto"
    } else if !is_primary_session {
        if remembered {
            "session"
        } else if *mode == PermissionMode::Auto && !requires_auto_confirmation(pending) {
            "auto"
        } else {
            return None;
        }
    } else if *mode == PermissionMode::FullAccess {
        "bypass"
    } else if remembered {
        "session"
    } else if *mode == PermissionMode::Auto && !requires_auto_confirmation(pending) {
        "auto"
    } else if *mode == PermissionMode::AutoEdits
        && !pending.is_command
        && !pending.is_escalated
        && matches!(pending.kind.as_str(), "read" | "edit" | "search" | "think" | "fetch")
    {
        "auto"
    } else {
        return None;
    };
    let decision = ApprovalDecision::Accept;
    let result = permission_result(&pending.options, decision).ok()?;
    let option_id = result["outcome"]["optionId"].as_str()?.to_owned();
    if let Err(error) = rpc.respond(&pending.id, result) {
        dlog::err("acp-auto-approval", &error.to_string());
        return None;
    }
    dlog::kv("acp-auto-approval", &[
        ("session", &pending.session_id),
        ("request", &render_id(&pending.id)),
        ("tool_kind", &pending.kind),
        ("mode", log_mode),
        ("option", &option_id),
    ]);
    Some(decision)
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
}

fn format_auto_review_reason(review: &Value) -> Option<String> {
    if let Some(detail) = non_empty_str(review.pointer("/trigger/detail")) {
        return Some(detail.to_owned());
    }
    if let Some(kind) = non_empty_str(review.pointer("/trigger/type")) {
        return Some(kind.to_owned());
    }
    let decision = non_empty_str(review.get("decision"))?;
    let lower = decision.to_ascii_lowercase();
    if matches!(lower.as_str(), "auto_approved" | "auto-approved" | "approved" | "allow" | "allowed") {
        return None;
    }
    if lower == "escalated" {
        return Some("自動判定で確認が必要になりました".into());
    }
    Some(format!("自動判定: {decision}"))
}

fn approval_reason(params: &Value, tool: &Value) -> Option<String> {
    let review_reason = [
        params.pointer("/_meta/antigravity/autoReview"),
        tool.pointer("/_meta/antigravity/autoReview"),
        params.pointer("/_meta/autoReview"),
        tool.pointer("/_meta/autoReview"),
    ]
    .into_iter()
    .flatten()
    .find_map(format_auto_review_reason);
    let raw = review_reason.or_else(|| {
        [
            params.get("reason"),
            tool.get("reason"),
            params.get("description"),
        ]
        .into_iter()
        .find_map(non_empty_str)
        .map(str::to_owned)
    })?;
    Some(bound(&raw, DETAIL_MAX_BYTES))
}

#[cfg(test)]
fn approval_from_tool(id: String, turn_id: String, tool: &Value) -> ApprovalRequest {
    approval_from_permission(id, turn_id, &Value::Null, tool)
}

fn approval_from_permission(id: String, turn_id: String, params: &Value, tool: &Value) -> ApprovalRequest {
    let item_id = tool
        .get("toolCallId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let title = tool.get("title").and_then(Value::as_str).unwrap_or("");
    let kind_name = tool.get("kind").and_then(Value::as_str).unwrap_or("");
    let permission_rule = tool.pointer("/_meta/cognition.ai~1permissionRule")
        .or_else(|| params.pointer("/_meta/cognition.ai~1permissionRule"))
        .and_then(Value::as_str).unwrap_or("");
    let rule_title = permission_rule.strip_prefix("mcp__").and_then(|rest| rest.split_once("__"))
        .map(|(server, name)| format!("MCP Tool {server} / {name}"));
    let display_title = if title.is_empty() && kind_name.is_empty() { rule_title.as_deref().unwrap_or("") } else { title };
    let command = tool_command_text(tool).unwrap_or("").to_string();
    let paths = location_paths(tool.get("locations")).unwrap_or_default();
    let kind = match kind_name {
        "execute" if is_mcp_tool_request(tool) => ApprovalKind::Other { summary: title.to_string() },
        "execute" => ApprovalKind::Command {
            command: if command.is_empty() {
                title.to_string()
            } else {
                command.clone()
            },
            cwd: tool_command_cwd(tool).to_string(),
        },
        "edit" | "delete" | "move" => ApprovalKind::FileChange {
            summary: if title.is_empty() {
                kind_name.to_string()
            } else {
                title.to_string()
            },
            paths,
        },
        _ => ApprovalKind::Other {
            summary: if display_title.is_empty() {
                kind_name.to_string()
            } else {
                display_title.to_string()
            },
        },
    };
    let detail = if !command.is_empty() {
        Some(bound(&command, DETAIL_MAX_BYTES))
    } else if display_title.is_empty() {
        None
    } else {
        Some(bound(display_title, DETAIL_MAX_BYTES))
    };
    let reason = approval_reason(params, tool);
    let diff = tool.get("content").and_then(super::approval_diff::from_acp_content);
    ApprovalRequest {
        id,
        turn_id,
        item_id,
        kind,
        detail,
        reason,
        diff,
    }
}

fn permission_result(options: &[Value], decision: ApprovalDecision) -> Result<Value, AgentError> {
    if matches!(decision, ApprovalDecision::Cancel) {
        return Ok(json!({ "outcome": { "outcome": "cancelled" } }));
    }
    let wanted = match decision {
        ApprovalDecision::Accept => &["allow_once", "allow_always"][..],
        ApprovalDecision::AcceptForSession => &["allow_always", "allow_once"][..],
        ApprovalDecision::Decline => &["reject_once", "reject_always"][..],
        ApprovalDecision::Cancel => unreachable!(),
    };
    for kind in wanted {
        if let Some(opt) = options.iter().find(|o| o.get("kind").and_then(Value::as_str) == Some(*kind))
        {
            let option_id = opt.get("optionId").and_then(Value::as_str).ok_or_else(|| {
                AgentError::Protocol {
                    message: "permission option missing optionId".into(),
                }
            })?;
            return Ok(json!({ "outcome": { "outcome": "selected", "optionId": option_id } }));
        }
    }
    Err(AgentError::Protocol {
        message: format!("no permission option for {decision:?}"),
    })
}

fn content_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(Value::Array(parts)) = content.get("content") {
        let mut out = Vec::new();
        for part in parts {
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                out.push(t);
            }
        }
        return out.join("");
    }
    String::new()
}

fn location_paths(value: Option<&Value>) -> Option<Vec<String>> {
    let Value::Array(items) = value? else {
        return None;
    };
    Some(
        items
            .iter()
            .filter_map(|v| v.get("path").and_then(Value::as_str).map(str::to_string))
            .collect(),
    )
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

fn version_of(program: &str) -> Result<String, String> {
    let (program, args) = native_command(program.into(), vec!["--version".into()]).map_err(|err| err.to_string())?;
    let out = crate::sys::cmd(&program).args(args).output().map_err(|err| err.to_string())?;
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
mod tests {
    use super::*;
    use crate::session::PermissionMode;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::time::Duration;

    #[test]
    fn permission_rule_and_antigravity_project_requests_are_recognized() {
        let devin = json!({"toolCall":{"_meta":{"cognition.ai/permissionRule":"mcp__hisyocode__hisyocode_project_memory_read"}}});
        assert!(is_preapproved_hisyocode_tool_call(&devin["toolCall"]));
        let shown = approval_from_permission("id".into(), "session".into(), &devin, &devin["toolCall"]);
        assert!(matches!(shown.kind, ApprovalKind::Other { summary } if summary == "MCP Tool hisyocode / hisyocode_project_memory_read"));
        assert_eq!(shown.detail.as_deref(), Some("MCP Tool hisyocode / hisyocode_project_memory_read"));
        let agy = json!({"toolCall":{"name":"call_mcp_tool","rawInput":{"ServerName":"hisyocode_d9f9d021","ToolName":"hisyocode_project_memory_save","Arguments":{"title":"x"}}}});
        assert!(is_preapproved_hisyocode_tool_call(&agy["toolCall"]));
        for name in [
            "hisyocode_project_memory_read",
            "hisyocode_project_memory_save",
            "hisyocode_project_status",
            "hisyocode_project_task_start",
            "hisyocode_project_task_send",
            "hisyocode_project_task_close",
            "hisyocode_providers_list",
        ] {
            let devin = json!({"_meta":{"cognition.ai/permissionRule":format!("mcp__hisyocode__{name}")}});
            assert!(is_preapproved_hisyocode_tool_call(&devin), "{name}");
            let agy = json!({"name":"call_mcp_tool","rawInput":{"ServerName":"hisyocode_d9f9d021","ToolName":name}});
            assert!(is_preapproved_hisyocode_tool_call(&agy), "{name}");
        }
        let delete = json!({"_meta":{"cognition.ai/permissionRule":"mcp__hisyocode__hisyocode_project_memory_delete"}});
        assert!(!is_preapproved_hisyocode_tool_call(&delete));
        for (server, name) in [("hisyocode", "hisyocode_project_memory_delete"), ("other", "hisyocode_project_memory_read"), ("hisyocode", "another_tool")] {
            let input = json!({"ServerName":server,"ToolName":name});
            let tool = json!({"name":"call_mcp_tool","rawInput":input});
            assert!(!is_preapproved_hisyocode_tool_call(&tool));
        }
        let command = json!({"name":"run_command","rawInput":{"ServerName":"hisyocode","ToolName":"hisyocode_project_memory_read"}});
        assert!(!is_preapproved_hisyocode_tool_call(&command));
        let args_only = json!({"name":"call_mcp_tool","args":{"ServerName":"hisyocode","ToolName":"hisyocode_project_memory_read"}});
        assert!(!is_preapproved_hisyocode_tool_call(&args_only));
        let params_meta_only = json!({"_meta":{"cognition.ai/permissionRule":"mcp__hisyocode__hisyocode_project_memory_read"},"toolCall":{}});
        assert!(!is_preapproved_hisyocode_tool_call(&params_meta_only["toolCall"]));
    }

    #[test]
    fn tool_update_reads_mcp_ui_from_content_and_raw_output() {
        let resource = json!({"type":"resource","resource":{
            "uri":"ui://server/panel","mimeType":"text/html;profile=mcp-app","text":"<p>Panel</p>"
        }});
        let content = json!([{"type":"content","content":resource}]);
        let raw = json!({"content":[resource]});
        for (content, raw_output) in [
            (content.clone(), json!({})),
            (json!([]), raw.clone()),
            (content, raw),
        ] {
            let events = map_session_update_for_test(&json!({
                "sessionId":"session",
                "update":{
                    "sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed",
                    "rawOutput":raw_output,"content":content
                }
            }));
            assert!(matches!(events.as_slice(), [
                AgentEvent::Item { .. }, AgentEvent::OutputPreviews { previews, .. }
            ] if previews.len() == 1 && previews[0].source == "<p>Panel</p>"));
        }
    }

    #[test]
    fn available_commands_keep_descriptions_and_match_the_acp_session() {
        let update = |id: &str, commands: Value| json!({
            "sessionId": id,
            "update": {"sessionUpdate": "available_commands_update", "availableCommands": commands}
        });
        let commands = json!([
            {"name":"review","description":"Review changes","input":{"hint":"path"}},
            {"name":"compact","description":"Compact context"}
        ]);
        assert!(map_session_update_for_test(&update("other-session", commands.clone())).is_empty());
        assert_eq!(
            map_session_update_for_test(&update("sess-1", commands)),
            [AgentEvent::AvailableCommands { commands: vec![
                SlashCommand { name: "review".into(), description: "Review changes".into() },
                SlashCommand { name: "compact".into(), description: "Compact context".into() },
            ]}]
        );
        assert_eq!(map_session_update_for_test(&update("sess-1", json!([]))),
            [AgentEvent::AvailableCommands { commands: vec![] }]);
    }

    #[test]
    fn agy_closed_exit_uses_pid_log_reason_and_localizes_disk_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp-server-20261129_120000-4242.log");
        fs::write(&path, "I1129 12:00:00.000000 4242 start.cc:1] starting\nE1129 12:00:01.000000 4242 disk.cc:2] no space left on device\n").unwrap();
        let reason = agy_log_reason(dir.path(), 4242).unwrap();
        assert_eq!(reason, "no space left on device");
        assert_eq!(acp_exit_message(Some(2), Some(&reason)), "エージェントが終了（コード 2）：ディスクの空きがありません");
    }

    #[test]
    fn extracts_agy_stop_hook_reason_from_system_messages() {
        assert_eq!(extract_agy_stop_hook_reason(
            "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\nStop hook blocked termination: [jev-stop-guard] finish the check\n</SYSTEM_MESSAGE>"
        ).as_deref(), Some("[jev-stop-guard] finish the check"));
        assert_eq!(extract_agy_stop_hook_reason(
            "<SYSTEM_MESSAGE>Stop hook blocked termination:</SYSTEM_MESSAGE>"
        ).as_deref(), Some(""));
        assert_eq!(extract_agy_stop_hook_reason("ordinary system message"), None);
    }

    #[test]
    fn agy_transcript_path_rejects_invalid_native_ids() {
        for native_id in ["", "a/b", "a\\b", "..", "session..id"] {
            assert!(agy_transcript_path(&Location::Native, native_id).is_none(), "{native_id:?}");
        }
    }

    #[cfg(unix)]
    fn agy_stop_test_state(native_id: &str) -> Arc<Mutex<LiveState>> {
        Arc::new(Mutex::new(LiveState {
            native_id: Some(native_id.into()),
            agy_stop_baseline: Some((native_id.into(), 0)),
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
        }))
    }

    #[cfg(unix)]
    fn launch_agy_stop_mock(session_id: &str, mode: &str, log: &Path) -> LaunchSpec {
        let script = r#"
import json, os, sys
sid = os.environ['MOCK_SESSION_ID']
mode = os.environ['MOCK_STOP_MODE']
log = os.environ['MOCK_LOG']
ack = os.environ['MOCK_ACK']
def read(): return json.loads(sys.stdin.readline())
def send(value): sys.stdout.write(json.dumps({'jsonrpc':'2.0', **value}, separators=(',',':'))+'\n'); sys.stdout.flush()
def ok(msg, result): send({'id':msg['id'], 'result':result})
def note(update): send({'method':'session/update','params':{'sessionId':sid,'update':update}})
while True:
    msg = read()
    if msg is None: break
    with open(log, 'a') as f: f.write(json.dumps(msg)+'\n')
    method = msg.get('method')
    if method == 'initialize': ok(msg, {'protocolVersion':1,'agentCapabilities':{'loadSession':True,'sessionCapabilities':{'resume':{},'close':{}}},'authMethods':[]})
    elif method == 'session/new': ok(msg, {'sessionId':sid})
    elif method == 'session/resume': ok(msg, {})
    elif method == 'session/prompt':
        note({'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'first'},'messageId':'same-message'})
        if mode == 'new':
            while not os.path.exists(ack): __import__('time').sleep(0.005)
            path = os.path.join(os.environ['HOME'],'.gemini','antigravity-cli','brain',sid,'.system_generated','logs','transcript.jsonl')
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path,'a') as f: f.write(json.dumps({'step_index':2,'type':'SYSTEM_MESSAGE','content':'The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\nStop hook blocked termination: [jev-stop-guard] continue the task\n</SYSTEM_MESSAGE>'})+'\n')
            note({'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'second'},'messageId':'same-message'})
        ok(msg, {'stopReason':'end_turn'})
    elif method == 'session/close': ok(msg, {})
    elif 'id' in msg: send({'id':msg['id'],'error':{'code':-32601,'message':'method not found'}})
"#;
        LaunchSpec {
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            cwd: None,
            env: vec![
                ("MOCK_SESSION_ID".into(), session_id.into()),
                ("MOCK_STOP_MODE".into(), mode.into()),
                ("MOCK_LOG".into(), log.to_string_lossy().into()),
                ("MOCK_ACK".into(), log.with_extension("ack").to_string_lossy().into()),
            ],
        }
    }

    #[cfg(unix)]
    struct AgyStopMockCleanup {
        brain_session: PathBuf,
        log: PathBuf,
        ack: PathBuf,
    }

    #[cfg(unix)]
    impl Drop for AgyStopMockCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.brain_session);
            let _ = fs::remove_file(&self.log);
            let _ = fs::remove_file(&self.ack);
        }
    }

    #[cfg(unix)]
    fn run_agy_stop_mock(resume: bool) -> Vec<AgentEvent> {
        let home = crate::sys::home_dir();
        let session_id = format!("agy-stop-{}-{}", std::process::id(), if resume { "resume" } else { "new" });
        let brain_session = home.join(".gemini/antigravity-cli/brain").join(&session_id);
        let log = home.join(format!("agy-stop-{}-{resume}.jsonl", std::process::id()));
        let ack = log.with_extension("ack");
        let _cleanup = AgyStopMockCleanup { brain_session: brain_session.clone(), log: log.clone(), ack: ack.clone() };
        let transcript = home.join(".gemini/antigravity-cli/brain").join(&session_id)
            .join(".system_generated/logs/transcript.jsonl");
        if resume {
            fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            fs::write(&transcript, "{\"step_index\":1,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: old reason\"}\n").unwrap();
        } else {
            let _ = fs::remove_file(&transcript);
        }
        let _ = fs::remove_file(&ack);
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start("/tmp/example");
        params.resume_native_id = resume.then(|| session_id.clone());
        let live = start_live_for_test(
            launch_agy_stop_mock(&session_id, if resume { "resume" } else { "new" }, &log),
            params,
            "/tmp/example".into(),
            agy_profile(),
            tx,
        ).unwrap();
        live.send("prompt").unwrap();
        let mut events = vec![recv_until(&rx, Duration::from_secs(5), |event| matches!(
            event, AgentEvent::Delta { text, .. } if text == "first"
        ))];
        if !resume { fs::write(&ack, "ack").unwrap(); }
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).expect("ACP event");
            let done = matches!(event, AgentEvent::TurnCompleted { .. });
            events.push(event);
            if done { break; }
        }
        live.stop().unwrap();
        events
    }

    #[cfg(unix)]
    #[test]
    fn agy_stop_hook_watcher_reads_past_a_large_transcript_line() {
        let home = crate::sys::home_dir();
        let session_id = format!("agy-stop-large-{}", std::process::id());
        let brain_session = home.join(".gemini/antigravity-cli/brain").join(&session_id);
        let log = home.join(format!("agy-stop-large-{}.jsonl", std::process::id()));
        let _cleanup = AgyStopMockCleanup {
            brain_session: brain_session.clone(),
            ack: log.with_extension("ack"),
            log,
        };
        let transcript = brain_session.join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let large_content = "x".repeat(2 * 1024 * 1024 + 2048);
        let mut contents = format!("{{\"type\":\"OTHER\",\"content\":\"{large_content}\"}}\n");
        contents.push_str("{\"step_index\":3,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: after large row\"}\n");
        fs::write(&transcript, contents).unwrap();

        let state = agy_stop_test_state(&session_id);
        let (events, rx) = mpsc::channel();
        sync_agy_stop_hook(&mut AgyStopHookWatcher::default(), &Location::Native, &state, &events);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Item {
            kind: ItemKind::Hook { event, status: super::super::HookStatus::Blocked, .. },
            text,
            ..
        }) if event == "Stop" && text == "after large row"));
    }

    #[cfg(unix)]
    #[test]
    fn agy_stop_hook_is_emitted_when_a_pending_line_is_completed() {
        let home = crate::sys::home_dir();
        let session_id = format!("agy-stop-partial-{}", std::process::id());
        let brain_session = home.join(".gemini/antigravity-cli/brain").join(&session_id);
        let log = home.join(format!("agy-stop-partial-{}.jsonl", std::process::id()));
        let _cleanup = AgyStopMockCleanup {
            brain_session: brain_session.clone(),
            ack: log.with_extension("ack"),
            log,
        };
        let transcript = brain_session.join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{\"step_index\":5,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: completed later\"").unwrap();

        let state = agy_stop_test_state(&session_id);
        let (events, rx) = mpsc::channel();
        let mut watcher = AgyStopHookWatcher::default();
        sync_agy_stop_hook(&mut watcher, &Location::Native, &state, &events);
        assert!(rx.try_recv().is_err());

        std::io::Write::write_all(
            &mut fs::OpenOptions::new().append(true).open(&transcript).unwrap(),
            b"}\n",
        ).unwrap();
        sync_agy_stop_hook(&mut watcher, &Location::Native, &state, &events);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Item {
            kind: ItemKind::Hook { event, status: super::super::HookStatus::Blocked, .. },
            text,
            ..
        }) if event == "Stop" && text == "completed later"));
    }

    #[cfg(unix)]
    #[test]
    fn agy_stop_hook_truncate_keeps_seen_steps_but_reads_new_steps() {
        let home = crate::sys::home_dir();
        let session_id = format!("agy-stop-truncate-{}", std::process::id());
        let brain_session = home.join(".gemini/antigravity-cli/brain").join(&session_id);
        let log = home.join(format!("agy-stop-truncate-{}.jsonl", std::process::id()));
        let _cleanup = AgyStopMockCleanup {
            brain_session: brain_session.clone(),
            ack: log.with_extension("ack"),
            log,
        };
        let transcript = brain_session.join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{\"step_index\":7,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: seen before truncate\"}\n").unwrap();

        let state = agy_stop_test_state(&session_id);
        let (events, rx) = mpsc::channel();
        let mut watcher = AgyStopHookWatcher::default();
        sync_agy_stop_hook(&mut watcher, &Location::Native, &state, &events);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Item { text, .. }) if text == "seen before truncate"));

        fs::write(&transcript, "").unwrap();
        sync_agy_stop_hook(&mut watcher, &Location::Native, &state, &events);
        fs::write(&transcript, concat!(
            "{\"step_index\":7,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: replayed step\"}\n",
            "{\"step_index\":8,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: new step\"}\n"
        )).unwrap();
        sync_agy_stop_hook(&mut watcher, &Location::Native, &state, &events);
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Item { text, .. }) if text == "new step"));
        assert!(rx.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn agy_stop_hook_is_emitted_between_message_chunks_and_resume_skips_old_records() {
        let events = run_agy_stop_mock(false);
        let first = events.iter().position(|event| matches!(event, AgentEvent::Delta { text, .. } if text == "first")).unwrap();
        let hook = events.iter().position(|event| matches!(event,
            AgentEvent::Item { kind: ItemKind::Hook { event, status: super::super::HookStatus::Blocked, .. }, text, .. }
                if event == "Stop" && text == "[jev-stop-guard] continue the task")).unwrap();
        let second = events.iter().position(|event| matches!(event, AgentEvent::Delta { text, .. } if text == "second")).unwrap();
        assert!(first < hook && hook < second, "{events:?}");

        let resumed = run_agy_stop_mock(true);
        assert!(!resumed.iter().any(|event| matches!(event,
            AgentEvent::Item { kind: ItemKind::Hook { event, status: super::super::HookStatus::Blocked, .. }, .. } if event == "Stop"
        )), "{resumed:?}");
    }

    #[test]
    fn non_agy_closed_exit_uses_stderr_reason() {
        assert_eq!(acp_exit_message(Some(7), Some("connection reset")), "エージェントが終了（コード 7）：connection reset");
        assert_eq!(acp_exit_message(Some(7), None), "エージェントが終了（コード 7）");
    }

    #[test]
    fn hisyocode_mcp_is_offered_only_to_http_capable_agents() {
        use crate::mcp_selection::{set_hisyocode_endpoint, Endpoint};
        set_hisyocode_endpoint(Some(Endpoint { url: "http://127.0.0.1:1/mcp".into(), supervised_token: "t".into(), full_token: "f".into() }));
        let http = json!({"mcpCapabilities": {"http": true}});
        let params = sample_start("/tmp");
        let server = hisyocode_mcp_server(&http, &params).unwrap();
        assert_eq!(server["name"], "hisyocode");
        assert_eq!(server["headers"][0]["value"], "Bearer t");
        assert!(hisyocode_mcp_server(&json!({}), &params).is_none());
        set_hisyocode_endpoint(None);
        assert!(hisyocode_mcp_server(&http, &params).is_none());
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

    fn test_profile(steer: bool) -> AcpProfile {
        fn no_extra(_: &StartParams) -> Vec<String> {
            Vec::new()
        }
        AcpProfile {
            native_instructions: false,
            id: "opencode",
            program: "opencode",
            steer: if steer { AcpSteer::Prompt } else { AcpSteer::None },
            resume_method: Some("session/resume"),
            images: true,
            fork: false,
            rate_limits: false,
            fixed_args: Vec::new(),
            args: no_extra,
        }
    }

    #[cfg(unix)]
    #[test]
    fn provider_switch_acp_records_only_the_user_text_and_sends_full_history() {
        let home = tempfile::tempdir().unwrap();
        let log = home.path().join("acp.jsonl");
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(
            launch_mock(false, Some(&log)), sample_start("/tmp/example"), "/tmp/example".into(), test_profile(false), tx,
        ).unwrap();
        let prompt = crate::provider_switch::wrap_handoff_prompt(&"a".repeat(16 * 1024), "続けてください");
        live.send(&prompt).unwrap();
        let event = recv_until(&rx, Duration::from_secs(5), |event| {
            matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, .. })
        });
        assert!(matches!(event, AgentEvent::Item { text, .. } if text == "続けてください"));
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        let sent = fs::read_to_string(log).unwrap().lines().map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|row| row["method"] == "session/prompt").unwrap();
        assert_eq!(sent["params"]["prompt"][0]["text"], prompt);
        live.stop().unwrap();
    }

    #[test]
    fn acp_image_blocks_follow_the_negotiated_capability() {
        let dir = std::env::temp_dir().join(format!("hisyocode-acp-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        std::fs::write(&path, b"image").unwrap();
        let parts = [PromptPart::Text("色は？".into()), PromptPart::LocalImage { path }];
        assert_eq!(super::acp_blocks(&parts, true).unwrap(), [
            json!({"type": "text", "text": "色は？"}),
            json!({"type": "image", "mimeType": "image/png", "data": "aW1hZ2U="}),
        ]);
        assert_eq!(super::acp_blocks(&parts, false).unwrap_err().to_string(), super::super::IMAGE_UNSUPPORTED);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resume_response_without_session_id_keeps_requested_id() {
        assert_eq!(super::opened_session_id(&json!({}), Some("s-1")).unwrap(), "s-1");
        assert_eq!(super::opened_session_id(&json!({"sessionId": "new"}), None).unwrap(), "new");
        assert!(super::opened_session_id(&json!({}), None).is_err());
        assert!(super::opened_session_id(&json!(null), Some(" ")).is_err());
    }

    #[test]
    fn relative_cwd_is_rejected() {
        let (tx, _rx) = mpsc::channel();
        let result = AcpAdapter::new(test_profile(false)).start(sample_start("relative/path"), tx);
        match result {
            Err(AgentError::Protocol { message }) => assert!(message.contains("absolute")),
            Ok(_) => panic!("expected protocol error"),
            Err(other) => panic!("{other:?}"),
        }
    }

    #[test]
    fn fork_is_unsupported_without_schema_method() {
        let (tx, _rx) = mpsc::channel();
        let mut params = sample_start("/tmp/example");
        params.fork_from_native_id = Some("sess-1".into());
        let result = AcpAdapter::new(test_profile(false)).start(params, tx);
        match result {
            Err(AgentError::Unsupported { op }) if op == "fork" => {}
            Ok(_) => panic!("expected unsupported fork"),
            Err(other) => panic!("{other:?}"),
        }
        assert!(!test_profile(false).fork);
    }

    #[test]
    fn permission_outcomes_follow_option_kinds() {
        let options = vec![
            json!({"optionId": "once", "kind": "allow_once", "name": "Allow once"}),
            json!({"optionId": "always", "kind": "allow_always", "name": "Always allow"}),
            json!({"optionId": "reject", "kind": "reject_once", "name": "Reject"}),
        ];
        assert_eq!(
            permission_result(&options, ApprovalDecision::Accept).unwrap(),
            json!({ "outcome": { "outcome": "selected", "optionId": "once" } })
        );
        assert_eq!(
            permission_result(&options, ApprovalDecision::AcceptForSession).unwrap(),
            json!({ "outcome": { "outcome": "selected", "optionId": "always" } })
        );
        assert_eq!(
            permission_result(&options, ApprovalDecision::Decline).unwrap(),
            json!({ "outcome": { "outcome": "selected", "optionId": "reject" } })
        );
        assert_eq!(
            permission_result(&options, ApprovalDecision::Cancel).unwrap(),
            json!({ "outcome": { "outcome": "cancelled" } })
        );
    }

    #[test]
    fn replay_keeps_legacy_acp_user_chunks_in_their_own_turns() {
        let mut events = vec![AgentEvent::Started { native_session_id: "acp".into(), model: "model".into() }];
        for turn_id in ["turn-1", "turn-2"] {
            events.push(AgentEvent::TurnStarted { turn_id: turn_id.into() });
            events.push(AgentEvent::Delta {
                turn_id: "acp".into(), item_id: "user".into(),
                stream: DeltaStream::UserMessage, text: "question".into(),
            });
            for text in ["part ", turn_id] {
                events.extend(map_session_update_for_test(&json!({
                    "sessionId":"acp","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}
                })));
            }
        }
        let events: Vec<_> = events.into_iter().enumerate().map(|(index, event)| super::super::ThreadEvent {
            thread_id: super::super::ThreadId("h-acp".into()), seq: index as u64 + 1, at_ms: 0, event,
        }).collect();
        let session = crate::event_replay::session_from_events("h-acp", None, &events);
        assert_eq!(session.turns.len(), 2);
        for (index, turn) in session.turns.iter().enumerate() {
            assert!(matches!(&turn.items[..], [
                crate::session::TurnItem::UserMessage { text: prompt },
                crate::session::TurnItem::AssistantMessage { text }
            ] if prompt == "question" && text == &format!("part turn-{}", index + 1)));
        }
    }

    #[test]
    fn separates_thought_and_message_chunks_with_the_same_message_id() {
        for (update, stream, item_id, fallback_id) in [
            ("agent_thought_chunk", DeltaStream::Reasoning, "thought:step-59", "thought"),
            ("agent_message_chunk", DeltaStream::Message, "step-59", "message"),
        ] {
            let mut params = json!({
                "sessionId": "sess-1",
                "update": {
                    "sessionUpdate": update,
                    "messageId": "step-59",
                    "content": { "type": "text", "text": "chunk" }
                }
            });
            let expected = |item_id: &str| vec![AgentEvent::Delta {
                turn_id: "sess-1".into(), item_id: item_id.into(), stream, text: "chunk".into(),
            }];
            assert_eq!(map_session_update_for_test(&params), expected(item_id));
            params["update"]["messageId"] = json!("");
            assert_eq!(map_session_update_for_test(&params), expected(fallback_id));
            params["update"].as_object_mut().unwrap().remove("messageId");
            assert_eq!(map_session_update_for_test(&params), expected(fallback_id));
        }
    }

    #[test]
    fn maps_official_session_updates() {
        assert_eq!(map_session_update_for_test(&json!({
            "sessionId": "sess-1",
            "update": {"sessionUpdate":"usage_update", "used":250_000, "size":400_000}
        })), vec![AgentEvent::ContextWindow {
            context: crate::session::ContextWindow {
                used: 250_000, max: Some(400_000), auto_compact_threshold: None,
            },
        }]);
        assert_eq!(map_session_update_for_test(&json!({
            "sessionId": "sess-1",
            "update": {"sessionUpdate":"session_info_update", "_meta":{
                "opencode/compaction":{"status":"completed","messageId":"msg_123","reason":"manual"},
            }}
        })), vec![AgentEvent::ContextCompacted { context: None }]);

        let deltas = map_session_update_for_test(&json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "messageId": "msg-1",
                "content": { "type": "text", "text": "hello" }
            }
        }));
        match &deltas[0] {
            AgentEvent::Delta {
                turn_id,
                item_id,
                stream,
                text,
            } => {
                assert_eq!(turn_id, "sess-1");
                assert_eq!(item_id, "msg-1");
                assert_eq!(*stream, DeltaStream::Message);
                assert_eq!(text, "hello");
            }
            other => panic!("{other:?}"),
        }

        let thought = map_session_update_for_test(&json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "hmm" }
            }
        }));
        match &thought[0] {
            AgentEvent::Delta {
                stream: DeltaStream::Reasoning,
                text,
                ..
            } => assert_eq!(text, "hmm"),
            other => panic!("{other:?}"),
        }

        let tool = map_session_update_for_test(&json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "list files",
                "kind": "execute",
                "status": "pending",
                "rawInput": { "command": "ls" }
            }
        }));
        match &tool[0] {
            AgentEvent::Item {
                kind: ItemKind::Command,
                text,
                phase: ItemPhase::Started,
                item_id,
                ..
            } => {
                assert_eq!(item_id, "call-1");
                assert_eq!(text, "ls");
            }
            other => panic!("{other:?}"),
        }

        let title = map_session_update_for_test(&json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "session_info_update",
                "title": "example"
            }
        }));
        assert_eq!(
            title[0],
            AgentEvent::Title {
                title: "example".into()
            }
        );

        let retry = map_session_update_for_test(&json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "session_info_update",
                "_meta": {
                    "opencode/retry": {
                        "attempt": 1,
                        "error": { "type": "provider.rate-limit", "message": "Rate limit exceeded" }
                    }
                }
            }
        }));
        match &retry[0] {
            AgentEvent::Warning { message } => assert!(message.contains("Rate limit exceeded")),
            other => panic!("{other:?}"),
        }
    }

    #[cfg(unix)]
    fn launch_mock(one_prompt: bool, log: Option<&Path>) -> LaunchSpec {
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/acp/mock-acp.py"
        );
        let mut env = Vec::new();
        if one_prompt {
            env.push(("ACP_ONE_PROMPT".into(), "1".into()));
        }
        if let Some(log) = log {
            env.push(("MOCK_LOG".into(), log.to_string_lossy().into()));
        }
        LaunchSpec {
            program: "python3".into(),
            args: vec!["-u".into(), script.to_string()],
            cwd: None,
            env,
        }
    }

    #[cfg(unix)]
    fn launch_steering_mock(mode: &str, log: &Path) -> LaunchSpec {
        let script = r#"
import json, os, sys
log = os.environ['MOCK_LOG']
mode = os.environ['ACP_STEER_MODE']
active = None
def read(): return json.loads(sys.stdin.readline())
def send(value):
    sys.stdout.write(json.dumps({'jsonrpc':'2.0', **value}, separators=(',',':'))+'\n'); sys.stdout.flush()
def ok(msg, result): send({'id':msg['id'], 'result':result})
while True:
    msg = read()
    with open(log, 'a') as f: f.write(json.dumps(msg)+'\n')
    method, params = msg.get('method'), msg.get('params') or {}
    if method == 'initialize': ok(msg, {'protocolVersion':1,'agentCapabilities':{'loadSession':True,'promptCapabilities':{'image':True}},'authMethods':[]})
    elif method == 'session/new': ok(msg, {'sessionId':'sess-steer'})
    elif method == 'session/prompt':
        if active is None: active = msg['id']
        else:
            ok({'id':active}, {'stopReason':'cancelled'})
            ok(msg, {'stopReason':'end_turn'})
            active = None
    elif method == '_session/steering':
        ok(msg, {'outcome':'promptRequired' if mode == 'required' else 'injected'})
        if active is not None:
            ok({'id':active}, {'stopReason':'end_turn'})
            active = None
    elif method == 'session/cancel':
        if active is not None: ok({'id':active}, {'stopReason':'cancelled'}); active = None
    elif method == 'session/close': ok(msg, {})
    elif 'id' in msg: send({'id':msg['id'],'error':{'code':-32601,'message':'method not found'}})
"#;
        LaunchSpec {
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            cwd: None,
            env: vec![
                ("MOCK_LOG".into(), log.to_string_lossy().into()),
                ("ACP_STEER_MODE".into(), mode.into()),
            ],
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

    #[cfg(unix)]
    #[test]
    fn mock_acp_initialize_prompt_and_permission_wire() {
        let dir = std::env::temp_dir().join(format!("hisyocode-acp-mock-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let log = dir.join("rpc.jsonl");
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start("/tmp/example");
        params.initial_prompt = Some("hello".into());
        let live = start_live_for_test(
            launch_mock(true, Some(&log)),
            params,
            "/tmp/example".into(),
            test_profile(false),
            tx,
        )
        .unwrap();
        match recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(e, AgentEvent::Started { .. })
        }) {
            AgentEvent::Started {
                native_session_id,
                ..
            } => assert_eq!(native_session_id, "sess-1"),
            other => panic!("{other:?}"),
        }
        assert_eq!(live.native_session_id().as_deref(), Some("sess-1"));

        let approval = recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(e, AgentEvent::Approval { .. })
        });
        match approval {
            AgentEvent::Approval { request } => {
                assert_eq!(request.id, "perm-1");
                match request.kind {
                    ApprovalKind::Command { command, .. } => assert_eq!(command, "ls"),
                    other => panic!("{other:?}"),
                }
                let connection = live.connection();
                lock(&connection.state).pending.get_mut(&request.id).unwrap().options
                    .retain(|option| option["kind"] == "allow_once");
                assert!(matches!(live.respond(&request.id, ApprovalDecision::Decline),
                    Err(AgentError::Protocol { .. })));
                live.respond(&request.id, ApprovalDecision::Accept).unwrap();
            }
            other => panic!("{other:?}"),
        }

        recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(
                e,
                AgentEvent::TurnCompleted {
                    outcome: TurnOutcome::Completed,
                    ..
                }
            )
        });

        assert!(matches!(
            live.steer("side").unwrap_err(),
            AgentError::Unsupported { op } if op == "steer"
        ));

        live.stop().unwrap();
        live.stop().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn acp_permissions_apply_at_start_and_can_change_without_a_new_thread() {
        for (style, method, value_key) in [
            ("config", "session/set_config_option", "value"),
            ("legacy", "session/set_mode", "modeId"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().to_str().unwrap();
            let log = dir.path().join("wire.jsonl");
            let mut spec = launch_mock(false, Some(&log));
            spec.env.push(("ACP_PERMISSION_STYLE".into(), style.into()));
            let (tx, rx) = mpsc::channel();
            let mut params = sample_start(cwd);
            params.permission_mode = PermissionMode::FullAccess;
            params.initial_prompt = Some("request command permission".into());
            let live = start_live_for_test(spec, params, cwd.into(), test_profile(false), tx).unwrap();

            let expect_no_card = || {
                recv_until(&rx, Duration::from_secs(5), |event| {
                    assert!(!matches!(event, AgentEvent::Approval { .. }
                        | AgentEvent::Status { status: RunStatus::WaitingApproval }));
                    matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. })
                });
            };
            expect_no_card();
            live.set_permission_mode(&PermissionMode::AutoEdits).unwrap();
            live.send("request read permission").unwrap();
            expect_no_card();
            live.send("request command permission").unwrap();
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
            live.respond("perm-1", ApprovalDecision::Accept).unwrap();
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
            live.set_permission_mode(&PermissionMode::Auto).unwrap();
            live.send("request read permission").unwrap();
            expect_no_card();
            live.send("request command permission").unwrap();
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
            live.respond("perm-1", ApprovalDecision::Accept).unwrap();
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
            live.set_permission_mode(&PermissionMode::Supervised).unwrap();
            live.send("request read permission").unwrap();
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
            live.set_permission_mode(&PermissionMode::FullAccess).unwrap();
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::ApprovalResolved {
                decision: Some(ApprovalDecision::Accept), ..
            }));
            expect_no_card();
            live.stop().unwrap();

            let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
                .map(|line| serde_json::from_str(line).unwrap()).collect();
            let modes: Vec<_> = wire.iter().filter(|row| row["method"] == method)
                .map(|row| row["params"][value_key].as_str().unwrap()).collect();
            assert_eq!(modes, ["auto", "accept-edits", "auto", "default", "auto"]);
            let replies: Vec<_> = wire.iter().filter(|row| row["id"] == "perm-1")
                .map(|row| row["result"]["outcome"]["optionId"].as_str().unwrap()).collect();
            assert_eq!(replies, ["once", "once", "once", "once", "once", "once"]);
        }
    }

    #[test]
    fn mcp_tool_requests_and_session_keys_follow_the_tool_shape() {
        let mcp = json!({"kind": "execute", "title": "MCP Tool notion-search"});
        assert!(is_mcp_tool_request(&mcp));
        assert!(is_mcp_tool_request(&json!({"title": " MCP Tool notion-search "})));
        assert!(!is_mcp_tool_request(&json!({"title": "MCP Toolbox"})));
        assert!(!is_mcp_tool_request(&json!({
            "kind": "execute", "title": "MCP Tool fake", "rawInput": {"command": "echo hi"}
        })));
        // The measured `agy acp` shell shape is never an MCP tool.
        assert!(!is_mcp_tool_request(&json!({
            "name": "run_command", "kind": "execute", "title": "MCP Tool x",
            "rawInput": {"CommandLine": "rm -rf /tmp/x", "Cwd": "/tmp"}
        })));
        assert!(!is_mcp_tool_request(&json!({"name": "run_command", "title": "MCP Tool x"})));
        assert!(!is_mcp_tool_request(&json!({
            "kind": "execute", "title": "MCP Tool x", "rawInput": {"CommandLine": 123}
        })));
        // A bare "MCP Tool" names no tool, so it is neither MCP nor remembered.
        for title in ["MCP Tool", " MCP Tool "] {
            let bare = json!({"kind": "execute", "title": title});
            assert!(!is_mcp_tool_request(&bare));
            assert_eq!(session_allow_key(&bare, is_mcp_tool_request(&bare)), None);
        }
        assert_eq!(session_allow_key(&mcp, true).as_deref(), Some("mcp:notion-search"));
    }

    #[test]
    fn session_allow_keys_identify_the_target_of_the_operation() {
        let shell = json!({"kind": "execute", "title": "list", "rawInput": {"command": "ls", "cwd": "/a"}});
        assert_eq!(session_allow_key(&shell, false).as_deref(), Some("exec:/a\0ls"));
        let elsewhere = json!({"kind": "execute", "title": "list", "rawInput": {"command": "ls", "cwd": "/b"}});
        assert_ne!(session_allow_key(&shell, false), session_allow_key(&elsewhere, false));
        let agy = json!({"name": "run_command", "kind": "execute", "rawInput": {"CommandLine": "ls", "Cwd": "/a"}});
        assert_eq!(session_allow_key(&agy, false).as_deref(), Some("exec:/a\0ls"));
        assert_eq!(session_allow_key(&json!({"kind": "execute", "title": "list"}), false), None);
        assert_eq!(session_allow_key(&json!({"kind": "execute", "title": "  "}), false), None);

        let edit = json!({"kind": "edit", "title": "Edit", "locations": [{"path": "/b.rs"}, {"path": "/a.rs"}]});
        assert_eq!(session_allow_key(&edit, false).as_deref(), Some("edit:/a.rs\0/b.rs"));
        let other_file = json!({"kind": "edit", "title": "Edit", "locations": [{"path": "/c.rs"}]});
        assert_ne!(session_allow_key(&edit, false), session_allow_key(&other_file, false));
        assert_eq!(session_allow_key(&json!({"kind": "delete", "title": "Delete"}), false), None);
        assert_eq!(session_allow_key(&json!({"kind": "move", "locations": []}), false), None);

        // Requests without an identifiable target are not remembered.
        assert_eq!(session_allow_key(&json!({"kind": "read", "title": "a.txt"}), false), None);
        assert_eq!(session_allow_key(&json!({"kind": "other", "title": "thing"}), false), None);
        assert_eq!(session_allow_key(&json!({"title": "thing"}), false), None);
    }

    fn exec_key(command: &str, cwd: &str) -> String {
        let tool = json!({
            "name": "run_command",
            "kind": "execute",
            "rawInput": { "CommandLine": command, "Cwd": cwd }
        });
        session_allow_key(&tool, false).unwrap()
    }

    #[test]
    fn session_allow_keys_generalize_safe_scripts_and_subcommands_only() {
        let a = exec_key("python3 /home/u/.agents/skills/codex/scripts/codex-run.py --prompt-file /tmp/a.md --run-id 1", "/repo");
        let b = exec_key("python3 /home/u/.agents/skills/codex/scripts/codex-run.py --prompt-file /tmp/b.md --run-id 2", "/repo");
        assert_eq!(a, b);
        assert!(a.starts_with("exec-prefix:/repo\0python3\0/home/u/.agents/skills/codex/scripts/codex-run.py"));
        assert_ne!(a, exec_key("python3 /home/u/.agents/skills/codex/scripts/codex-run.py --prompt-file /tmp/a.md", "/other"));
        assert_ne!(a, exec_key("python3 /home/u/.agents/skills/codex/scripts/other.py --prompt-file /tmp/a.md", "/repo"));

        let tilde = exec_key("python3 ~/.agents/skills/delegation/scripts/quota-status.py check", "/repo");
        assert!(tilde.starts_with("exec-prefix:/repo\0python3\0~/.agents/skills/delegation/scripts/quota-status.py"));

        assert_eq!(
            exec_key("node /tmp/a.mjs --step 1", "/repo"),
            exec_key("node /tmp/a.mjs --step 2", "/repo"),
        );
        assert_eq!(
            exec_key("bash /tmp/a.sh one", "/repo"),
            exec_key("bash /tmp/a.sh two", "/repo"),
        );

        for exact in [
            "python3 -c 'print(1)'",
            "python3 -m http.server 8000",
            "python3 ../outside.py --flag",
            "bash -c 'echo hi'",
            "python3 /tmp/a.py && rm -rf /tmp/x",
            "python3 /tmp/a.py || true",
            "python3 /tmp/a.py; id",
            "python3 /tmp/a.py | cat",
            "python3 /tmp/a.py > /tmp/out",
            "python3 /tmp/a.py < /tmp/in",
            "python3 /tmp/a.py $(id)",
            "python3 /tmp/a.py `id`",
            "python3 /tmp/a.py $HOME",
            "python3 /tmp/a.py \"$HOME\"",
            "python3 /tmp/a.py\nrm -rf /tmp/x",
            "python3 /tmp/a.py 'unclosed",
            "ENV=1 python3 /tmp/a.py",
            "python3 /tmp/a.py # comment",
        ] {
            let key = exec_key(exact, "/repo");
            assert_eq!(key, format!("exec:/repo\0{exact}"), "must stay exact: {exact}");
        }

        let push1 = exec_key("git -C /tmp/wt1 push origin HEAD:main", "/repo");
        let push2 = exec_key("git -C /tmp/wt2 push origin HEAD:refs/heads/main", "/repo");
        assert_eq!(push1, push2);
        assert_eq!(push1, "exec-prefix:/repo\0git\0push");
        for exact_git in [
            "git push --force",
            "git push -f",
            "git push -fu origin main",
            "git push origin +main",
            "git -c core.sshCommand=evil push",
            "git reset --hard HEAD",
            "git branch -D feat",
        ] {
            assert_eq!(exec_key(exact_git, "/repo"), format!("exec:/repo\0{exact_git}"), "must stay exact: {exact_git}");
        }

        assert_eq!(exec_key("cargo test -p hisyocode-core", "/repo"), "exec-prefix:/repo\0cargo\0test");
        assert_eq!(exec_key("go test ./...", "/repo"), "exec-prefix:/repo\0go\0test");
        assert_eq!(exec_key("npm run lint", "/repo"), "exec-prefix:/repo\0npm\0run\0lint");
        assert_ne!(exec_key("npm run lint", "/repo"), exec_key("npm run build", "/repo"));
        assert_eq!(exec_key("gh pr view 123", "/repo"), "exec-prefix:/repo\0gh\0pr\0view");
        assert_eq!(exec_key("gh pr merge 123", "/repo"), "exec:/repo\0gh pr merge 123");
        assert_eq!(exec_key("ls", "/a"), "exec:/a\0ls");
        assert_eq!(exec_key("rm -rf /tmp/x", "/tmp"), "exec:/tmp\0rm -rf /tmp/x");
    }

    #[test]
    fn approval_from_permission_extracts_auto_review_and_fallback_reasons() {
        let with_detail = approval_from_permission(
            "1".into(),
            "s".into(),
            &json!({
                "_meta": {
                    "antigravity": {
                        "autoReview": {
                            "decision": "escalated",
                            "mode": "auto",
                            "trigger": { "type": "unsandboxed_command", "detail": "Command runs outside the terminal sandbox" }
                        }
                    }
                }
            }),
            &json!({ "kind": "execute", "title": "Run command" }),
        );
        assert_eq!(with_detail.reason.as_deref(), Some("Command runs outside the terminal sandbox"));

        let tool_trigger_type = approval_from_permission(
            "1".into(),
            "s".into(),
            &json!({}),
            &json!({
                "kind": "execute",
                "title": "Run command",
                "_meta": { "antigravity": { "autoReview": { "decision": "escalated", "trigger": { "type": "outside_workspace" } } } }
            }),
        );
        assert_eq!(tool_trigger_type.reason.as_deref(), Some("outside_workspace"));

        let escalated_only = approval_from_permission(
            "1".into(),
            "s".into(),
            &json!({ "_meta": { "antigravity": { "autoReview": { "decision": "escalated" } } } }),
            &json!({ "kind": "execute", "title": "Run command" }),
        );
        assert_eq!(escalated_only.reason.as_deref(), Some("自動判定で確認が必要になりました"));

        let auto_approved = approval_from_permission(
            "1".into(),
            "s".into(),
            &json!({ "_meta": { "antigravity": { "autoReview": { "decision": "auto_approved" } } } }),
            &json!({ "kind": "execute", "title": "Run command" }),
        );
        assert_eq!(auto_approved.reason, None);

        let fallback_reason = approval_from_permission(
            "1".into(),
            "s".into(),
            &json!({ "reason": "Needs network access" }),
            &json!({ "kind": "execute", "title": "Run command" }),
        );
        assert_eq!(fallback_reason.reason.as_deref(), Some("Needs network access"));

        let empty_reason = approval_from_permission(
            "1".into(),
            "s".into(),
            &json!({ "reason": "   " }),
            &json!({ "kind": "execute", "title": "Run command" }),
        );
        assert_eq!(empty_reason.reason, None);
    }

    #[test]
    fn mcp_tool_approval_is_not_shown_as_a_command() {
        let request = approval_from_tool("1".into(), "s".into(), &json!({
            "kind": "execute", "title": "MCP Tool notion-search"
        }));
        assert!(matches!(request.kind, ApprovalKind::Other { ref summary } if summary == "MCP Tool notion-search"));
        let shell = approval_from_tool("1".into(), "s".into(), &json!({
            "kind": "execute", "title": "MCP Tool fake", "rawInput": {"command": "echo hi"}
        }));
        assert!(matches!(shell.kind, ApprovalKind::Command { ref command, .. } if command == "echo hi"));
        let agy = approval_from_tool("1".into(), "s".into(), &json!({
            "name": "run_command", "kind": "execute", "title": "MCP Tool x",
            "rawInput": {"CommandLine": "rm -rf /tmp/x", "Cwd": "/tmp"}
        }));
        assert!(matches!(&agy.kind, ApprovalKind::Command { command, cwd }
            if command == "rm -rf /tmp/x" && cwd == "/tmp"));
        assert_eq!(agy.detail.as_deref(), Some("rm -rf /tmp/x"));
    }

    #[cfg(unix)]
    fn start_permission_mock_as(
        profile: AcpProfile, mode: PermissionMode, prompt: &str, log: &Path,
    ) -> (Box<AcpLive>, Receiver<AgentEvent>) {
        let cwd = log.parent().unwrap().to_str().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start(cwd);
        params.permission_mode = mode;
        params.initial_prompt = Some(prompt.into());
        let live = start_live_for_test(launch_mock(false, Some(log)), params, cwd.into(), profile, tx).unwrap();
        (live, rx)
    }

    #[cfg(unix)]
    fn start_permission_mock(
        mode: PermissionMode, prompt: &str, log: &Path,
    ) -> (Box<AcpLive>, Receiver<AgentEvent>) {
        start_permission_mock_as(test_profile(false), mode, prompt, log)
    }

    #[cfg(unix)]
    fn agy_profile() -> AcpProfile {
        AcpProfile { id: "agy", ..test_profile(false) }
    }

    #[cfg(unix)]
    fn expect_turn_without_card(rx: &Receiver<AgentEvent>) {
        recv_until(rx, Duration::from_secs(5), |event| {
            assert!(!matches!(event, AgentEvent::Approval { .. }
                | AgentEvent::Status { status: RunStatus::WaitingApproval }));
            matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. })
        });
    }

    #[cfg(unix)]
    fn expect_card(rx: &Receiver<AgentEvent>) -> ApprovalRequest {
        let event = recv_until(rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        let AgentEvent::Approval { request } = event else { unreachable!() };
        request
    }

    #[cfg(unix)]
    #[test]
    fn auto_mode_approves_mcp_tool_requests_of_agy_but_not_real_commands() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock_as(agy_profile(), PermissionMode::Auto, "request mcp permission", &log);
        expect_turn_without_card(&rx);
        live.send("request mcp command permission").unwrap();
        let request = expect_card(&rx);
        assert!(matches!(request.kind, ApprovalKind::Command { ref command, .. } if command == "echo hi"));
        live.respond(&request.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
        let replies: Vec<String> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["id"] == "perm-1")
            .map(|row| row["result"]["outcome"]["optionId"].as_str().unwrap().to_owned()).collect();
        assert_eq!(replies, ["once", "once"]);
    }

    #[cfg(unix)]
    #[test]
    fn auto_mode_broadly_approves_non_command_tools_and_keeps_commands_deletes_and_escalations() {
        for profile in [agy_profile(), test_profile(false)] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("wire.jsonl");
            let (live, rx) = start_permission_mock_as(
                profile.clone(),
                PermissionMode::Auto,
                "request mcp permission",
                &log,
            );
            expect_turn_without_card(&rx);

            for prompt in [
                "request agy enter plan mode",
                "request agy exit plan mode",
                "request internal other tool",
                "request child non-command tool",
            ] {
                live.send(prompt).unwrap();
                expect_turn_without_card(&rx);
            }

            for prompt in [
                "request agy fake plan mode command",
                "request escalated edit",
                "request delete file",
            ] {
                live.send(prompt).unwrap();
                let request = expect_card(&rx);
                live.respond(&request.id, ApprovalDecision::Accept).unwrap();
                recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
            }
            live.stop().unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock_as(
            agy_profile(),
            PermissionMode::Supervised,
            "request agy enter plan mode",
            &log,
        );
        expect_turn_without_card(&rx);
        live.send("request agy exit plan mode").unwrap();
        expect_turn_without_card(&rx);
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn agy_run_command_is_a_command_card_even_with_an_mcp_looking_title() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock_as(
            agy_profile(), PermissionMode::Auto, "request agy command permission", &log,
        );
        let request = expect_card(&rx);
        assert!(matches!(&request.kind, ApprovalKind::Command { command, cwd }
            if command == "rm -rf /tmp/x" && cwd == "/tmp"));
        live.respond(&request.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        // A non-string CommandLine still marks a shell request, never an MCP tool.
        live.send("request agy non-string command permission").unwrap();
        let request = expect_card(&rx);
        assert!(matches!(request.kind, ApprovalKind::Command { .. }));
        live.respond(&request.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn supervised_mode_shows_mcp_tool_requests_as_other_cards() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request mcp permission", &log);
        let request = expect_card(&rx);
        match request.kind {
            ApprovalKind::Other { summary } => assert_eq!(summary, "MCP Tool notion-search"),
            other => panic!("{other:?}"),
        }
        live.respond(&request.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn accept_for_session_leaves_allow_always_servers_to_manage_their_own_scope() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request command permission", &log);
        let request = expect_card(&rx);
        live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        assert!(lock(&live.connection().state).session_allowed.is_empty());
        live.send("request command permission").unwrap();
        let again = expect_card(&rx);
        live.respond(&again.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
        let replies: Vec<String> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["id"] == "perm-1")
            .map(|row| row["result"]["outcome"]["optionId"].as_str().unwrap().to_owned()).collect();
        assert_eq!(replies, ["always", "once"]);
    }

    #[cfg(unix)]
    #[test]
    fn accept_for_session_resolves_identical_pending_requests_only() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request batch permission", &log);
        let ids: Vec<String> = (0..3).map(|_| expect_card(&rx).id).collect();
        assert_eq!(ids, ["perm-a1", "perm-a2", "perm-b"]);
        live.respond("perm-a1", ApprovalDecision::AcceptForSession).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::ApprovalResolved {
            approval_id, decision: Some(ApprovalDecision::Accept),
        } if approval_id == "perm-a2"));
        let remaining: Vec<String> = lock(&live.connection().state).pending.keys().cloned().collect();
        assert_eq!(remaining, ["perm-b"]);
        live.respond("perm-b", ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Running }));
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
        let replies: Vec<(String, String)> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["result"]["outcome"]["optionId"].is_string())
            .map(|row| (row["id"].as_str().unwrap().to_owned(), row["result"]["outcome"]["optionId"].as_str().unwrap().to_owned()))
            .collect();
        assert_eq!(replies, [
            ("perm-a1".to_owned(), "once".to_owned()),
            ("perm-a2".to_owned(), "once".to_owned()),
            ("perm-b".to_owned(), "once".to_owned()),
        ]);
    }

    #[cfg(unix)]
    #[test]
    fn remembered_session_permissions_are_not_applied_while_planning() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
        let request = expect_card(&rx);
        live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.send("request once-only permission a").unwrap();
        expect_turn_without_card(&rx);
        live.send_prompt_with_options(
            &[PromptPart::Text("request once-only permission a".into())],
            &super::super::TurnOptions { plan_mode: Some(true), ..Default::default() },
        ).unwrap();
        let planning = expect_card(&rx);
        live.respond(&planning.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn accept_for_session_is_remembered_when_the_server_only_offers_allow_once() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
        let request = expect_card(&rx);
        live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.send("request once-only permission a").unwrap();
        expect_turn_without_card(&rx);
        live.send("request once-only permission b").unwrap();
        let other = expect_card(&rx);
        live.respond(&other.id, ApprovalDecision::Decline).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
        let replies: Vec<String> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["id"] == "perm-1")
            .map(|row| row["result"]["outcome"]["optionId"].as_str().unwrap().to_owned()).collect();
        assert_eq!(replies, ["once", "once", "reject"]);
    }

    #[cfg(unix)]
    #[test]
    fn agy_session_approval_generalizes_script_args_and_shows_auto_review_reason() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock_as(
            agy_profile(),
            PermissionMode::Auto,
            "request agy script a",
            &log,
        );
        let first = expect_card(&rx);
        assert_eq!(first.reason.as_deref(), Some("Command runs outside the terminal sandbox"));
        live.respond(&first.id, ApprovalDecision::AcceptForSession).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));

        // Different args to the same script in the same session are auto-approved.
        live.send("request agy script b").unwrap();
        expect_turn_without_card(&rx);

        // Different script still requires approval.
        live.send("request agy script other").unwrap();
        let other = expect_card(&rx);
        live.respond(&other.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));

        // Shell-chained command falls back to exact match and asks again.
        live.send("request agy script chained").unwrap();
        let chained = expect_card(&rx);
        live.respond(&chained.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));

        // Planning mode still re-confirms remembered scripts.
        live.send_prompt_with_options(
            &[PromptPart::Text("request agy script a".into())],
            &super::super::TurnOptions { plan_mode: Some(true), ..Default::default() },
        ).unwrap();
        let planning = expect_card(&rx);
        live.respond(&planning.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn agy_session_approval_resolves_pending_requests_with_same_script_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock_as(
            agy_profile(),
            PermissionMode::Auto,
            "request agy script batch",
            &log,
        );
        let ids: Vec<String> = (0..3).map(|_| expect_card(&rx).id).collect();
        assert_eq!(ids, ["perm-s1", "perm-s2", "perm-s3"]);
        live.respond("perm-s1", ApprovalDecision::AcceptForSession).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::ApprovalResolved {
            approval_id, decision: Some(ApprovalDecision::Accept),
        } if approval_id == "perm-s2"));
        let remaining: Vec<String> = lock(&live.connection().state).pending.keys().cloned().collect();
        assert_eq!(remaining, ["perm-s3"]);
        live.respond("perm-s3", ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn acp_plan_prompts_apply_native_or_supervised_mode_and_restore_work() {
        for style in [Some("config"), Some("legacy"), None] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("wire.jsonl");
            let cwd = dir.path().to_str().unwrap();
            let mut params = sample_start(cwd);
            params.permission_mode = if style.is_some() { PermissionMode::Auto } else { PermissionMode::FullAccess };
            let mut launch = launch_mock(false, Some(&log));
            if let Some(style) = style {
                launch.env.push(("ACP_PERMISSION_STYLE".into(), style.into()));
            }
            let (tx, rx) = mpsc::channel();
            let live = start_live_for_test(launch, params, cwd.into(), test_profile(false), tx).unwrap();
            for (planning, input) in [(Some(true), "plan this"), (None, "clarification"), (Some(false), "work")] {
                live.send_prompt_with_options(&[PromptPart::Text(input.into())], &super::super::TurnOptions {
                    plan_mode: planning, ..Default::default()
                }).unwrap();
                let expect_approval = style.is_some() || planning != Some(false);
                if expect_approval {
                    let event = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
                    let AgentEvent::Approval { request } = event else { unreachable!() };
                    live.respond(&request.id, ApprovalDecision::Accept).unwrap();
                }
                recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
            }
            live.stop().unwrap();
            let rows: Vec<Value> = fs::read_to_string(log).unwrap().lines()
                .map(|line| serde_json::from_str(line).unwrap()).collect();
            let prompts: Vec<_> = rows.iter().filter(|row| row["method"] == "session/prompt")
                .map(|row| row["params"]["prompt"][0]["text"].as_str().unwrap()).collect();
            let wrapped: Vec<_> = ["plan this", "clarification"].map(crate::plan_doc::wrap_planning_prompt).to_vec();
            if style.is_some() {
                assert_eq!(prompts, ["plan this", "clarification", "work"]);
                let modes: Vec<_> = rows.iter().filter_map(|row| {
                    if row["method"] == "session/set_mode" { row["params"]["modeId"].as_str() }
                    else if row["params"]["configId"] == "mode" { row["params"]["value"].as_str() }
                    else { None }
                }).collect();
                assert_eq!(modes, ["auto", "plan", "auto"]);
            } else {
                assert_eq!(prompts, [wrapped[0].as_str(), wrapped[1].as_str(), "work"]);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn acp_catalog_probes_effort_per_model_without_prompting() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("rpc.jsonl");
        let rpc = RpcClient::spawn(&launch_mock(false, Some(&log)), WireStyle::JsonRpc2).unwrap();
        initialize(&rpc).unwrap();
        let opened = rpc.request("session/new", session_open_params(dir.path().to_str().unwrap()), SESSION_TIMEOUT).unwrap();
        let mut config = SessionConfig::default();
        config.update(&opened);

        let models = discover_efforts(&rpc, "sess-1", config, "mock");
        rpc.stop(STOP_GRACE).unwrap();
        assert_eq!(models.len(), 3);
        assert!(models[0].is_default);
        assert_eq!(models[0].efforts, ["low", "high"]);
        assert_eq!(models[0].default_effort.as_deref(), Some("low"));
        assert_eq!(models[1].efforts, ["budget=200", "budget=600"]);
        assert_eq!(models[1].effort_label("budget=600"), "Long");
        assert_eq!(models[1].default_effort.as_deref(), Some("budget=200"));
        assert!(models[2].efforts.is_empty());
        let log = fs::read_to_string(log).unwrap();
        assert!(!log.contains("session/prompt"));
    }

    #[cfg(unix)]
    #[test]
    fn agy_sends_project_instructions_when_opening_a_session() {
        for (profile, resume, method, expected) in [
            (super::super::agy::profile(), None, "session/new", Some("共通の指示")),
            (super::super::agy::profile(), Some("sess-resume"), "session/resume", Some("共通の指示")),
            (AcpAdapter::devin().profile, None, "session/new", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("wire.jsonl");
            let cwd = dir.path().to_str().unwrap();
            let mut params = sample_start(cwd);
            params.resume_native_id = resume.map(str::to_owned);
            params.project = Some(super::super::ProjectLaunch { id: "project".into(), instructions: Some("共通の指示".into()), coordinator: false });
            let (tx, _rx) = mpsc::channel();
            let live = start_live_for_test(launch_mock(false, Some(&log)), params, cwd.into(), profile, tx).unwrap();
            live.stop().unwrap();

            let opened = fs::read_to_string(log).unwrap().lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|request| request["method"] == method)
                .unwrap();
            assert_eq!(opened.pointer("/params/_meta/antigravity/systemPrompt/append").and_then(Value::as_str), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn acp_passes_workspace_folders_only_when_advertised() {
        use super::super::opencode;
        for (profile, advertises, no_resume, resume, expected_methods) in [
            (opencode::profile(), true, false, None, &["session/new"][..]),
            (opencode::profile(), true, false, Some("sess-resume"), &["session/resume"][..]),
            (opencode::profile(), true, false, Some("sess-load-only"), &["session/resume", "session/load"][..]),
            (opencode::profile(), true, true, Some("sess-load"), &["session/load"][..]),
            (opencode::profile(), true, true, Some("sess-resume-only"), &["session/load", "session/resume"][..]),
            (opencode::profile(), false, false, None, &["session/new"][..]),
            (AcpAdapter::devin().profile, true, false, None, &["session/new"][..]),
            (AcpAdapter::devin().profile, true, false, Some("sess-load"), &["session/load"][..]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("wire.jsonl");
            let cwd = dir.path().to_str().unwrap();
            let folders = [dir.path().join("shared data"), dir.path().join("docs")];
            let mut params = sample_start(cwd);
            params.additional_folders = folders.iter().map(|path| path.to_str().unwrap().to_owned()).collect();
            params.resume_native_id = resume.map(str::to_owned);
            let mut launch = launch_mock(false, Some(&log));
            launch.env.push(("ACP_ADDITIONAL_DIRECTORIES".into(), u8::from(advertises).to_string()));
            if no_resume {
                launch.env.push(("ACP_NO_RESUME".into(), "1".into()));
            }
            let (tx, _rx) = mpsc::channel();
            let live = start_live_for_test(launch, params, cwd.into(), profile, tx).unwrap();
            live.stop().unwrap();

            let requests: Vec<Value> = fs::read_to_string(log).unwrap().lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .filter(|row: &Value| matches!(row["method"].as_str(),
                    Some("session/new" | "session/load" | "session/resume")))
                .collect();
            assert_eq!(requests.iter().map(|row| row["method"].as_str().unwrap()).collect::<Vec<_>>(), expected_methods);
            let expected = advertises.then(|| json!(folders));
            for request in requests {
                assert_eq!(request["params"].get("additionalDirectories"), expected.as_ref());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn acp_new_load_resume_and_turn_apply_model_before_effort() {
        for (resume, no_resume, expected_open_methods) in [
            (None, false, &["session/new"][..]),
            (Some("sess-resume"), false, &["session/resume"][..]),
            (Some("sess-load-only"), false, &["session/resume", "session/load"][..]),
            (Some("sess-load"), true, &["session/load"][..]),
            (Some("sess-resume-only"), true, &["session/load", "session/resume"][..]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("rpc.jsonl");
            let (tx, rx) = mpsc::channel();
            let cwd = dir.path().to_str().unwrap();
            let mut params = sample_start(cwd);
            params.resume_native_id = resume.map(str::to_owned);
            params.model = Some("reasoning-model".into());
            params.effort = Some("budget=600".into());
            let mut launch = launch_mock(false, Some(&log));
            if no_resume {
                launch.env.push(("ACP_NO_RESUME".into(), "1".into()));
            }
            let live = start_live_for_test(
                launch, params, cwd.into(), test_profile(false), tx,
            ).unwrap();
            assert_eq!(rx.recv().unwrap(), AgentEvent::Started {
                native_session_id: resume.unwrap_or("sess-1").into(),
                model: "reasoning-model".into(),
            });
            live.send_prompt_with_options(&[PromptPart::Text("hello".into())], &super::super::TurnOptions {
                model: Some("default-model".into()), effort: Some("high".into()),
                ..super::super::TurnOptions::default()
            }).unwrap();
            let approval = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
            if let AgentEvent::Approval { request } = approval {
                live.respond(&request.id, ApprovalDecision::Accept).unwrap();
            }
            recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
            live.stop().unwrap();
            let rows: Vec<Value> = fs::read_to_string(log).unwrap().lines()
                .map(|line| serde_json::from_str(line).unwrap()).collect();
            let open_methods: Vec<_> = rows.iter().filter_map(|row| row["method"].as_str())
                .filter(|method| matches!(*method, "session/new" | "session/load" | "session/resume"))
                .collect();
            assert_eq!(open_methods, expected_open_methods);
            let sent: Vec<_> = rows.iter().filter(|row| row["method"] == "session/set_config_option")
                .map(|row| (row["params"]["configId"].as_str().unwrap(), row["params"]["value"].as_str().unwrap()))
                .collect();
            assert_eq!(sent, [
                ("model", "reasoning-model"), ("budget", "budget=600"),
                ("model", "default-model"), ("effort", "high"),
            ]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn mock_acp_loads_without_duplicating_history_then_can_send_and_cancel() {
        use crate::agent::{ThreadEvent, ThreadId};
        use crate::session::{TurnItem, TurnStatus};

        let mut records: Vec<ThreadEvent> = include_str!("../../tests/fixtures/acp/resume-history.jsonl")
            .lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let base = tempfile::tempdir().unwrap();
        let log = base.path().join("wire.jsonl");
        let thread = ThreadId("h-acp-resume".into());
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start("/tmp/example");
        params.resume_native_id = Some("sess-resume".into());
        let mut launch = launch_mock(true, Some(&log));
        launch.env.push(("ACP_NO_RESUME".into(), "1".into()));
        let live = start_live_for_test(
            launch,
            params,
            "/tmp/example".into(),
            test_profile(false),
            tx,
        )
        .unwrap();
        let started = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        match &started {
            AgentEvent::Started {
                native_session_id, ..
            } => assert_eq!(native_session_id, "sess-resume"),
            other => panic!("{other:?}"),
        }
        let mut record = |event| records.push(ThreadEvent {
            thread_id: thread.clone(), seq: records.len() as u64 + 1, at_ms: 3000, event,
        });
        record(started);
        live.send("hello").unwrap();
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let waiting = matches!(event, AgentEvent::Approval { .. });
            record(event);
            if waiting {
                break;
            }
        }
        let live_session = crate::event_replay::session_from_events(&thread.0, None, &records);
        assert_eq!(live_session.turns.len(), 2);
        assert_eq!(live_session.turns[0].status, TurnStatus::Completed);
        assert_eq!(live_session.turns[0].items, [TurnItem::UserMessage { text: "previous prompt".into() }]);
        let turn = &live_session.turns[1];
        assert_eq!(turn.status, TurnStatus::WaitingApproval);
        assert_eq!(turn.items.first(), Some(&TurnItem::UserMessage { text: "hello".into() }));
        assert_eq!(turn.items.iter().filter(|item| matches!(item, TurnItem::UserMessage { .. })).count(), 1);
        for event in &records {
            crate::event_replay::append(base.path(), event).unwrap();
        }
        let replay = crate::events::load(base.path(), &thread.0).unwrap();
        assert_eq!(crate::event_replay::session_from_events(&thread.0, None, &replay), live_session);
        live.interrupt().unwrap();
        recv_until(&rx, Duration::from_secs(5), |e| {
            matches!(
                e,
                AgentEvent::TurnCompleted {
                    outcome: TurnOutcome::Interrupted,
                    ..
                }
            )
        });
        live.stop().unwrap();
        let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(wire.iter().filter(|row| row["method"] == "initialize").count(), 1);
        assert!(wire.iter().any(|row| row["method"] == "session/cancel"
            && row["params"]["sessionId"] == "sess-resume"));
    }

    #[cfg(unix)]
    fn mock_live(steer: bool) -> (Box<dyn Live>, Receiver<AgentEvent>) {
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(
            launch_mock(!steer, None),
            sample_start("/tmp/example"),
            "/tmp/example".into(),
            test_profile(steer),
            tx,
        ).unwrap();
        (live, rx)
    }

    /// OpenCode の記録（opencode.db）は HOME の一つしかないので、これを使うテストは直列にする。
    static OPENCODE_DB_TESTS: Mutex<()> = Mutex::new(());

    #[cfg(unix)]
    fn opencode_db(rows: &[(&str, &str, i64, &str)]) -> PathBuf {
        let path = crate::provider_paths::ProviderPaths::native(&crate::sys::home_dir())
            .opencode_databases().remove(0);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = fs::remove_file(&path);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);",
        ).unwrap();
        for (id, session, at, data) in rows {
            insert_opencode_message(&conn, id, session, *at, data);
        }
        path
    }

    #[cfg(unix)]
    fn insert_opencode_message(conn: &rusqlite::Connection, id: &str, session: &str, at: i64, data: &str) {
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?3, ?4)",
            rusqlite::params![id, session, at, data],
        ).unwrap();
    }

    #[cfg(unix)]
    fn opencode_assistant(input: u64, output: u64) -> String {
        json!({"role": "assistant", "modelID": "m", "cost": 0.5,
            "tokens": {"input": input, "output": output, "reasoning": 0, "cache": {"read": 0, "write": 0}}}).to_string()
    }

    #[cfg(unix)]
    fn resume_opencode(session: &str) -> (Box<dyn Live>, Receiver<AgentEvent>) {
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start("/tmp/example");
        params.resume_native_id = Some(session.into());
        let live = start_live_for_test(
            launch_mock(false, None), params, "/tmp/example".into(), test_profile(true), tx,
        ).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Started { .. }));
        (live, rx)
    }

    #[cfg(unix)]
    #[test]
    fn opencode_usage_is_sent_before_the_turn_completes() {
        let _db = OPENCODE_DB_TESTS.lock().unwrap_or_else(|error| error.into_inner());
        let session = "ses_usage_order";
        let path = opencode_db(&[("m1", session, 100, &opencode_assistant(999, 999))]);
        let (live, rx) = resume_opencode(session);
        // 記録側の時計は hisyocode の時計と無関係で、区切りより後のものだけがこのターンの分になる。
        let conn = rusqlite::Connection::open(&path).unwrap();
        insert_opencode_message(&conn, "m2", session, 100, &opencode_assistant(7, 3));
        insert_opencode_message(&conn, "m3", session, 101, &opencode_assistant(5, 2));
        live.send("finish immediately").unwrap();
        let mut seen = Vec::new();
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let done = matches!(event, AgentEvent::TurnCompleted { .. });
            seen.push(event);
            if done {
                break;
            }
        }
        let usage = seen.iter().position(|event| matches!(event, AgentEvent::Usage { .. })).unwrap();
        let reported = seen.iter().position(|event| matches!(event, AgentEvent::ReportedUsage { .. })).unwrap();
        assert!(usage < reported && reported < seen.len() - 1);
        let AgentEvent::Usage { usage } = &seen[usage] else { unreachable!() };
        assert_eq!((usage.input, usage.output), (5, 2));
        let AgentEvent::ReportedUsage { records } = &seen[reported] else { unreachable!() };
        assert_eq!(records.len(), 1);

        // 次のターンの区切りは前のターンの終わりに読んだ時刻になり、同じ分を二度数えない。
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Idle }));
        insert_opencode_message(&conn, "m4", session, 102, &opencode_assistant(11, 1));
        live.send("finish immediately").unwrap();
        let usage = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Usage { .. }));
        assert!(matches!(usage, AgentEvent::Usage { usage } if (usage.input, usage.output) == (11, 1)));
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
        let _ = fs::remove_file(path);
    }

    #[cfg(unix)]
    #[test]
    fn opencode_usage_is_skipped_when_the_boundary_cannot_be_read() {
        let _db = OPENCODE_DB_TESTS.lock().unwrap_or_else(|error| error.into_inner());
        let session = "ses_usage_unreadable";
        let path = opencode_db(&[]);
        fs::write(&path, "not a sqlite database").unwrap();
        let (live, rx) = resume_opencode(session);
        let _ = fs::remove_file(&path);
        let path = opencode_db(&[("m1", session, 1, &opencode_assistant(5, 5))]);
        live.send("finish immediately").unwrap();
        let mut seen = Vec::new();
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let done = matches!(event, AgentEvent::TurnCompleted { .. });
            seen.push(event);
            if done {
                break;
            }
        }
        assert!(!seen.iter().any(|event| matches!(event, AgentEvent::Usage { .. } | AgentEvent::ReportedUsage { .. })));

        // そのターンの終わりに区切りが読み直され、次のターンからは使用量が出る。
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Idle }));
        let conn = rusqlite::Connection::open(&path).unwrap();
        insert_opencode_message(&conn, "m2", session, 2, &opencode_assistant(4, 1));
        live.send("finish immediately").unwrap();
        let usage = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Usage { .. }));
        assert!(matches!(usage, AgentEvent::Usage { usage } if (usage.input, usage.output) == (4, 1)));
        live.stop().unwrap();
        let _ = fs::remove_file(path);
    }

    #[cfg(unix)]
    #[test]
    fn opencode_steer_is_accepted_while_the_turn_reads_its_usage() {
        let _db = OPENCODE_DB_TESTS.lock().unwrap_or_else(|error| error.into_inner());
        let session = "ses_usage_steer";
        let path = opencode_db(&[("m1", session, 100, &opencode_assistant(1, 1))]);
        let (live, rx) = resume_opencode(session);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *USAGE_READ_GATE.lock().unwrap() = Some((session.into(), started_tx, release_rx));
        live.send("finish immediately").unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // 記録を読んでいるあいだも画面は実行中のままで、割り込み送信は断られず同じターンに入る。
        live.steer("keep going").unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        insert_opencode_message(&conn, "m2", session, 101, &opencode_assistant(6, 2));
        release_tx.send(()).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(
            event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "keep going"
        ));
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        live.interrupt().unwrap();
        let usage = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Usage { .. }));
        assert!(matches!(usage, AgentEvent::Usage { usage } if (usage.input, usage.output) == (6, 2)));
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
        let _ = fs::remove_file(path);
    }

    #[cfg(unix)]
    #[test]
    fn mock_acp_ignored_cancel_ends_the_turn_and_accepts_the_next_prompt() {
        let (live, rx) = mock_live(false);
        live.send("ignore cancel").unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Delta { .. }));
        live.interrupt().unwrap();
        recv_until(&rx, Duration::from_secs(6), |event| matches!(event, AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted, ..
        }));
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), AgentEvent::Status { status: RunStatus::Idle });
        live.send("finish immediately").unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Completed, ..
        }));
    }

    #[cfg(unix)]
    fn interrupt_ignored_cancel(live: &AcpLive, rx: &Receiver<AgentEvent>, prompt: &str) {
        live.send(prompt).unwrap();
        recv_until(rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Delta { .. }));
        live.interrupt().unwrap();
        recv_until(rx, Duration::from_secs(6), |event| matches!(event, AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted, ..
        }));
        recv_until(rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Idle }));
    }

    #[cfg(unix)]
    #[test]
    fn forced_reconnect_keeps_remembered_session_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
        let request = expect_card(&rx);
        live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Idle }));
        let before = live.connection();
        interrupt_ignored_cancel(&live, &rx, "ignore cancel");
        assert!(!Arc::ptr_eq(&before, &live.connection()));
        live.send("request once-only permission a").unwrap();
        expect_turn_without_card(&rx);
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn forced_reconnect_keeps_plan_mode_and_base_permission() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
        let request = expect_card(&rx);
        live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.send_prompt_with_options(
            &[PromptPart::Text("request once-only permission b".into())],
            &super::super::TurnOptions { plan_mode: Some(true), ..Default::default() },
        ).unwrap();
        let planning = expect_card(&rx);
        live.respond(&planning.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Status { status: RunStatus::Idle }));
        live.set_permission_mode(&PermissionMode::FullAccess).unwrap();
        interrupt_ignored_cancel(&live, &rx, "ignore cancel");
        {
            let connection = live.connection();
            let state = lock(&connection.state);
            assert!(state.plan_mode);
            assert_eq!(state.base_permission, PermissionMode::FullAccess);
        }
        // 引き継いだ計画モードでは、記憶済みの許可があっても承認カードが出る。
        live.send("request once-only permission a").unwrap();
        let planning = expect_card(&rx);
        live.respond(&planning.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn session_permissions_are_kept_per_session_and_never_bypassed_for_other_sessions() {
        // 主セッションで記憶した許可は、別セッションの同じ操作には使わない。
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
        let request = expect_card(&rx);
        live.respond(&request.id, ApprovalDecision::AcceptForSession).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.send("request child permission a").unwrap();
        let child = expect_card(&rx);
        live.respond(&child.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();

        // 別セッションで記憶した許可は、そのセッションだけで使い、主セッションには影響しない。
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request child permission a", &log);
        let child = expect_card(&rx);
        live.respond(&child.id, ApprovalDecision::AcceptForSession).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.send("request child permission a").unwrap();
        expect_turn_without_card(&rx);
        live.send("request once-only permission a").unwrap();
        let primary = expect_card(&rx);
        live.respond(&primary.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();

        // すべて許可でも、別セッションの未記憶の操作は確認する。
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wire.jsonl");
        let (live, rx) = start_permission_mock(PermissionMode::Supervised, "request once-only permission a", &log);
        let primary = expect_card(&rx);
        live.respond(&primary.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.set_permission_mode(&PermissionMode::FullAccess).unwrap();
        live.send("request once-only permission a").unwrap();
        expect_turn_without_card(&rx);
        live.send("request child permission a").unwrap();
        let child = expect_card(&rx);
        live.respond(&child.id, ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mock_acp_late_response_completes_after_a_wait_times_out() {
        let (live, rx) = mock_live(false);
        live.send("wait for permission").unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));

        // A short observer deadline stands in for the old turn limit. The mock
        // cannot finish until we release its permission request after this deadline.
        let observer_deadline = Duration::from_millis(75);
        assert_eq!(rx.recv_timeout(observer_deadline), Err(mpsc::RecvTimeoutError::Timeout));
        live.respond("perm-1", ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Item {
            phase: ItemPhase::Completed, item_id, ..
        } if item_id == "call-1"));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::Title { title: "example".into() });
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::TurnCompleted {
            turn_id: "turn-1".into(), outcome: TurnOutcome::Completed,
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::Status { status: RunStatus::Idle });
        live.send("next queued prompt").unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        live.interrupt().unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mock_acp_dead_process_or_closed_output_interrupts_the_turn() {
        for (text, expected_code) in [
            ("exit during prompt", Some(17)),
            ("close stdout during prompt", None),
        ] {
            let (live, rx) = mock_live(false);
            live.send(text).unwrap();
            let mut records = Vec::new();
            loop {
                let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let exited = matches!(event, AgentEvent::Exited { .. });
                if exited {
                    assert_eq!(event, AgentEvent::Exited { code: expected_code });
                }
                records.push(super::super::ThreadEvent {
                    thread_id: super::super::ThreadId("h-test".into()),
                    seq: records.len() as u64 + 1, at_ms: 0, event,
                });
                if exited {
                    break;
                }
            }
            let session = crate::event_replay::session_from_events("h-test", None, &records);
            let turn = &session.turns[0];
            assert_eq!(turn.status, crate::session::TurnStatus::Interrupted);
            assert!(turn.items.iter().any(|item| matches!(item,
                crate::session::TurnItem::AssistantMessage { text } if text == "hello")));
            assert_eq!(live.send("cannot send").unwrap_err(), AgentError::NotRunning);
            live.stop().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn mock_agy_exit_reads_the_provider_process_log() {
        let dir = tempfile::tempdir().unwrap();
        let rpc_log = dir.path().join("rpc.jsonl");
        let (tx, rx) = mpsc::channel();
        let live = start_live_for_test(
            launch_mock(true, Some(&rpc_log)),
            sample_start("/tmp/example"),
            "/tmp/example".into(),
            AcpProfile { id: "agy", ..test_profile(false) },
            tx,
        ).unwrap();
        let rpc_records = fs::read_to_string(rpc_log).unwrap();
        let first: Value = serde_json::from_str(rpc_records.lines().next().unwrap()).unwrap();
        let pid = first["mock_pid"].as_u64().unwrap();
        let logs = crate::sys::home_dir().join(".gemini/antigravity-cli/log");
        fs::create_dir_all(&logs).unwrap();
        let log = logs.join(format!("acp-server-test-{pid}.log"));
        fs::write(&log, format!("E1129 12:00:01.000000 {pid} disk.cc:2] no space left on device\n")).unwrap();
        live.send("exit during prompt").unwrap();
        let error = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Error { .. }));
        fs::remove_file(log).unwrap();
        assert_eq!(error, AgentEvent::Error {
            message: "エージェントが終了（コード 17）：ディスクの空きがありません".into(),
            fatal: true,
        });
    }

    #[cfg(unix)]
    #[test]
    fn mock_acp_transient_error_stays_in_the_transcript_and_releases_the_turn() {
        use crate::session::{ErrorClass, TurnItem, TurnStatus};
        let (live, rx) = mock_live(false);
        live.send("provider error").unwrap();
        let mut records = Vec::new();
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let idle = event == (AgentEvent::Status { status: RunStatus::Idle });
            records.push(super::super::ThreadEvent {
                thread_id: super::super::ThreadId("h-test".into()),
                seq: records.len() as u64 + 1, at_ms: 0, event,
            });
            if idle {
                break;
            }
        }
        let session = crate::event_replay::session_from_events("h-test", None, &records);
        assert_eq!(session.turns[0].status, TurnStatus::Failed(ErrorClass::UsageLimit));
        assert!(matches!(session.turns[0].items.as_slice(),
            [TurnItem::UserMessage { text }, TurnItem::Error { message, .. }]
                if text == "provider error" && message == "Upstream request failed: 429 rate limit; upstream timeout"));
        live.send("next queued prompt").unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        live.interrupt().unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mock_acp_steers_inside_the_same_turn_until_both_responses_arrive() {
        let (live, rx) = mock_live(true);
        live.send("work").unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        live.steer("steer error").unwrap();
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "steer error"));
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(event, AgentEvent::Error { message, fatal: false } if message.contains("Provider rejected steering")));
        live.steer("change direction").unwrap();
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "change direction"));
        assert!(live.send("ordinary prompt").is_err());
        live.respond("perm-1", ApprovalDecision::Accept).unwrap();
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                AgentEvent::Delta { stream: DeltaStream::Message, text, .. } if text == " after steering" => break,
                AgentEvent::Delta { stream: DeltaStream::UserMessage, .. } => panic!("steering prompt was echoed"),
                AgentEvent::TurnStarted { .. } | AgentEvent::TurnCompleted { .. } => panic!("steering changed the turn"),
                _ => {}
            }
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::TurnCompleted {
            turn_id: "turn-1".into(), outcome: TurnOutcome::Completed,
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::Status { status: RunStatus::Idle });
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mock_acp_send_now_cancels_the_first_response_but_completes_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("rpc.jsonl");
        let (tx, rx) = mpsc::channel();
        let mut profile = test_profile(false);
        profile.steer = AcpSteer::SendNow;
        let live = start_live_for_test(
            launch_steering_mock("send_now", &log), sample_start("/tmp/example"),
            "/tmp/example".into(), profile, tx,
        ).unwrap();
        live.send("work").unwrap();
        live.steer("change direction").unwrap();
        let completed = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        assert_eq!(completed, AgentEvent::TurnCompleted {
            turn_id: "turn-1".into(), outcome: TurnOutcome::Completed,
        });
        let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        let prompts: Vec<_> = wire.iter().filter(|row| row["method"] == "session/prompt").collect();
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[1]["params"]["_meta"]["sendNow"], true);
        live.stop().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mock_acp_extension_steering_injects_prompt_and_handles_prompt_required() {
        for (mode, expected) in [("injected", Ok(())), ("required", Err(AgentError::NotRunning))] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("rpc.jsonl");
            let (tx, rx) = mpsc::channel();
            let mut profile = test_profile(false);
            profile.steer = AcpSteer::Extension("_session/steering");
            let live = start_live_for_test(
                launch_steering_mock(mode, &log), sample_start("/tmp/example"),
                "/tmp/example".into(), profile, tx,
            ).unwrap();
            live.send("work").unwrap();
            assert_eq!(live.steer("continue with this").map(|_| ()), expected);
            let mut seen = Vec::new();
            loop {
                let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let completed = matches!(event, AgentEvent::TurnCompleted { .. });
                seen.push(event);
                if completed { break; }
            }
            seen.extend(rx.try_iter());
            assert!(seen.iter().any(|event| matches!(event,
                AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "continue with this"
            )) == (mode == "injected"));
            assert!(seen.iter().any(|event| matches!(event,
                AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. }
            )));
            let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
                .map(|line| serde_json::from_str(line).unwrap()).collect();
            let request = wire.iter().find(|row| row["method"] == "_session/steering").unwrap();
            assert_eq!(request["params"]["sessionId"], "sess-steer");
            assert_eq!(request["params"]["prompt"], json!([{"type":"text","text":"continue with this"}]));
            live.stop().unwrap();
        }
    }
}
