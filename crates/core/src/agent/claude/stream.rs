use super::*;

pub(super) fn write_background_tasks(proc: &ChildProc, state: &mut LiveState, tool_use_id: &str) {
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

pub(super) fn interrupt_request(request_id: &str, cancel_queued: bool) -> Value {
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
pub(super) fn handle_command_lifecycle(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
    let (Some(uuid), Some(phase)) = (value["command_uuid"].as_str(), value["state"].as_str()) else {
        return;
    };
    let mut st = lock(state);
    st.lifecycle = true;
    if matches!(phase, "started" | "completed" | "cancelled") {
        st.waiting_prompts.remove(uuid);
        if let Some(turn) = st.turn.as_mut().filter(|turn| turn.uuid == uuid) {
            turn.taken = true;
            return;
        }
    }
    if phase != "started" {
        return;
    }
    let Some(position) = st.queued_turns.iter().position(|turn| turn.uuid == uuid) else {
        return;
    };
    let Some(mut taken) = st.queued_turns.remove(position) else { return };
    taken.taken = true;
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

pub(super) fn write_json(proc: &ChildProc, value: &Value) -> Result<(), AgentError> {
    let line = serde_json::to_string(value).map_err(|err| AgentError::Protocol {
        message: err.to_string(),
    })?;
    proc.write_line(&line)
}

pub(super) fn next_control_id(state: &Arc<Mutex<LiveState>>) -> String {
    let n = lock(state).next_control.fetch_add(1, Ordering::Relaxed);
    format!("hisyocode-{n}")
}

pub(super) fn pump(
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
                        publish_undelivered(st.queued_turns.drain(..), &events, UNDELIVERED_ON_EXIT);
                        st.auth_failed = false;
                    } else if !st.keep_undelivered {
                        // Say so inside the turn being stopped: a turn of its own would read as the
                        // thread's last result.
                        if !st.started { st.publish_turn(&events); }
                        let open = st.turn.as_ref().map(|turn| turn.id.clone());
                        for turn in st.take_undelivered() {
                            if open.as_ref() != Some(&turn.id) {
                                turn.publish_user(open.as_ref().unwrap_or(&turn.id), &events);
                            }
                            let _ = events.send(AgentEvent::Error { message: UNDELIVERED_ON_STOP.into(), fatal: false });
                        }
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

pub(super) fn handle_line(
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

pub(super) fn emit_mapped(mapped: Mapped, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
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
pub(super) enum Mapped {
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

pub(super) fn hook_event(value: &Value, subtype: &str, state: &LiveState) -> Option<AgentEvent> {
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

pub(super) fn emit_hook_contexts(value: &Value, state: &LiveState, events: &Sender<AgentEvent>) {
    let turn_id = state.turn.as_ref().map_or("", |turn| turn.id.as_str());
    let id = value["uuid"].as_str().unwrap_or("");
    for (index, context) in crate::session::session_prompts::claude_hook_contexts(value).into_iter().enumerate() {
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

pub(super) fn track_session(proc: &ChildProc, value: &Value) -> Result<(), AgentError> {
    if value["type"] == "system" && value["subtype"] == "init" {
        if let Some(id) = value["session_id"].as_str() {
            proc.bind_session(id)?;
        }
    }
    Ok(())
}

pub(super) fn handle_system(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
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

pub(super) fn handle_result(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) -> bool {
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
        publish_undelivered(state.queued_turns.drain(..), events, UNDELIVERED_ON_EXIT);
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
    let answered = |uuid: &str| value["user_message_uuids"].as_array()
        .is_some_and(|uuids| uuids.iter().any(|id| id == uuid));
    if value.pointer("/origin/kind").and_then(Value::as_str) == Some("task-notification") && state.lifecycle {
        if let Some(turn) = state.turn.as_mut().filter(|turn| !turn.taken && !answered(&turn.uuid)) {
            // Claude finished its own reply to a background task. The open prompt runs next, in a
            // turn that keeps its usage apart from this reply's.
            let turn_id = std::mem::replace(&mut turn.id, super::next_turn_id());
            let _ = events.send(AgentEvent::TurnCompleted { turn_id, outcome });
            let _ = events.send(AgentEvent::TurnStarted { turn_id: turn.id.clone() });
            let _ = events.send(AgentEvent::Status { status: RunStatus::Running });
            state.auth_failed = false;
            return true;
        }
    }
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
const UNDELIVERED_ON_STOP: &str = "Claude を止めたため、このメッセージは届いていません。もう一度送ってください。";

pub(super) fn publish_undelivered(
    turns: impl IntoIterator<Item = SubmittedTurn>, events: &Sender<AgentEvent>, message: &str,
) {
    for turn in turns {
        for event in turn.prompt.failed_turn(&turn.id, message) {
            let _ = events.send(event);
        }
    }
}

pub(super) fn is_interrupted(subtype: &str, value: &Value) -> bool {
    subtype == "interrupted"
        || value.get("terminal_reason").and_then(Value::as_str) == Some("interrupted")
        || value.get("terminal_reason").and_then(Value::as_str) == Some("aborted_streaming")
        || value.get("result").and_then(Value::as_str) == Some("interrupted")
}

pub(super) fn result_message(value: &Value) -> String {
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

pub(super) fn turn_id_of(value: &Value, state: &Arc<Mutex<LiveState>>) -> String {
    let state = lock(state);
    state.turn.as_ref().map(|turn| turn.id.clone())
        .or_else(|| value["session_id"].as_str().map(str::to_owned))
        .or_else(|| state.native_id.clone())
        .unwrap_or_default()
}

pub(super) fn handle_assistant(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
    if value.get("error").and_then(Value::as_str) == Some("authentication_failed") {
        let mut st = lock(state);
        st.auth_failed = true;
        if let Some(host) = &st.account_host {
            crate::providers::provider_status::invalidate_account_status("claude", &st.command_location, host);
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
    use super::super::FileToolAction;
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

pub(super) fn map_user_tool_result(value: &Value, state: &Arc<Mutex<LiveState>>) -> Mapped {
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
            outcome: failed.then_some(super::super::ItemOutcome::Failed),
        });
        if let Some(preview) = crate::session::conversation_preview::tool_event(&turn_id, &item_id, &block["content"]) {
            events.push(preview);
        }
        let images = crate::session::conversation_image::content_images(&block["content"]);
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

pub(super) fn handle_stream(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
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
