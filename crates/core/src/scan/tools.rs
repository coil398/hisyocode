use super::*;

pub(super) fn i32_value(value: &Value) -> Option<i32> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
        .or_else(|| value.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
        .and_then(|n| i32::try_from(n).ok())
}

pub(crate) fn usable_model(m: &str) -> bool {
    let t = m.trim();
    if t.is_empty() {
        return false;
    }
    let l = t.to_ascii_lowercase();
    !matches!(l.as_str(), "codex" | "gpt" | "claude" | "cursor" | "default" | "unknown" | "auto")
}

pub(super) fn json_model(v: &Value) -> Option<String> {
    const PATHS: &[&str] = &[
        "/payload/model",
        "/payload/info/model",
        "/payload/config/model",
        "/payload/turn_context/model",
        "/item/model",
        "/message/model",
        "/model",
    ];
    for p in PATHS {
        if let Some(m) = v.pointer(p).and_then(|x| x.as_str()) {
            if usable_model(m) {
                return Some(m.trim().into());
            }
        }
    }
    None
}

pub(super) fn sniff_model(s: &str) -> Option<String> {
    let key = "\"model\"";
    let mut from = 0;
    while let Some(at) = s[from..].find(key) {
        let i = from + at + key.len();
        let rest = s[i..].trim_start();
        if let Some(rest) = rest.strip_prefix(':') {
            let rest = rest.trim_start();
            if let Some(r) = rest.strip_prefix('"') {
                if let Some(end) = r.find('"') {
                    let m = &r[..end];
                    if usable_model(m) {
                        return Some(m.into());
                    }
                }
            }
        }
        from = i;
    }
    None
}

pub(super) fn json_num(v: Option<&Value>) -> u64 {
    let Some(v) = v else {
        return 0;
    };
    v.as_u64()
        .or_else(|| v.as_i64().map(|n| n.max(0) as u64))
        .or_else(|| v.as_f64().filter(|n| n.is_finite()).map(|n| n.max(0.0) as u64))
        .unwrap_or(0)
}

pub(super) fn usage_of(u: &Value) -> TokenUse {
    let input = json_num(
        u.get("input_tokens")
            .or(u.get("inputTokens"))
            .or(u.get("prompt_tokens")),
    );
    let cached = json_num(u.get("cached_input_tokens").or(u.get("cachedInputTokens")))
        + json_num(u.get("cache_read_input_tokens"))
        + json_num(u.get("cache_creation_input_tokens"));
    let output = json_num(
        u.get("output_tokens")
            .or(u.get("outputTokens"))
            .or(u.get("completion_tokens")),
    );
    let reason = json_num(
        u.get("reasoning_output_tokens")
            .or(u.get("reasoning_tokens"))
            .or(u.get("output_reasoning_tokens")),
    );
    let mut t = TokenUse {
        input,
        cached,
        output,
        reason,
        total: json_num(u.get("total_tokens").or(u.get("totalTokens"))),
    };
    t.fill();
    t
}

pub(super) enum Tok {
    Total(TokenUse),
    Delta(TokenUse),
}

pub(super) fn pull_tokens(v: &Value) -> Option<Tok> {
    for p in [
        "/payload/info/total_token_usage",
        "/info/total_token_usage",
        "/payload/total_token_usage",
        "/total_token_usage",
    ] {
        if let Some(u) = v.pointer(p) {
            let t = usage_of(u);
            if t.weight() > 0 {
                return Some(Tok::Total(t));
            }
        }
    }
    for p in [
        "/payload/info/last_token_usage",
        "/info/last_token_usage",
        "/message/usage",
        "/usage",
        "/payload/usage",
        "/item/usage",
        "/params/update/usage",
        "/update/usage",
    ] {
        if let Some(u) = v.pointer(p) {
            let t = usage_of(u);
            if t.weight() > 0 {
                return Some(Tok::Delta(t));
            }
        }
    }
    None
}

pub(super) fn effort_raw(payload: &Value) -> Option<&str> {
    for key in ["effort", "reasoning_effort", "model_reasoning_effort"] {
        if let Some(raw) = payload.get(key).and_then(|x| x.as_str()) {
            let raw = raw.trim();
            if !raw.is_empty() {
                return Some(raw);
            }
        }
    }
    payload
        .pointer("/collaboration_mode/settings/reasoning_effort")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
}

