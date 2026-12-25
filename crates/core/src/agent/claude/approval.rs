use super::*;

pub(super) fn handle_control_request(
    value: &Value,
    proc: &Arc<ChildProc>,
    state: &Arc<Mutex<LiveState>>,
    events: &Sender<AgentEvent>,
) {
    let request_id = match value.get("request_id").and_then(Value::as_str) {
        Some(id) => id.to_string(),
        None => {
            lock(state).unknown.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    let request = value.get("request").cloned().unwrap_or(Value::Null);
    let subtype = request.get("subtype").and_then(Value::as_str).unwrap_or("");
    if subtype != "can_use_tool" {
        // initialize / hook_callback などはセッションが止まらないよう自動応答する。
        let reply = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": {}
            }
        });
        let _ = write_json(proc, &reply);
        return;
    }
    let tool = request
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let tool_use_id = request
        .get("tool_use_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    if let Some((server, name)) = claude_preapproved_hisyocode_tool(tool) {
        let pending = PendingApproval {
            request_id: request_id.clone(), input, suggestions: None, _tool_use_id: None,
            exit_plan: false, questions: None,
        };
        let _ = write_json(proc, &control_response(&pending, ApprovalDecision::Accept));
        crate::dlog::kv("claude-auto-approval", &[("server", server), ("tool", name)]);
        return;
    }
    let reason = ["decision_reason", "description"]
        .iter()
        .find_map(|key| request.get(*key).and_then(Value::as_str))
        .or_else(|| input.get("description").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| bound(text, DETAIL_MAX_BYTES));
    let suggestions = request.get("permission_suggestions").cloned();
    // CLI は承認方法に関係なく AskUserQuestion をここへ回す（dontAsk を除く）。自動で答えず必ず利用者に出す。
    let questions = (tool == ASK_USER_QUESTION).then(|| ask_user_questions(&input)).flatten();
    let approval_id = request_id.clone();
    let turn_id = request
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| lock(state).native_id.clone().unwrap_or_default());
    {
        let mut st = lock(state);
        st.pending.insert(
            approval_id.clone(),
            PendingApproval {
                request_id,
                input: input.clone(),
                suggestions,
                _tool_use_id: tool_use_id.clone(),
                exit_plan: tool == "ExitPlanMode",
                questions: questions
                    .as_ref()
                    .map(|items| items.iter().map(|(text, _)| text.clone()).collect()),
            },
        );
    }
    let is_question = questions.is_some();
    let (kind, detail) = match questions {
        Some(items) => {
            let prompt = items.iter().map(|(text, _)| text.as_str()).collect::<Vec<_>>().join("\n");
            let kind = ApprovalKind::UserInput {
                prompt: bound(&prompt, ITEM_TEXT_MAX_BYTES),
                questions: items.into_iter().map(|(_, question)| question).collect(),
            };
            (kind, String::new())
        }
        None => (approval_kind(tool, &input), approval_detail(tool, &input)),
    };
    let _ = events.send(AgentEvent::Status {
        status: RunStatus::WaitingApproval,
    });
    let _ = events.send(AgentEvent::Approval {
        request: ApprovalRequest {
            id: approval_id,
            turn_id,
            item_id: tool_use_id,
            kind,
            detail: if detail.is_empty() {
                None
            } else {
                Some(detail)
            },
            reason: if is_question { None } else { reason },
            diff: if is_question { None } else { approval_diff::from_tool_input(tool, &input) },
        },
    });
}

pub(super) fn claude_preapproved_hisyocode_tool(tool: &str) -> Option<(&str, &str)> {
    let (server, name) = tool.strip_prefix("mcp__")?.split_once("__")?;
    crate::mcp_selection::is_preapproved_hisyocode_tool(server, name).then_some((server, name))
}

const ASK_USER_QUESTION: &str = "AskUserQuestion";

/// `AskUserQuestion` の入力 `{questions: [{question, header, options: [{label, description}], multiSelect}]}`。
/// id は質問の番号。回答では番号から元の質問文へ戻す。
pub(super) fn ask_user_questions(input: &Value) -> Option<Vec<(String, InputQuestion)>> {
    let items: Vec<_> = input
        .get("questions")?
        .as_array()?
        .iter()
        .enumerate()
        .filter_map(|(index, question)| {
            let text = question.get("question").and_then(Value::as_str)?.to_string();
            let header = question.get("header").and_then(Value::as_str).unwrap_or("");
            let options = question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    Some(InputOption {
                        label: bound(option.get("label").and_then(Value::as_str)?, DETAIL_MAX_BYTES),
                        description: bound(
                            option.get("description").and_then(Value::as_str).unwrap_or(""),
                            DETAIL_MAX_BYTES,
                        ),
                    })
                })
                .collect();
            let input = InputQuestion {
                id: index.to_string(),
                header: bound(header, DETAIL_MAX_BYTES),
                question: bound(&text, ITEM_TEXT_MAX_BYTES),
                options,
                is_secret: false,
                // 選択肢に無い答えも書ける。
                is_other: true,
                multi_select: question.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
            };
            Some((text, input))
        })
        .collect();
    (!items.is_empty()).then_some(items)
}

