use super::*;

pub(super) fn preapproved_hisyocode_tool(params: &Value) -> Option<(&str, &str)> {
    let server = params.get("serverName")?.as_str()?;
    let tool = params.pointer("/_meta/tool_name")?.as_str()?;
    crate::mcp_selection::is_preapproved_hisyocode_tool(server, tool).then_some((server, tool))
}

pub(super) fn is_approval_method(method: &str) -> bool {
    matches!(
        method,
        "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval"
            | "item/tool/requestUserInput"
            | "execCommandApproval"
            | "applyPatchApproval"
    )
}

pub(super) fn approval_request(id: &str, method: &str, params: &Value, changes: Option<&Value>) -> ApprovalRequest {
    let turn_id = params
        .get("turnId")
        .and_then(Value::as_str)
        .or_else(|| params.get("conversationId").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let item_id = params
        .get("itemId")
        .and_then(Value::as_str)
        .or_else(|| params.get("callId").and_then(Value::as_str))
        .map(str::to_string);
    let reason = params.get("reason").and_then(Value::as_str);
    let (kind, detail) = match method {
        "mcpServer/elicitation/request" => {
            let server = params.get("serverName").and_then(Value::as_str).unwrap_or("MCP");
            let tool = params.pointer("/_meta/tool_name").and_then(Value::as_str).unwrap_or("tool");
            let summary = format!("MCP Tool {server} / {tool}");
            let detail = params.pointer("/_meta/tool_params").map(|value| {
                let json = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
                bound(&json, DETAIL_MAX_BYTES)
            });
            (ApprovalKind::Other { summary: bound(&summary, ITEM_TEXT_MAX_BYTES) }, detail)
        }
        "item/commandExecution/requestApproval" | "execCommandApproval" => {
            let command = params
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (
                ApprovalKind::Command { command, cwd },
                reason.map(|s| bound(s, DETAIL_MAX_BYTES)),
            )
        }
        "item/fileChange/requestApproval" => {
            let mut paths = Vec::new();
            if let Some(root) = params.get("grantRoot").and_then(Value::as_str) {
                if !root.is_empty() {
                    paths.push(root.to_string());
                }
            }
            let summary = reason.unwrap_or("file change").to_string();
            (
                ApprovalKind::FileChange {
                    summary: bound(&summary, ITEM_TEXT_MAX_BYTES),
                    paths,
                },
                reason.map(|s| bound(s, DETAIL_MAX_BYTES)),
            )
        }
        "applyPatchApproval" => {
            let paths = file_change_paths(params.get("fileChanges"));
            let summary = reason.unwrap_or("file change").to_string();
            (
                ApprovalKind::FileChange {
                    summary: bound(&summary, ITEM_TEXT_MAX_BYTES),
                    paths,
                },
                reason.map(|s| bound(s, DETAIL_MAX_BYTES)),
            )
        }
        "item/permissions/requestApproval" => {
            let summary = reason.unwrap_or("permissions").to_string();
            (
                ApprovalKind::Permissions {
                    summary: bound(&summary, ITEM_TEXT_MAX_BYTES),
                },
                reason.map(|s| bound(s, DETAIL_MAX_BYTES)),
            )
        }
        "item/tool/requestUserInput" => {
            let prompt = user_input_prompt(params);
            (
                ApprovalKind::UserInput {
                    prompt: bound(&prompt, ITEM_TEXT_MAX_BYTES),
                    questions: parse_user_input_questions(params),
                },
                None,
            )
        }
        other => (
            ApprovalKind::Other {
                summary: bound(other, ITEM_TEXT_MAX_BYTES),
            },
            None,
        ),
    };
    let diff = match method {
        "applyPatchApproval" => params.get("fileChanges").and_then(super::super::approval_diff::from_file_changes),
        "item/fileChange/requestApproval" => changes.and_then(super::super::approval_diff::from_item_changes),
        _ => None,
    };
    // 本文に理由を出す種類では、理由を重ねて出さない。
    let reason = reason
        .filter(|_| matches!(kind, ApprovalKind::Command { .. }))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| bound(text, DETAIL_MAX_BYTES));
    ApprovalRequest {
        id: id.to_string(),
        turn_id,
        item_id,
        kind,
        detail,
        reason,
        diff,
    }
}