pub(crate) fn parse_effort(raw: &str) -> ReasoningEffort {
    match raw.trim().to_ascii_lowercase().as_str() {
        "minimal" => ReasoningEffort::Minimal,
        "low" => ReasoningEffort::Low,
        "medium" => ReasoningEffort::Medium,
        "high" => ReasoningEffort::High,
        "xhigh" => ReasoningEffort::XHigh,
        _ => ReasoningEffort::Other(raw.trim().to_string()),
    }
}

pub(crate) fn classify_error(message: &str) -> ErrorClass {
    let lower = message.to_ascii_lowercase();
    if lower.contains("usage limit")
        || lower.contains("usage_limit")
        || (lower.contains("hit your") && lower.contains("limit"))
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("429")
        || lower.contains("quota")
    {
        ErrorClass::UsageLimit
    } else if message.is_empty() {
        ErrorClass::Unknown
    } else {
        ErrorClass::Provider
    }
}

pub(super) fn error_text(payload: &Value) -> String {
    if let Some(message) = payload.get("message").and_then(|x| x.as_str()) {
        return message.trim().to_string();
    }
    if let Some(err) = payload.get("error") {
        if let Some(message) = err.as_str() {
            return message.trim().to_string();
        }
        if let Some(message) = err.get("message").and_then(|x| x.as_str()) {
            return message.trim().to_string();
        }
    }
    String::new()
}

pub(super) fn task_error_message(payload: &Value) -> Option<String> {
    let err = payload.get("error")?;
    if err.is_null() {
        return None;
    }
    if let Some(message) = err.as_str() {
        return Some(message.trim().to_string());
    }
    if err.is_object() {
        let message = err.get("message").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        return Some(message);
    }
    None
}

pub(super) fn token_usage_from(usage: &Value) -> TokenUsage {
    TokenUsage {
        input: json_num(usage.get("input_tokens")),
        cached_input: json_num(usage.get("cached_input_tokens")),
        cache_write: json_num(
            usage
                .get("cache_write_input_tokens")
                .or(usage.get("cache_creation_input_tokens")),
        ),
        output: json_num(usage.get("output_tokens")),
        reasoning: json_num(
            usage
                .get("reasoning_output_tokens")
                .or(usage.get("reasoning_tokens")),
        ),
    }
}