pub(super) fn question_answers(
    pending: &PendingApproval,
    answers: &std::collections::BTreeMap<String, Vec<String>>,
) -> Vec<(String, String)> {
    let questions = pending.questions.as_deref().unwrap_or_default();
    let mut pairs = Vec::new();
    for (id, values) in answers {
        let values: Vec<&str> = values.iter().map(|value| value.trim()).filter(|value| !value.is_empty()).collect();
        if values.is_empty() {
            continue;
        }
        let question = id.parse::<usize>().ok().and_then(|index| questions.get(index))
            .cloned().unwrap_or_else(|| id.clone());
        pairs.push((question, values.join(", ")));
    }
    pairs
}

/// Agent SDK の回答形。`updatedInput` は元の入力に `answers`（質問文 → ラベル。複数は ", " でつなぐ）を足したもの。
pub(super) fn answers_response(
    pending: &PendingApproval,
    answers: &std::collections::BTreeMap<String, Vec<String>>,
) -> Value {
    let map = question_answers(pending, answers)
        .into_iter().map(|(question, answer)| (question, Value::String(answer))).collect();
    let mut updated = match &pending.input {
        Value::Object(input) => input.clone(),
        _ => serde_json::Map::new(),
    };
    updated.insert("answers".into(), Value::Object(map));
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": pending.request_id,
            "response": { "behavior": "allow", "updatedInput": updated }
        }
    })
}

fn approval_kind(tool: &str, input: &Value) -> ApprovalKind {
    if tool.eq_ignore_ascii_case("Bash") || tool.eq_ignore_ascii_case("BashTool") {
        return ApprovalKind::Command {
            command: input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            cwd: input
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        };
    }
    if matches!(
        tool,
        "Edit" | "Write" | "NotebookEdit" | "MultiEdit" | "StrReplace"
    ) {
        let path = input
            .get("file_path")
            .or_else(|| input.get("path"))
            .and_then(Value::as_str);
        let mut paths = Vec::new();
        if let Some(p) = path {
            paths.push(p.to_string());
        }
        return ApprovalKind::FileChange {
            summary: tool.to_string(),
            paths,
        };
    }
    ApprovalKind::Other {
        summary: tool.to_string(),
    }
}

pub(super) fn control_cancel_id(value: &Value) -> Option<String> {
    value
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            value
                .get("request")
                .and_then(|r| r.get("request_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

pub(super) fn control_response(pending: &PendingApproval, decision: ApprovalDecision) -> Value {
    let (behavior, extra) = match decision {
        ApprovalDecision::Accept => ("allow", json!({ "updatedInput": pending.input.clone() })),
        ApprovalDecision::AcceptForSession => {
            let mut extra = json!({ "updatedInput": pending.input.clone() });
            if let Some(sug) = &pending.suggestions {
                extra["updatedPermissions"] = sug.clone();
            }
            ("allow", extra)
        }
        ApprovalDecision::Decline => ("deny", json!({ "message": "denied by user" })),
        ApprovalDecision::Cancel => (
            "deny",
            json!({ "message": "canceled by user", "interrupt": true }),
        ),
    };
    let mut response = json!({ "behavior": behavior });
    if let Value::Object(map) = extra {
        for (k, v) in map {
            response[k] = v;
        }
    }
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": pending.request_id,
            "response": response
        }
    })
}

pub(super) fn approval_detail(tool: &str, input: &Value) -> String {
    if tool == "ExitPlanMode" {
        if let Some(plan) = input.get("plan").and_then(Value::as_str) {
            return plan.to_owned();
        }
    }
    bound(&summarize_input(input), DETAIL_MAX_BYTES)
}

pub(super) fn summarize_input(input: &Value) -> String {
    if let Some(cmd) = input.get("command").and_then(Value::as_str) {
        return cmd.to_string();
    }
    if let Some(path) = input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(Value::as_str)
    {
        return path.to_string();
    }
    serde_json::to_string(input).unwrap_or_else(|_| "{}".into())
}
