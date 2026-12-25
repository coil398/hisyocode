use super::*;

pub(super) fn pump(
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
pub(super) fn should_process_notification(method: &str, params: &Value, native_id: Option<&str>) -> bool {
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

pub(super) enum Mapped {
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
        .filter_map(|entry| crate::session::session_prompts::recorded_hook_context(&event, entry["text"].as_str()?))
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

pub(super) fn goal_updated(body: &Value) -> Option<AgentEvent> {
    let goal = serde_json::from_value(body.get("goal")?.clone()).ok()?;
    Some(AgentEvent::GoalUpdated { goal })
}

pub(super) fn map_notification(method: &str, params: &Value) -> Mapped {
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
pub(super) fn guardian_protocol_action(mut action: Value) -> Option<Value> {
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

pub(super) fn map_item(params: &Value, phase: ItemPhase) -> Mapped {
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
            contexts.extend(crate::session::session_prompts::codex_hook_contexts(item).enumerate()
                .map(|(index, context)| context.into_event(&turn_id, format!("{item_id}:hook-context:{index}"))));
        }
        return Mapped::Events(contexts);
    }
    let images = if phase == ItemPhase::Completed {
        crate::session::conversation_image::codex_images(item)
    } else {
        Vec::new()
    };
    let (kind, text) = item_kind_text(typ, item);
    let text = if matches!(kind, ItemKind::UserMessage) { super::super::prompt::side_input(&text) } else { &text };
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
        .then(|| crate::session::conversation_preview::tool_event(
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
            title: prompt.and_then(|text| crate::session::titles::from_prompt(text)),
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
    let wrapped = crate::providers::provider_switch::wrap_handoff_prompt("以前の履歴", "続けてください");
    let planned = crate::session::plan_doc::wrap_planning_prompt(&wrapped);
    for prompt in [
        planned.clone(),
        crate::agent_projects::wrap_prompt("共通の指示", &planned),
        crate::session::plan_doc::wrap_planning_prompt(&crate::agent_projects::wrap_prompt("共通の指示", &wrapped)),
    ] {
        let item = serde_json::json!({"content": [{"type": "text", "text": prompt}]});
        assert_eq!(item_kind_text("userMessage", &item), (ItemKind::UserMessage, "続けてください".into()));
    }
}

fn item_kind_text(typ: &str, item: &Value) -> (ItemKind, String) {
    match typ {
        "userMessage" => (
            ItemKind::UserMessage,
            crate::session::titles::strip_prompt_wrappers(&join_user_content(item.get("content"))),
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

pub(super) fn token_usage_from(params: &Value) -> Option<TokenUsage> {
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

pub(super) fn num(value: &Value, key: &str) -> u64 {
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

pub(super) fn rate_limits_from_value(value: &Value) -> Option<RateLimitSnapshot> {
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

pub(super) fn turn_id_of(params: &Value) -> Option<String> {
    params
        .get("turn")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .or_else(|| params.get("turnId").and_then(Value::as_str))
        .map(str::to_string)
}
