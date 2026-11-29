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

use std::collections::HashMap;
use std::path::Path;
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
    ThreadId,
};

const INIT_TIMEOUT: Duration = Duration::from_secs(20);
const SESSION_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_GRACE: Duration = Duration::from_secs(2);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(4);
const AUTH_REQUIRED: i64 = -32000;
const ACP_VERSION: u64 = 1;

/// 一つの ACP プロバイダの起動と、公式ドキュメントに書かれた能力。
#[derive(Debug, Clone)]
pub struct AcpProfile {
    pub id: &'static str,
    pub program: &'static str,
    pub steer: bool,
    pub resume_method: Option<&'static str>,
    pub images: bool,
    /// 公式 ACP v1 に method が無いので、現状は常に false。
    pub fork: bool,
    pub rate_limits: bool,
    /// 子プロセスへ渡す引数の全体（サブコマンドを含む）。
    pub args: fn(&StartParams) -> Vec<String>,
}

pub struct AcpAdapter {
    profile: AcpProfile,
}

impl AcpAdapter {
    pub fn cursor() -> Self {
        Self::new(AcpProfile {
            id: "cursor",
            program: "cursor-agent",
            steer: false,
            resume_method: Some("session/load"),
            images: true,
            fork: false,
            rate_limits: false,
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
            id: "devin",
            program: "devin",
            steer: false,
            resume_method: Some("session/load"),
            images: true,
            fork: false,
            rate_limits: false,
            args: |_| vec!["acp".into()],
        })
    }

    pub fn new(profile: AcpProfile) -> Self {
        Self { profile }
    }
}

impl Adapter for AcpAdapter {
    fn id(&self) -> ProviderId {
        ProviderId(self.profile.id.into())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume: self.profile.resume_method.is_some(),
            images: self.profile.images,
            fork: self.profile.fork,
            steer: self.profile.steer,
            interrupt: true,
            rollback: false,
            subagents: false,
            approvals: true,
            rate_limits: self.profile.rate_limits,
            models: true,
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
        start_live(spec, params, cwd, self.profile.clone(), events)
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
        let args = (self.profile.args)(effective);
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

    pub(crate) fn discover_models(&self, location: &Location) -> Result<Vec<Model>, &'static str> {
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
            cwd: workspace.path().to_owned(),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: crate::session::PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: None,
            location: location.clone(),
        };
        let spec = self.launch(&params, &cwd).map_err(|_| "spawn")?;
        let rpc = RpcClient::spawn(&spec, WireStyle::JsonRpc2).map_err(|_| "spawn")?;
        let caps = initialize(&rpc).map_err(|error| catalog_error(error, "initialize"))?;
        let opened = open_session(&rpc, &cwd, None).map_err(|error| catalog_error(error, "model_list_response"))?;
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
}

struct PromptTurn {
    id: String,
    initial_request: u64,
    requests: Vec<u64>,
    outcome: Option<TurnOutcome>,
    cancel_done: Option<Sender<()>>,
}

#[derive(PartialEq, Eq)]
enum ConnectionStatus {
    Opening,
    Open,
    Closed,
}

struct LiveState {
    native_id: Option<String>,
    pending: HashMap<String, PendingApproval>,
    permission_mode: PermissionMode,
    unknown: AtomicU64,
    stopped: bool,
    status: ConnectionStatus,
    turn: Option<PromptTurn>,
    loading: Option<(u64, Sender<Result<Value, RpcError>>)>,
    can_close: bool,
    config: SessionConfig,
    commands: Vec<String>,
    builtin_compact: bool,
}

struct AcpConnection {
    rpc: Arc<RpcClient>,
    state: Arc<Mutex<LiveState>>,
    pump: Mutex<Option<thread::JoinHandle<()>>>,
    retired: Arc<AtomicBool>,
    wsl_group: Option<WslProcessGroup>,
    images: bool,
}

// Killing wsl.exe does not reliably stop a wedged Linux agent. The wrapper
// owns a Linux process group and keeps its unique pid file path in argv.
const WSL_AGENT: &str = r#"
    pid_file=$1
    shift
    (umask 077; printf '%s\n' "$$" > "$pid_file") || exit
    "$@"
    status=$?
    rm -f -- "$pid_file"
    exit "$status"
"#;

