use super::*;

/// OpenCode の ACP は使用量を返さないので、ターンの終わりに OpenCode の記録から読んで履歴へ残す。
/// 状態のロックは持たずに呼ぶ。読めたときは次のターンの区切りも返す。
pub(super) fn read_opencode_usage(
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
pub(super) static USAGE_READ_GATE: Mutex<Option<(String, Sender<()>, Receiver<()>)>> = Mutex::new(None);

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

pub(super) fn finish_turn(state: &mut LiveState, events: &Sender<AgentEvent>, outcome: Option<TurnOutcome>) {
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

pub(super) fn emit_user_prompt(events: &Sender<AgentEvent>, turn_id: &str, blocks: &[Value], item_id: String) {
    let text = blocks.iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>().join("\n");
    if !text.is_empty() {
        let text = crate::providers::provider_switch::strip_handoff_prompt(crate::agent_projects::strip_prompt(&text));
        let _ = events.send(AgentEvent::Item {
            turn_id: turn_id.to_owned(), item_id, phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage,
            text: bound(super::super::prompt::side_input(&text), ITEM_TEXT_MAX_BYTES),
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

pub(super) fn pump(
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

pub(super) fn acp_exit_message(code: Option<i32>, reason: Option<&str>) -> String {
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

pub(super) fn handle_update(params: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) {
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
        let images = crate::session::conversation_image::content_images(&update["content"]);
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
    let mut images = crate::session::conversation_image::content_images(&update["content"]);
    if images.is_empty() {
        images = crate::session::conversation_image::content_images(&update["rawOutput"]["content"]);
    }
    if phase == ItemPhase::Completed {
        if let Some(event) = crate::session::conversation_preview::tool_event(&turn_id, &item_id, update) {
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

pub(super) fn location_paths(value: Option<&Value>) -> Option<Vec<String>> {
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
