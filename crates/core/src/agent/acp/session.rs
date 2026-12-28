use super::*;

pub(super) fn initialize(rpc: &RpcClient, parameterized_models: bool) -> Result<Value, RpcError> {
    let mut capabilities = json!({
        "fs": { "readTextFile": false, "writeTextFile": false },
        "terminal": false
    });
    if parameterized_models {
        // Cursor はこれが無いと、モデルごとに既定の組み合わせを一つだけ返す。
        capabilities["_meta"] = json!({ "parameterizedModelPicker": true });
    }
    let init = rpc.request(
        "initialize",
        json!({
            "protocolVersion": ACP_VERSION,
            "clientCapabilities": capabilities,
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

pub(super) fn can_close(caps: &Value) -> bool {
    caps.pointer("/sessionCapabilities/close").is_some_and(|value| !value.is_null())
}

fn can_resume(caps: &Value) -> bool {
    caps.pointer("/sessionCapabilities/resume").is_some_and(|value| !value.is_null())
}

pub(super) fn session_open_params(cwd: &str) -> Value {
    json!({ "cwd": cwd, "mcpServers": [] })
}

/// hisyocode の MCP を、HTTP の MCP を受けると通知した ACP エージェントへ渡す。
pub(super) fn hisyocode_mcp_server(caps: &Value, params: &StartParams) -> Option<Value> {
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

pub(super) fn handshake(
    rpc: &RpcClient,
    state: &Arc<Mutex<LiveState>>,
    params: &StartParams,
    cwd: &str,
    profile: &AcpProfile,
    events: &Sender<AgentEvent>,
) -> Result<bool, AgentError> {
    let caps = initialize(rpc, profile.id == "cursor").map_err(map_rpc)?;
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
    let model = state.config.current_model_id().unwrap_or_default();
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
pub(super) fn opened_session_id(opened: &Value, resumed: Option<&str>) -> Result<String, AgentError> {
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

pub(super) fn apply_session_options(
    rpc: &RpcClient,
    state: &Arc<Mutex<LiveState>>,
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(), AgentError> {
    let send = |request: Option<super::super::acp_config::OptionRequest>| -> Result<(), AgentError> {
        if let Some(request) = request {
            let response = request.send(rpc, SESSION_TIMEOUT).map_err(map_rpc)?;
            lock(state).config.apply(&request, &response);
        }
        Ok(())
    };
    if let Some(model) = model {
        let (model, options) = lock(state).config.resolve_model(model);
        let request = lock(state).config.request(session_id, Selector::Model, &model)?;
        send(request)?;
        // 項目はモデルごとに違うので、モデルを切り替えた後の一覧から選ぶ。
        for (id, value) in options {
            let request = lock(state).config.model_option_request(session_id, id, value);
            send(request)?;
        }
    }
    if let Some(effort) = effort {
        let request = lock(state).config.request(session_id, Selector::Effort, effort)?;
        send(request)?;
    }
    Ok(())
}

pub(super) fn acp_blocks(parts: &[PromptPart], images: bool) -> Result<Vec<Value>, AgentError> {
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

pub(super) fn planning_blocks(blocks: &[Value]) -> Vec<Value> {
    let mut prompt = blocks.to_vec();
    if let Some(block) = prompt.iter_mut().find(|block| block["type"] == "text") {
        block["text"] = json!(crate::session::plan_doc::wrap_planning_prompt(block["text"].as_str().unwrap_or_default()));
    } else {
        prompt.insert(0, json!({"type": "text", "text": crate::session::plan_doc::wrap_planning_prompt("")}));
    }
    prompt
}

pub(super) fn apply_permission_mode(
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