const WSL_KILL_AGENT: &str = r#"
    if [[ -f "$1" ]]; then
        read -r pid < "$1" || exit
        [[ "$pid" =~ ^[1-9][0-9]*$ ]] && [[ "$pid" != 1 ]] || exit 1
        if [[ -d "/proc/$pid" ]]; then
            grep -zFxq -- "$1" "/proc/$pid/cmdline" || exit
            kill -KILL -- "-$pid" || exit
        fi
        rm -f -- "$1"
    fi
"#;

struct WslProcessGroup {
    distro: String,
    pid_file: String,
}

impl WslProcessGroup {
    fn wrap(location: &Location, spec: &mut LaunchSpec) -> Option<Self> {
        let Location::Wsl { distro } = location else { return None };
        let pid_file = format!("/tmp/hisyocode-acp-{}.pid", uuid::Uuid::new_v4());
        let command = spec.args.iter().position(|arg| arg == "-lc")
            .expect("WSL ACP launch uses the login shell") + 2;
        spec.args.splice(command..command, [
            "setsid".into(), "--wait".into(), "bash".into(), "-c".into(),
            WSL_AGENT.into(), "hisyocode-acp".into(), pid_file.clone(),
        ]);
        Some(Self { distro: distro.clone(), pid_file })
    }

    fn kill(&self) -> Result<(), AgentError> {
        location::capture_wsl(&[
            "-d".into(), self.distro.clone(), "--exec".into(), "bash".into(), "-c".into(),
            WSL_KILL_AGENT.into(), "hisyocode-acp".into(), self.pid_file.clone(),
        ]).map(|_| ()).map_err(|error| AgentError::Io { message: error.to_string() })
    }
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
    fn native_session_id(&self) -> Option<String> {
        lock(&self.connection().state).native_id.clone()
    }

    fn supports_images(&self) -> bool { self.connection().images }

    fn set_permission_mode(&self, mode: &PermissionMode) -> Result<(), AgentError> {
        let _gate = self.prompt_gate.lock().unwrap_or_else(|error| error.into_inner());
        let connection = self.connection_after_control();
        let session_id = lock(&connection.state).native_id.clone().ok_or(AgentError::NotRunning)?;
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
        self.submit_blocks_with_options(&acp_blocks(parts, images)?, false, options)
    }

