use super::*;

pub(super) fn handle_permission(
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

pub(super) fn is_preapproved_hisyocode_tool_call(tool: &Value) -> bool {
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
pub(super) fn is_mcp_tool_request(tool: &Value) -> bool {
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

pub(super) fn has_allow_always(options: &[Value]) -> bool {
    options.iter().any(|option| option.get("kind").and_then(Value::as_str) == Some("allow_always"))
}

/// 「このセッションで許可」を記憶する操作のキー。操作対象を特定できない要求は記憶しない。
pub(super) fn session_allow_key(tool: &Value, is_mcp_tool: bool) -> Option<String> {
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

pub(super) fn auto_approve(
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
pub(super) fn approval_from_tool(id: String, turn_id: String, tool: &Value) -> ApprovalRequest {
    approval_from_permission(id, turn_id, &Value::Null, tool)
}

pub(super) fn approval_from_permission(id: String, turn_id: String, params: &Value, tool: &Value) -> ApprovalRequest {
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
    let diff = tool.get("content").and_then(super::super::approval_diff::from_acp_content);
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

pub(super) fn permission_result(options: &[Value], decision: ApprovalDecision) -> Result<Value, AgentError> {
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
