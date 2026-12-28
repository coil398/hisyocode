use super::*;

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

pub(in crate::agent) fn start_claude(
    params: StartParams,
    events: Sender<AgentEvent>,
    branch_title: Option<&str>,
    resume_at: Option<&str>,
) -> Result<Box<dyn Live>, AgentError> {
    let home = crate::sys::home_dir();
    let profile = crate::providers::account_profiles::selected(&home, &params.location, "claude", params.account_profile.as_deref())?;
    let endpoint = crate::mcp_selection::agent_endpoint(&params);
    let mut mcp = crate::mcp_selection::claude_launch(
        &home, &params.location, &params.cwd, profile.as_ref().map(|profile| profile.host.as_path()),
        endpoint.as_ref(),
    )?;
    let auto_compact = crate::ui_prefs::load(&home).claude_auto_compact;
    add_auto_compact_arg(&mut mcp.args, auto_compact);
    let spec = launch_spec(&params, resume_at, &mcp, profile.as_ref(), HostOs::current())?;
    if let Some(profile) = &profile {
        use crate::providers::provider_status::{cached_account_status, AuthState};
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
    pub(super) previous_assistant: Option<String>,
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
    let projects = match crate::providers::account_profiles::selected(home, location, "claude", profile).map_err(|err| err.to_string())? {
        Some(profile) => profile.host.join("projects"),
        None => crate::providers::provider_paths::ProviderPaths::resolve(home, location)
            .map_err(|err| err.to_string())?.claude().join("projects"),
    };
    let normalized = cwd.map(|cwd| {
        super::super::location::location_cwd(&cwd.to_string_lossy(), location, HostOs::current())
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

pub(super) fn last_effort(bytes: &[u8], partial_head: bool) -> Option<String> {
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

pub(in crate::agent) fn rewind_claude(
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

pub(super) fn start_live(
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
        keep_undelivered: false,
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

pub(super) fn launch_spec(
    params: &StartParams,
    resume_at: Option<&str>,
    mcp: &crate::mcp_selection::ClaudeLaunch,
    profile: Option<&crate::providers::account_profiles::ProfilePaths>,
    host: HostOs,
) -> Result<super::super::location::LaunchSpec, AgentError> {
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
                args[idx + 1] = super::super::location::location_cwd(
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
    let cwd = super::super::location::location_cwd(&params.cwd.to_string_lossy(), &params.location, host)
        .map_err(|err| AgentError::Io {
            message: err.to_string(),
        })?;
    let mut env = super::super::location::agent_env(&params.location).map_err(|err| AgentError::Io { message: err.to_string() })?;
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
    if let Some((path, mut prefix)) = crate::providers::provider_login::native_cli("claude") {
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

pub(super) fn permission_wire(mode: &PermissionMode) -> &'static str {
    permission_flag(mode).unwrap_or("default")
}

/// Claude can leave auto mode by itself mid-turn and only says so in a
/// status line. Put the chosen mode back once so the thread keeps the
/// mode the user picked; a second drop in the same turn is left alone.
pub(super) fn restore_permission(value: &Value, proc: &ChildProc, state: &Arc<Mutex<LiveState>>) {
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

pub fn permission_flag(mode: &PermissionMode) -> Option<&'static str> {
    match mode {
        PermissionMode::Supervised | PermissionMode::AutoReview => None,
        PermissionMode::AutoEdits => Some("acceptEdits"),
        PermissionMode::Auto => Some("auto"),
        PermissionMode::FullAccess => Some("bypassPermissions"),
    }
}

pub(super) fn user_message(text: &str) -> Value {
    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{"type": "text", "text": text}]
        }
    })
}

pub(super) fn user_prompt(parts: &[super::super::PromptPart]) -> Result<(Value, String), AgentError> {
    let mut content = Vec::new();
    let mut text = String::new();
    for part in parts {
        match part {
            super::super::PromptPart::Text(value) => {
                text.push_str(value);
                content.push(json!({"type": "text", "text": value}));
            }
            super::super::PromptPart::LocalImage { path } => {
                let (media_type, data) = super::super::prompt::encode_image(path)?;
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

pub(super) fn find_in_path(name: &str) -> Option<PathBuf> {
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

pub(super) fn version_of(path: &std::path::Path) -> Result<String, String> {
    version_of_args(path, &[])
}

pub(super) fn version_of_args(path: &std::path::Path, prefix: &[String]) -> Result<String, String> {
    crate::providers::provider_probe::cached_version(path, prefix, || run_version(path, prefix))
}

pub(super) fn run_version(path: &std::path::Path, prefix: &[String]) -> Result<String, String> {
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