    fn set_goal(&self, objective: &str) -> Result<(), AgentError> {
        if !self.has_command("goal") {
            return Err(AgentError::Unsupported { op: "goal".into() });
        }
        let objective = objective.trim();
        if objective.is_empty() {
            return Err(AgentError::Rejected {
                message: "目標が空".into(),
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
        if !self.profile.steer {
            return Err(AgentError::Unsupported { op: "steer".into() });
        }
        let images = self.supports_images();
        self.submit_blocks(&acp_blocks(parts, images)?, true)
    }

    fn interrupt(&self) -> Result<(), AgentError> {
        self.cancel(None)
    }

    fn interrupt_thread(&self, thread: &ThreadId) -> Result<(), AgentError> {
        self.cancel(Some(thread))
    }

    fn respond(&self, approval_id: &str, decision: ApprovalDecision) -> Result<(), AgentError> {
        let connection = self.connection();
        let pending = {
            let mut state = lock(&connection.state);
            state
                .pending
                .remove(approval_id)
                .ok_or_else(|| AgentError::NotFound {
                    what: approval_id.to_string(),
                })?
        };
        let result = permission_result(&pending.options, decision)?;
        connection.rpc.respond(&pending.id, result).map_err(map_rpc)?;
        let state = lock(&connection.state);
        if state.stopped || state.status == ConnectionStatus::Closed {
            return Err(AgentError::NotRunning);
        }
        let _ = self.events.send(AgentEvent::ApprovalResolved {
            approval_id: approval_id.to_string(),
            decision: Some(decision),
        });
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
    params: StartParams,
    cwd: String,
    profile: AcpProfile,
    events: Sender<AgentEvent>,
) -> Result<Box<dyn Live>, AgentError> {
    let connection = AcpConnection::open(&spec, &params, &cwd, &profile, &events)?;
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
        spec: &LaunchSpec,
        params: &StartParams,
        cwd: &str,
        profile: &AcpProfile,
        events: &Sender<AgentEvent>,
    ) -> Result<Self, AgentError> {
        let mut spec = spec.clone();
        let wsl_group = WslProcessGroup::wrap(&params.location, &mut spec);
        let rpc = Arc::new(RpcClient::spawn(&spec, WireStyle::JsonRpc2)?);
        let incoming = match rpc.take_incoming() {
            Some(rx) => rx,
            None => {
                let _ = rpc.stop(Duration::ZERO);
                return Err(AgentError::Io {
                    message: "incoming receiver missing".into(),
                });
            }
        };
        let state = Arc::new(Mutex::new(LiveState {
            native_id: None,
            pending: HashMap::new(),
            permission_mode: params.permission_mode.clone(),
            unknown: AtomicU64::new(0),
            stopped: false,
            status: ConnectionStatus::Opening,
            turn: None,
            loading: None,
            can_close: false,
            config: SessionConfig::default(),
            commands: Vec::new(),
            builtin_compact: profile.id == "opencode",
        }));
        let pump_rpc = Arc::clone(&rpc);
        let pump_state = Arc::clone(&state);
        let pump_events = events.clone();
        let retired = Arc::new(AtomicBool::new(false));
        let pump_retired = Arc::clone(&retired);
        let pump = thread::Builder::new()
            .name(format!("{}-acp-pump", profile.id))
            .spawn(move || pump(incoming, pump_rpc, pump_state, pump_events, pump_retired))
            .map_err(|error| rpc.failed_start(AgentError::Io { message: error.to_string() }))?;

        let images = match handshake(&rpc, &state, params, cwd, profile, events) {
            Ok(images) => images,
            Err(error) => {
                retired.store(true, Ordering::Release);
                if let Some(group) = &wsl_group {
                    if let Err(error) = group.kill() {
                        dlog::kv("agent.acp.kill_failed", &[("provider", profile.id), ("error", &error.to_string())]);
                    }
                }
                return Err(rpc.failed_start(error));
            }
        };
        Ok(Self { rpc, state, pump: Mutex::new(Some(pump)), retired, wsl_group, images })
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

fn open_session(rpc: &RpcClient, cwd: &str, resume: Option<(&str, &str)>) -> Result<Value, RpcError> {
    let mut params = json!({ "cwd": cwd, "mcpServers": [] });
    let method = if let Some((id, method)) = resume {
        params["sessionId"] = json!(id);
        method
    } else {
        "session/new"
    };
    rpc.request(method, params, SESSION_TIMEOUT)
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
    let opened = match resume {
        Some((id, method)) if caps["loadSession"] == true => {
            let body = json!({ "sessionId": id, "cwd": cwd, "mcpServers": [] });
            match load_session(rpc, state, body) {
                Err(RpcError::Remote { code: -32601, .. }) if method != "session/load" => {
                    open_session(rpc, cwd, resume)
                }
                result => result,
            }
        }
        Some((_, "session/load")) => return Err(AgentError::Unsupported { op: "session/load".into() }),
        _ => open_session(rpc, cwd, resume),
    }.map_err(map_rpc)?;
    let session_id = opened_session_id(&opened, resume.map(|(id, _)| id))?;
    {
        let mut st = lock(state);
        st.native_id = Some(session_id.clone());
        st.config.update(&opened);
    }
    apply_permission_mode(rpc, state, &session_id, &params.permission_mode, events)?;
    apply_session_options(rpc, state, &session_id, params.model.as_deref(), params.effort.as_deref())?;

    let mut state = lock(state);
    if state.status == ConnectionStatus::Closed {
        return Err(AgentError::NotRunning);
    }
    state.status = ConnectionStatus::Open;
    let model = state.config.current_model().unwrap_or_default().to_owned();
    let _ = events.send(AgentEvent::Started { native_session_id: session_id, model });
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
                return Err(AgentError::Io { message: "ACP cancel worker stopped".into() });
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let thread_id = thread_id.map_or("", |id| id.0.as_str());
        dlog::kv("agent.cancel.timeout", &[
            ("thread", thread_id), ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        connection.retired.store(true, Ordering::Release);
        let group_stop = connection.wsl_group.as_ref().map_or(Ok(()), WslProcessGroup::kill);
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
        params.permission_mode = state.permission_mode.clone();
        params.model = state.config.current_model().map(str::to_owned);
        params.effort = state.config.current_effort().map(str::to_owned);
        drop(state);
        dlog::kv("agent.cancel.forced", &[
            ("thread", thread_id), ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        let restored = group_stop.and(stopped).and_then(|()| {
            AcpConnection::open(&self.spec, &params, &self.cwd, &self.profile, &self.events)
        });
        match restored {
            Ok(connection) => {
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
            .iter()
            .any(|item| item == name)
    }

    fn submit_blocks(&self, blocks: &[Value], is_steer: bool) -> Result<(), AgentError> {
        self.submit_blocks_with_options(blocks, is_steer, &super::TurnOptions::default())
    }

    fn submit_blocks_with_options(
        &self, blocks: &[Value], is_steer: bool, options: &super::TurnOptions,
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
            if let Some(mode) = &options.permission_mode {
                apply_permission_mode(&connection.rpc, &connection.state, &session_id, mode, &self.events)?;
            }
            apply_session_options(
                &connection.rpc, &connection.state, &session_id,
                options.model.as_deref(), options.effort.as_deref(),
            )?;
        }

        let mut state = lock(&connection.state);
        if state.stopped || connection.retired.load(Ordering::Acquire)
            || (is_steer && state.turn.is_none())
        {
            return Err(AgentError::NotRunning);
        }
        let request = connection.rpc.request_stream(
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": blocks }),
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
            });
            let _ = self.events.send(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
            turn_id
        };
        let text = blocks.iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>().join("\n");
        if !text.is_empty() {
            let _ = self.events.send(AgentEvent::Item {
                turn_id,
                item_id: format!("prompt-{request}"),
                phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage,
                text: bound(&text, ITEM_TEXT_MAX_BYTES),
                exit_code: None,
                outcome: None,
            });
        }
        if !is_steer {
            let _ = self.events.send(AgentEvent::Status { status: RunStatus::Running });
        }
        Ok(())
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
) {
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
                let mut state = lock(&state);
                if state.loading.as_ref().is_some_and(|(loading, _)| *loading == id) {
                    if let Some((_, reply)) = state.loading.take() {
                        let _ = reply.send(result);
                    }
                    continue;
                }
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
                } else if let TurnOutcome::Failed { message } = outcome {
                    let _ = events.send(AgentEvent::Error {
                        message: format!("割り込み送信に失敗: {message}"),
                        fatal: false,
                    });
                }
                if turn.requests.is_empty() {
                    finish_turn(&mut state, &events, None);
                }
            }
            Incoming::Closed { code, stderr_tail } => {
                let mut state = lock(&state);
                state.loading.take();
                let was_open = state.status == ConnectionStatus::Open;
                state.status = ConnectionStatus::Closed;
                if was_open && !state.stopped {
                    let message = if stderr_tail.is_empty() {
                        "acp agent exited".into()
                    } else {
                        bound(&stderr_tail, ITEM_TEXT_MAX_BYTES)
                    };
                    let _ = events.send(AgentEvent::Error {
                        message,
                        fatal: true,
                    });
                }
                state.turn.take();
                state.pending.clear();
                if was_open {
                    let _ = events.send(AgentEvent::Exited { code });
                }
                break;
            }
        }
    }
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
        "session_info_update" => {
            if let Some(title) = update.get("title").and_then(Value::as_str) {
                if !title.is_empty() {
                    let _ = events.send(AgentEvent::Title {
                        title: bound(title, ITEM_TEXT_MAX_BYTES),
                    });
                }
            }
            if let Some(meta) = update.get("_meta") {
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
            let names = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| item.get("name").and_then(Value::as_str).map(str::to_string))
                .collect::<Vec<_>>();
            lock(state).commands = names;
        }
        "config_option_update" => {
            let mut st = lock(state);
            if st.native_id.as_ref().is_none_or(|active| active == &session_id) {
                st.config.update(update);
            }
        }
        "current_mode_update"
        | "usage_update"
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
    let text = content_text(update.get("content"));
    if text.is_empty() {
        return;
    }
    let item_id = update
        .get("messageId")
        .and_then(Value::as_str)
        .unwrap_or(fallback_id)
        .to_string();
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
        "execute" => ItemKind::Command,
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
        turn_id,
        item_id,
        phase,
        kind,
        text: bound(&text, ITEM_TEXT_MAX_BYTES),
        exit_code: None,
        outcome: (status == "failed").then_some(ItemOutcome::Failed),
    });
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
    let pending = PendingApproval {
        id, options, session_id: session_id.clone(),
        kind: tool["kind"].as_str().unwrap_or("").to_owned(),
    };
    let mut st = lock(state);
    if st.native_id.as_deref() == Some(&session_id)
        && auto_approve(rpc, &pending, &st.permission_mode).is_some()
    {
        return;
    }
    st.pending.insert(approval_id.clone(), pending);
    let _ = events.send(AgentEvent::Status {
        status: RunStatus::WaitingApproval,
    });
    let _ = events.send(AgentEvent::Approval {
        request: approval_from_tool(approval_id, session_id, &tool),
    });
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
        st.pending.retain(|id, pending| {
            if pending.session_id != session_id { return true; }
            let Some(decision) = auto_approve(rpc, pending, mode) else { return true; };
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

fn auto_approve(rpc: &RpcClient, pending: &PendingApproval, mode: &PermissionMode) -> Option<ApprovalDecision> {
    let decision = match mode {
        // An allow-once reply leaves the next request subject to the thread's current mode.
        PermissionMode::FullAccess => ApprovalDecision::Accept,
        PermissionMode::Auto | PermissionMode::AutoEdits
            if matches!(pending.kind.as_str(), "read" | "edit" | "search") =>
        {
            ApprovalDecision::Accept
        }
        _ => return None,
    };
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
        ("mode", if *mode == PermissionMode::FullAccess { "bypass" } else { "auto" }),
        ("option", &option_id),
    ]);
    Some(decision)
}

fn approval_from_tool(id: String, turn_id: String, tool: &Value) -> ApprovalRequest {
    let item_id = tool
        .get("toolCallId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let title = tool.get("title").and_then(Value::as_str).unwrap_or("");
    let kind_name = tool.get("kind").and_then(Value::as_str).unwrap_or("");
    let command = tool
        .pointer("/rawInput/command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let paths = location_paths(tool.get("locations")).unwrap_or_default();
    let kind = match kind_name {
        "execute" => ApprovalKind::Command {
            command: if command.is_empty() {
                title.to_string()
            } else {
                command.clone()
            },
            cwd: tool
                .pointer("/rawInput/cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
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
            summary: if title.is_empty() {
                kind_name.to_string()
            } else {
                title.to_string()
            },
        },
    };
    let detail = if !command.is_empty() {
        Some(bound(&command, DETAIL_MAX_BYTES))
    } else if title.is_empty() {
        None
    } else {
        Some(bound(title, DETAIL_MAX_BYTES))
    };
    ApprovalRequest {
        id,
        turn_id,
        item_id,
        kind,
        detail,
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
) -> Result<Box<dyn Live>, AgentError> {
    start_live(spec, params, cwd, profile, events)
}

#[cfg(test)]
fn map_session_update_for_test(params: &Value) -> Vec<AgentEvent> {
    let (tx, rx) = std::sync::mpsc::channel();
    let state = Arc::new(Mutex::new(LiveState {
        native_id: Some("sess-1".into()),
        pending: HashMap::new(),
        permission_mode: PermissionMode::Supervised,
        unknown: AtomicU64::new(0),
        stopped: false,
        status: ConnectionStatus::Open,
        turn: None,
        loading: None,
        can_close: false,
        config: SessionConfig::default(),
        commands: Vec::new(),
        builtin_compact: false,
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
    use std::path::PathBuf;
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::time::Duration;

    fn sample_start(cwd: &str) -> StartParams {
        StartParams {
            cwd: PathBuf::from(cwd),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: PermissionMode::Supervised,
            initial_prompt: None,
            resume_native_id: None,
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
            id: "opencode",
            program: "opencode",
            steer,
            resume_method: Some("session/resume"),
            images: true,
            fork: false,
            rate_limits: false,
            args: no_extra,
        }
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
    fn maps_official_session_updates() {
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

    #[cfg(unix)]
    #[test]
    fn acp_catalog_probes_effort_per_model_without_prompting() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("rpc.jsonl");
        let rpc = RpcClient::spawn(&launch_mock(false, Some(&log)), WireStyle::JsonRpc2).unwrap();
        initialize(&rpc).unwrap();
        let opened = open_session(&rpc, dir.path().to_str().unwrap(), None).unwrap();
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
    fn acp_new_load_resume_and_turn_apply_model_before_effort() {
        for (resume, expected_open_methods) in [
            (None, &["session/new"][..]),
            (Some("sess-load"), &["session/load"][..]),
            (Some("sess-resume-only"), &["session/load", "session/resume"][..]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("rpc.jsonl");
            let (tx, rx) = mpsc::channel();
            let cwd = dir.path().to_str().unwrap();
            let mut params = sample_start(cwd);
            params.resume_native_id = resume.map(str::to_owned);
            params.model = Some("reasoning-model".into());
            params.effort = Some("budget=600".into());
            let live = start_live_for_test(
                launch_mock(false, Some(&log)), params, cwd.into(), test_profile(false), tx,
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
        let live = start_live_for_test(
            launch_mock(true, Some(&log)),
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
}