pub(super) fn call_id_of(payload: &Value) -> String {
    payload
        .get("call_id")
        .or(payload.get("callId"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

pub(super) fn arg_value(payload: &Value) -> Value {
    match payload.get("arguments").or(payload.get("input")) {
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or(Value::String(text.clone())),
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

pub(super) fn command_context(at: u64, args: Option<&Value>) -> CommandContext {
    CommandContext {
        started_at: (at != 0).then_some(at),
        cwd: args.and_then(|args| args.get("workdir").or_else(|| args.get("cwd")))
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.is_empty())
            .map(|cwd| PathBuf::from(cwd.strip_prefix("file://").unwrap_or(cwd))),
    }
}

pub(super) fn command_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.trim().to_string();
    }
    let command = value.get("command").or(value.get("cmd"));
    if let Some(args) = command.and_then(Value::as_array) {
        if let Ok(command) = shlex::try_join(args.iter().filter_map(Value::as_str)) {
            return command;
        }
    }
    join_cmd(command)
}

pub(super) fn exit_code_of(payload: &Value) -> Option<i32> {
    let value = payload.get("exit_code").or(payload.get("exitCode"))?;
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
        .or_else(|| value.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
        .and_then(|n| i32::try_from(n).ok())
}

pub(super) fn trunc_output(text: &str) -> String {
    if text.chars().count() <= COMMAND_OUTPUT_MAX {
        return text.to_string();
    }
    let mut out: String = text.chars().take(COMMAND_OUTPUT_MAX - 1).collect();
    out.push('…');
    out
}

pub(super) fn plan_steps(args: &Value) -> Vec<PlanStep> {
    let Some(steps) = args
        .get("plan")
        .and_then(|x| x.as_array())
        .or(args.get("todos").and_then(|x| x.as_array()))
        .or(args.get("entries").and_then(|x| x.as_array()))
        .or(args.as_array())
    else {
        return Vec::new();
    };
    steps
        .iter()
        .filter_map(|step| {
            let text = step
                .get("step")
                .or(step.get("text"))
                .or(step.get("content"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return None;
            }
            let status = match step
                .get("status")
                .and_then(|x| x.as_str())
                .unwrap_or("pending")
                .to_ascii_lowercase()
                .as_str()
            {
                "in_progress" | "in-progress" | "inprogress" => PlanStepStatus::InProgress,
                "completed" | "complete" | "done" => PlanStepStatus::Completed,
                _ => PlanStepStatus::Pending,
            };
            Some(PlanStep {
                text: text.to_string(),
                status,
            })
        })
        .collect()
}

pub(super) fn patch_items(payload: &Value) -> Vec<TurnItem> {
    if let Some(changes) = payload.get("changes") {
        let items = file_items(changes);
        if !items.is_empty() {
            return items;
        }
    }
    let text = payload
        .get("input")
        .and_then(|x| x.as_str())
        .or(payload.get("arguments").and_then(|x| x.as_str()))
        .unwrap_or("");
    files_from_apply_patch(text)
}

fn file_items(changes: &Value) -> Vec<TurnItem> {
    let Some(map) = changes.as_object() else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(path, change)| {
            if path.is_empty() {
                return None;
            }
            let (additions, deletions) = change_counts(change);
            Some(TurnItem::FileChange {
                path: PathBuf::from(path),
                additions,
                deletions,
            })
        })
        .collect()
}

fn change_counts(change: &Value) -> (Option<u32>, Option<u32>) {
    if let Some(text) = change.as_str() {
        return counted_diff(text);
    }
    let kind = change.get("type").and_then(|x| x.as_str()).unwrap_or("");
    if kind == "add" {
        return match change.get("content").and_then(|x| x.as_str()) {
            Some(content) => (Some(line_count(content)), Some(0)),
            None => (None, None),
        };
    }
    if kind == "delete" {
        return match change.get("content").and_then(|x| x.as_str()) {
            Some(content) => (Some(0), Some(line_count(content))),
            None => (None, None),
        };
    }
    if let Some(diff) = change
        .get("unified_diff")
        .or(change.get("diff"))
        .or(change.get("patch"))
        .and_then(|x| x.as_str())
    {
        return counted_diff(diff);
    }
    (None, None)
}

fn counted_diff(text: &str) -> (Option<u32>, Option<u32>) {
    if text.is_empty() {
        return (None, None);
    }
    let (additions, deletions) = diff_counts(text);
    (Some(additions), Some(deletions))
}

fn diff_counts(text: &str) -> (u32, u32) {
    let mut additions = 0u32;
    let mut deletions = 0u32;
    for line in text.lines() {
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("***") {
            continue;
        }
        if line.starts_with('+') {
            additions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
    }
    (additions, deletions)
}

pub(super) fn line_count(text: &str) -> u32 {
    if text.is_empty() {
        0
    } else {
        text.lines().count() as u32
    }
}

fn files_from_apply_patch(text: &str) -> Vec<TurnItem> {
    let mut out = Vec::new();
    let mut path = String::new();
    let mut body = String::new();
    for line in text.lines() {
        if let Some(next) = patch_file_header(line) {
            if !path.is_empty() {
                push_patch_file(&path, &body, &mut out);
            }
            path = next;
            body.clear();
            continue;
        }
        if !path.is_empty() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if !path.is_empty() {
        push_patch_file(&path, &body, &mut out);
    }
    out
}

fn patch_file_header(line: &str) -> Option<String> {
    for prefix in ["*** Update File:", "*** Add File:", "*** Delete File:"] {
        if let Some(rest) = line.trim().strip_prefix(prefix) {
            let path = rest.trim();
            if !path.is_empty() {
                return Some(path.to_string());
            }
        }
    }
    None
}

fn push_patch_file(path: &str, body: &str, out: &mut Vec<TurnItem>) {
    if path.is_empty() {
        return;
    }
    let (additions, deletions) = diff_counts(body);
    let (additions, deletions) = if additions == 0 && deletions == 0 {
        (None, None)
    } else {
        (Some(additions), Some(deletions))
    };
    out.push(TurnItem::FileChange {
        path: PathBuf::from(path),
        additions,
        deletions,
    });
}