fn file_change_paths(changes: Option<&Value>) -> Vec<String> {
    match changes {
        Some(Value::Object(map)) => map.keys().cloned().collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.get("path").and_then(Value::as_str).map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

fn user_input_prompt(params: &Value) -> String {
    let Some(Value::Array(questions)) = params.get("questions") else {
        return "user input".into();
    };
    questions
        .iter()
        .filter_map(|q| q.get("question").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn parse_user_input_questions(params: &Value) -> Vec<crate::agent::InputQuestion> {
    let Some(Value::Array(questions)) = params.get("questions") else {
        return Vec::new();
    };
    questions
        .iter()
        .filter_map(|question| {
            let id = question.get("id").and_then(Value::as_str)?.to_string();
            let header = question
                .get("header")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let text = question
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let options = question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|opt| {
                    Some(crate::agent::InputOption {
                        label: opt.get("label").and_then(Value::as_str)?.to_string(),
                        description: opt
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    })
                })
                .collect();
            Some(crate::agent::InputQuestion {
                id: bound(&id, DETAIL_MAX_BYTES),
                header: bound(&header, DETAIL_MAX_BYTES),
                question: bound(&text, ITEM_TEXT_MAX_BYTES),
                options,
                is_secret: question
                    .get("isSecret")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                is_other: question
                    .get("isOther")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                multi_select: false,
            })
        })
        .collect()
}

/// 公式 `ToolRequestUserInputResponse`: `{ "answers": { "<id>": { "answers": ["…"] } } }`.
pub(super) fn user_input_response(answers: &std::collections::BTreeMap<String, Vec<String>>) -> Value {
    let mut map = serde_json::Map::new();
    for (id, values) in answers {
        map.insert(id.clone(), json!({ "answers": values }));
    }
    json!({ "answers": map })
}

pub(super) fn question_answers(params: &Value, answers: &BTreeMap<String, Vec<String>>) -> Vec<QuestionAnswer> {
    let questions = parse_user_input_questions(params);
    answers
        .iter()
        .filter_map(|(id, values)| {
            let values = values.iter().map(|value| value.trim()).filter(|value| !value.is_empty()).collect::<Vec<_>>();
            if values.is_empty() {
                return None;
            }
            let question = questions.iter().find(|question| question.id == *id);
            let text = question.map_or(id.as_str(), |question| question.question.as_str());
            let answer = if question.is_some_and(|question| question.is_secret) {
                "（伏せました）".to_string()
            } else {
                values.join(", ")
            };
            Some(QuestionAnswer {
                question: bound(text, ITEM_TEXT_MAX_BYTES),
                answer: bound(&answer, ITEM_TEXT_MAX_BYTES),
            })
        })
        .collect()
}

pub(super) fn decision_payload(method: &str, decision: ApprovalDecision, params: &Value) -> Value {
    match method {
        "mcpServer/elicitation/request" => match decision {
            ApprovalDecision::Accept | ApprovalDecision::AcceptForSession => {
                let mut response = json!({"action":"accept"});
                if decision == ApprovalDecision::AcceptForSession
                    && params.pointer("/_meta/persist").and_then(Value::as_array)
                        .is_some_and(|values| values.iter().any(|value| value.as_str() == Some("session"))) {
                    response["_meta"] = json!({"persist":"session"});
                }
                response
            }
            ApprovalDecision::Decline => json!({"action":"decline"}),
            ApprovalDecision::Cancel => json!({"action":"cancel"}),
        },
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({ "decision": modern_decision(decision) })
        }
        "execCommandApproval" | "applyPatchApproval" => {
            json!({ "decision": legacy_decision(decision) })
        }
        "item/permissions/requestApproval" => permissions_payload(decision, params),
        "item/tool/requestUserInput" => user_input_response(&Default::default()),
        _ => json!({ "decision": modern_decision(decision) }),
    }
}

fn modern_decision(decision: ApprovalDecision) -> Value {
    match decision {
        ApprovalDecision::Accept => json!("accept"),
        ApprovalDecision::AcceptForSession => json!("acceptForSession"),
        ApprovalDecision::Decline => json!("decline"),
        ApprovalDecision::Cancel => json!("cancel"),
    }
}

fn legacy_decision(decision: ApprovalDecision) -> Value {
    match decision {
        ApprovalDecision::Accept => json!("approved"),
        ApprovalDecision::AcceptForSession => json!("approved_for_session"),
        ApprovalDecision::Decline => json!({ "denied": { "rejection": "declined" } }),
        ApprovalDecision::Cancel => json!("abort"),
    }
}

fn permissions_payload(decision: ApprovalDecision, params: &Value) -> Value {
    let requested = params.get("permissions").cloned().unwrap_or_else(|| json!({}));
    let scope = match decision {
        ApprovalDecision::AcceptForSession => "session",
        ApprovalDecision::Accept | ApprovalDecision::Decline | ApprovalDecision::Cancel => "turn",
    };
    let permissions = match decision {
        ApprovalDecision::Accept | ApprovalDecision::AcceptForSession => requested,
        ApprovalDecision::Decline | ApprovalDecision::Cancel => json!({}),
    };
    json!({ "permissions": permissions, "scope": scope })
}

pub(super) fn render_id(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}
