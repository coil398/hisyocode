use super::*;

const NATIVE_CACHE_LIMIT: usize = 512;

#[derive(Clone)]
struct NativeModelCache {
    identity: (u64, u64),
    len: u64,
    modified: Option<std::time::SystemTime>,
    checked_len: u64,
    model: Option<String>,
}

static TRANSCRIPT_PATH_CACHE: std::sync::LazyLock<Mutex<HashMap<(PathBuf, String), PathBuf>>> =
    std::sync::LazyLock::new(Mutex::default);
static NATIVE_MODEL_CACHE: std::sync::LazyLock<Mutex<HashMap<PathBuf, NativeModelCache>>> =
    std::sync::LazyLock::new(Mutex::default);

pub(crate) fn transcript_path(codex: &Path, id: &str, started_at: Option<u64>) -> Option<PathBuf> {
    let id = uuid::Uuid::parse_str(id).ok()?;
    let key = (codex.to_owned(), id.to_string());
    let cached = TRANSCRIPT_PATH_CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
    if let Some(path) = cached {
        if path.is_file() {
            return Some(path);
        }
        let mut cache = TRANSCRIPT_PATH_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.get(&key) == Some(&path) {
            cache.remove(&key);
        }
    }
    let suffix = format!("-{id}.jsonl");
    let sessions = codex.join("sessions");
    let found = if let Some(at) = started_at {
        let day = sessions.join(crate::sys::local_date(at).replace('-', "/"));
        std::fs::read_dir(day).ok().into_iter().flatten().filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(&suffix) && entry.path().is_file())
            .map(|entry| entry.path())
    } else {
        None
    }.or_else(|| {
        [sessions, codex.join("archived_sessions")].into_iter().find_map(|root| {
            let mut visited = HashMap::new();
            walkdir::WalkDir::new(root).max_depth(4).follow_links(true).into_iter()
                .filter_entry(|entry| !entry.file_type().is_dir()
                    || crate::scan::visit_session_dir(entry.path(), entry.depth(), &mut visited))
                .filter_map(Result::ok)
                .find(|entry| entry.file_name().to_string_lossy().ends_with(&suffix) && entry.path().is_file())
                .map(walkdir::DirEntry::into_path)
        })
    });
    if let Some(path) = &found {
        let mut cache = TRANSCRIPT_PATH_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= NATIVE_CACHE_LIMIT && !cache.contains_key(&key) {
            if let Some(old) = cache.keys().next().cloned() {
                cache.remove(&old);
            }
        }
        cache.insert(key, path.clone());
    }
    found
}

pub(crate) fn native_transcript(
    home: &Path, location: &Location, id: &str, profile: Option<&str>, started_at: Option<u64>,
) -> Option<PathBuf> {
    let codex = match profile {
        Some(name) => crate::providers::account_profiles::AccountHome::for_location(home, location).ok()?
            .resolve("codex", name).ok()?.host,
        None => crate::providers::provider_paths::ProviderPaths::resolve(home, location).ok()?.codex().to_owned(),
    };
    transcript_path(&codex, id, started_at)
}

fn parse_native_model_line(line: &[u8]) -> Option<String> {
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
}

pub(crate) fn native_model(path: &Path) -> Option<String> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => {
            NATIVE_MODEL_CACHE.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
            return None;
        }
    };
    let meta = file.metadata().ok()?;
    let len = meta.len();
    let modified = meta.modified().ok();
    let identity = crate::event_replay::file_identity(&file, &meta).ok();
    let cached = identity.and_then(|_| {
        NATIVE_MODEL_CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(path).cloned()
    });
    let (stop, base_model) = match (identity, cached) {
        (Some(identity), Some(entry))
            if entry.identity == identity && len == entry.len && modified == entry.modified =>
        {
            return entry.model;
        }
        (Some(identity), Some(entry)) if entry.identity == identity && len > entry.len => {
            (entry.checked_len, entry.model)
        }
        _ => (0, None),
    };
    let (found, checked_len) =
        crate::events::find_from_log_end_since(&mut file, len, stop, parse_native_model_line).ok()?;
    let model = found.or(base_model);
    if let Some(identity) = identity {
        let mut cache = NATIVE_MODEL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= NATIVE_CACHE_LIMIT && !cache.contains_key(path) {
            if let Some(old) = cache.keys().next().cloned() {
                cache.remove(&old);
            }
        }
        cache.insert(path.to_owned(), NativeModelCache {
            identity, len, modified, checked_len, model: model.clone(),
        });
    }
    model
}

pub(crate) const SPEED_FEATURE_ARGS: &[&str] = &[
    "-c", "features.fast_mode=true", "-c", "features.ultrafast_mode=true",
];

pub(super) fn app_server_launch(
    location: &Location,
    cwd: Option<String>,
    host: HostOs,
    overrides: Vec<String>,
    profile: Option<&crate::providers::account_profiles::ProfilePaths>,
    mcp_env: Vec<(String, String)>,
) -> Result<LaunchSpec, AgentError> {
    app_server_launch_with_mode(location, cwd, host, overrides, profile, mcp_env, true)
}

fn app_server_launch_with_mode(
    location: &Location,
    cwd: Option<String>,
    host: HostOs,
    overrides: Vec<String>,
    profile: Option<&crate::providers::account_profiles::ProfilePaths>,
    mcp_env: Vec<(String, String)>,
    explicit: bool,
) -> Result<LaunchSpec, AgentError> {
    let env = if explicit {
        super::super::location::agent_env(location)
    } else {
        super::super::location::agent_env_cached(location)
    }.map_err(|err| AgentError::Io { message: err.to_string() })?;
    let mut env = env;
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

pub(in crate::agent) fn probe_rate_limits(location: &Location, account: Option<&str>) -> Result<Option<RateLimitSnapshot>, &'static str> {
    // Use an existing directory and account RPCs only. No thread or turn is created.
    let cwd = match location {
        Location::Native => None,
        Location::Wsl { .. } => Some("/".into()),
    };
    let profile = crate::providers::account_profiles::selected(&crate::sys::home_dir(), location, "codex", account)
        .map_err(|_| "rate_probe_failed")?;
    let overrides = if profile.is_some() {
        ["-c", crate::providers::account_profiles::CODEX_FILE_AUTH, "-c", r#"model_provider="openai""#].map(String::from).to_vec()
    } else {
        Vec::new()
    };
    let launch = app_server_launch_with_mode(location, cwd, HostOs::current(), overrides, profile.as_ref(), Vec::new(), false)
        .map_err(|_| "rate_probe_failed")?;
    let rpc = RpcClient::spawn(&launch, WireStyle::Lite).map_err(|_| "rate_probe_failed")?;
    handshake(&rpc).map_err(|_| "rate_probe_failed")?;
    // 未ログインは account が null で返る。通信失敗とは区別する。
    let signed_out = rpc.request("account/read", json!({"refreshToken": false}), INIT_TIMEOUT)
        .is_ok_and(|reply| reply.get("account").is_some_and(Value::is_null));
    if signed_out {
        return Err(super::super::limit_probe::NOT_SIGNED_IN);
    }
    request_rate_limits(&rpc).map_err(|_| "rate_probe_failed")
}

pub(super) fn start_live(
    params: StartParams,
    events: Sender<AgentEvent>,
) -> Result<Box<dyn Live>, AgentError> {
    if params.resume_native_id.is_some() && params.fork_from_native_id.is_some() {
        return Err(AgentError::Protocol {
            message: "resume and fork cannot both be set".into(),
        });
    }
    let cwd = super::super::location::location_cwd(&params.cwd.to_string_lossy(), &params.location, HostOs::current())
        .map_err(|err| AgentError::Io {
            message: err.to_string(),
        })?;
    let home = crate::sys::home_dir();
    let profile = crate::providers::account_profiles::selected(&home, &params.location, "codex", params.account_profile.as_deref())?;
    let endpoint = crate::mcp_selection::agent_endpoint(&params);
    let (mut overrides, mut mcp_env) = crate::mcp_selection::codex_launch(
        &home, &params.location, &params.cwd, profile.as_ref().map(|profile| profile.host.as_path()),
        endpoint.as_ref(),
    )?;
    if profile.is_some() {
        overrides.extend(["-c", crate::providers::account_profiles::CODEX_FILE_AUTH, "-c", r#"model_provider="openai""#].map(String::from));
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

pub(super) struct OpenedThread {
    pub(super) id: String,
    pub(super) model: String,
    pub(super) name: Option<String>,
}

pub(crate) fn handshake(rpc: &RpcClient) -> Result<(), AgentError> {
    rpc.request("initialize", initialize_params(), INIT_TIMEOUT)
        .map_err(map_rpc)?;
    rpc.notify("initialized", json!({})).map_err(map_rpc)?;
    Ok(())
}

pub(super) fn handshake_thread(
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

pub(super) fn parse_thread_open(result: &Value) -> Result<OpenedThread, AgentError> {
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
        name: thread["name"].as_str().and_then(crate::providers::provider_titles::usable).map(str::to_owned),
    })
}

pub(super) fn initialize_params() -> Value {
    json!({
        "clientInfo": {
            "name": CLIENT_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": { "experimentalApi": true }
    })
}

pub(super) fn thread_revert_params(thread_id: &str, before_turn_id: &str) -> Result<(&'static str, Value), AgentError> {
    let before_turn_id = before_turn_id.trim();
    if before_turn_id.is_empty() {
        return Err(AgentError::Rejected { message: "ターンを選んでください".into() });
    }
    Ok(("thread/revert", json!({ "threadId": thread_id, "beforeTurnId": before_turn_id })))
}

pub(super) fn thread_open_params(params: &StartParams, cwd: &str) -> (&'static str, Value) {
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
                    super::super::location::location_cwd(dir, &params.location, HostOs::current())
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

pub(super) fn apply_plan_turn(params: &mut Value) {
    apply_turn_permission(params, &PermissionMode::Supervised);
    wrap_plan_input(params);
}

pub(super) fn wrap_plan_input(params: &mut Value) {
    if let Some(input) = params["input"].as_array_mut() {
        if let Some(text) = input.iter_mut().find(|part| part["type"] == "text") {
            text["text"] = json!(crate::session::plan_doc::wrap_planning_prompt(text["text"].as_str().unwrap_or_default()));
        } else {
            input.insert(0, json!({"type": "text", "text": crate::session::plan_doc::wrap_planning_prompt("")}));
        }
    }
}

pub(super) fn apply_turn_permission(params: &mut Value, mode: &PermissionMode) {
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
pub(super) fn permission_policy(mode: &PermissionMode) -> (&'static str, &'static str, &'static str) {
    match mode {
        PermissionMode::Supervised => ("untrusted", "read-only", "user"),
        PermissionMode::AutoEdits => ("on-request", "workspace-write", "user"),
        PermissionMode::AutoReview => ("on-request", "workspace-write", "auto_review"),
        PermissionMode::Auto => ("never", "workspace-write", "user"),
        PermissionMode::FullAccess => ("never", "danger-full-access", "user"),
    }
}

#[cfg(test)]
pub(super) fn turn_start_params(thread_id: &str, text: &str, effort: Option<&str>) -> Value {
    turn_start_params_from_parts(thread_id, &[PromptPart::Text(text.to_string())], effort, &Location::Native)
        .expect("text input")
}

pub(super) fn turn_start_params_from_parts(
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
                let (mime, data) = super::super::prompt::encode_image(path)?;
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

pub(super) fn turn_interrupt_params(thread_id: &str, turn_id: &str) -> Value {
    json!({
        "threadId": thread_id,
        "turnId": turn_id,
    })
}

pub(super) fn turn_steer_params(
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

pub(super) fn find_in_path(name: &str) -> Option<PathBuf> {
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
    if let Some((path, mut prefix)) = crate::providers::provider_login::native_cli("codex") {
        prefix.extend(args);
        return (path.to_string_lossy().into_owned(), prefix);
    }
    ("codex".into(), args)
}

pub(super) fn version_of(path: &std::path::Path) -> Result<String, String> {
    version_of_args(path, &[])
}

pub(super) fn version_of_args(path: &std::path::Path, prefix: &[String]) -> Result<String, String> {
    crate::providers::provider_probe::cached_version(path, prefix, || run_version(path, prefix))
}

pub(super) fn run_version(path: &std::path::Path, prefix: &[String]) -> Result<String, String> {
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

pub(super) fn parse_version(stdout: &str) -> Option<String> {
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

#[cfg(test)]
mod cache_tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn native_model_reuses_cache_on_unchanged_and_non_model_appends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let mut file = std::fs::OpenOptions::new().create(true).read(true).write(true).open(&path).unwrap();
        let first = br#"{"type":"turn_context","payload":{"model":"gpt-6.2-sol"}}"#;
        file.write_all(first).unwrap();
        file.write_all(b"\n").unwrap();
        let mtime = file.metadata().unwrap().modified().unwrap();
        assert_eq!(native_model(&path).as_deref(), Some("gpt-6.2-sol"));

        // Overwrite the prior model in-place with the exact same byte length.
        let tampered = br#"{"type":"turn_context","payload":{"model":"gpt-9.9-bad"}}"#;
        assert_eq!(first.len(), tampered.len());
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(tampered).unwrap();
        file.set_modified(mtime).unwrap();
        assert_eq!(native_model(&path).as_deref(), Some("gpt-6.2-sol"));

        // Appending non-model bytes changes len and mtime, yet must scan only the new tail.
        file.seek(SeekFrom::End(0)).unwrap();
        writeln!(file, r#"{{"type":"response_item","payload":{{"text":"{}"}}}}"#, "x".repeat(40_000)).unwrap();
        assert_eq!(native_model(&path).as_deref(), Some("gpt-6.2-sol"));
    }

    #[test]
    fn native_model_updates_on_appended_switch_and_completed_partial_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("switch.jsonl");
        let mut file = std::fs::OpenOptions::new().create(true).write(true).open(&path).unwrap();
        writeln!(file, r#"{{"type":"turn_context","payload":{{"model":"gpt-6.2-sol"}}}}"#).unwrap();
        assert_eq!(native_model(&path).as_deref(), Some("gpt-6.2-sol"));

        // Partial line stays at the prior complete newline boundary until completed.
        write!(file, r#"{{"type":"turn_context","payload":{{"mod"#).unwrap();
        assert_eq!(native_model(&path).as_deref(), Some("gpt-6.2-sol"));

        writeln!(file, r#"el":"gpt-6.3-astra"}}}}"#).unwrap();
        assert_eq!(native_model(&path).as_deref(), Some("gpt-6.3-astra"));

        writeln!(file, r#"{{"type":"token_usage_record","payload":{{"model":"gpt-6.4-nova"}}}}"#).unwrap();
        assert_eq!(native_model(&path).as_deref(), Some("gpt-6.4-nova"));
    }

    #[test]
    fn native_model_resets_on_truncation_and_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reset.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"turn_context","payload":{"model":"gpt-6.2-sol"}}"#, "\n",
                r#"{"type":"turn_context","payload":{"model":"gpt-6.3-astra"}}"#, "\n",
            ),
        ).unwrap();
        assert_eq!(native_model(&path).as_deref(), Some("gpt-6.3-astra"));

        // Shrink back to only the first line.
        std::fs::write(&path, "{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-6.2-sol\"}}\n").unwrap();
        assert_eq!(native_model(&path).as_deref(), Some("gpt-6.2-sol"));

        // Replace with a new file (new identity) containing a longer log.
        let replacement = dir.path().join("replacement.jsonl");
        std::fs::write(
            &replacement,
            concat!(
                r#"{"type":"turn_context","payload":{"model":"gpt-6.5-vega"}}"#, "\n",
                r#"{"type":"response_item","payload":{"text":"padding-longer-than-before-1234567890"}}"#, "\n",
            ),
        ).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(native_model(&path).as_deref(), Some("gpt-6.5-vega"));
    }

    #[test]
    fn transcript_path_caches_hits_and_re_resolves_after_move() {
        let dir = tempfile::tempdir().unwrap();
        let id = "01990000-0000-7000-8000-000000000099";
        let sessions = dir.path().join("sessions/2026/12/27");
        let archived = dir.path().join("archived_sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archived).unwrap();
        let active = sessions.join(format!("rollout-test-{id}.jsonl"));
        let moved = archived.join(format!("rollout-test-{id}.jsonl"));
        std::fs::write(&active, "").unwrap();
        assert_eq!(transcript_path(dir.path(), id, None), Some(active.clone()));

        std::fs::rename(&active, &moved).unwrap();
        assert_eq!(transcript_path(dir.path(), id, None), Some(moved));
    }
}
