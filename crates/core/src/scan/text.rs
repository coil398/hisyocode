use super::*;

#[derive(Default)]
pub(super) struct Extracted {
    pub(super) text: String,
    pub(super) reasoning: String,
    pub(super) images: Vec<String>,
    pub(super) role: Option<&'static str>,
    pub(super) tool_names: Option<Vec<String>>,
    /// The text includes a note written between tool calls, so the work goes on.
    pub(super) note: bool,
}

pub(super) fn walk_blocks(arr: &[Value], out: &mut Extracted) {
    for b in arr {
        let typ = b.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if typ == "tool_result" {
            out.role = Some("tool");
        }
        if typ == "tool_use" || typ == "function_call" {
            out.role = Some("tool");
            if let Some(n) = b.get("name").and_then(|x| x.as_str()) {
                if let Some(names) = out.tool_names.as_mut() {
                    names.push(n.to_owned());
                } else {
                    push_text(&mut out.text, n);
                }
            }
        }
        // Claude Code keeps the notes it writes to the user between tool calls as thinking blocks
        // with text. Its actual reasoning is saved empty.
        if typ == "thinking" && out.tool_names.is_some() {
            if let Some(t) = b.get("thinking").and_then(|x| x.as_str()) {
                push_text(&mut out.text, t);
                out.note = true;
            }
            continue;
        }
        if typ == "thinking"
            || typ == "reasoning"
            || typ == "reasoning_text"
            || typ == "summary_text"
            || typ == "redacted_thinking"
        {
            if typ == "redacted_thinking" {
                push_text(&mut out.reasoning, "伏せられている");
            }
            if let Some(t) = b
                .get("thinking")
                .or(b.get("text"))
                .or(b.get("content"))
                .and_then(|x| x.as_str())
            {
                push_text(&mut out.reasoning, t);
            } else if let Some(arr) = b
                .get("thinking")
                .or(b.get("content"))
                .or(b.get("summary"))
                .and_then(|x| x.as_array())
            {
                walk_blocks(arr, out);
            }
            continue;
        }
        if let Some(t) = b
            .get("text")
            .or(b.get("input_text"))
            .or(b.get("output_text"))
            .and_then(|x| x.as_str())
        {
            push_text(&mut out.text, t);
        }
        collect_image(b, &mut out.images);
    }
}

pub(super) fn collect_image(b: &Value, images: &mut Vec<String>) {
    if images.len() >= 8 {
        return;
    }
    if let Some(s) = b.get("image_url").and_then(|x| x.as_str()) {
        images.push(s.to_string());
        return;
    }
    if let Some(s) = b.pointer("/image_url/url").and_then(|x| x.as_str()) {
        images.push(s.to_string());
        return;
    }
    if let Some(src) = b.get("source") {
        if let Some(url) = src.get("url").or(src.get("path")).and_then(|x| x.as_str()) {
            images.push(url.to_string());
            return;
        }
        if let Some(data) = src.get("data").and_then(|x| x.as_str()) {
            if data.len() < 1_500_000 {
                let media = src.get("media_type").and_then(|x| x.as_str()).unwrap_or("image/png");
                images.push(format!("data:{media};base64,{data}"));
            }
            return;
        }
    }
    if let Some(s) = b.get("url").or(b.get("path")).or(b.get("file")).and_then(|x| x.as_str()) {
        let l = s.to_ascii_lowercase();
        if l.starts_with("data:image")
            || l.starts_with("file:")
            || l.starts_with('/')
            || l.ends_with(".png")
            || l.ends_with(".jpg")
            || l.ends_with(".jpeg")
            || l.ends_with(".webp")
            || l.ends_with(".gif")
        {
            images.push(s.to_string());
        }
    }
}

pub(super) fn push_text(dst: &mut String, s: &str) {
    let s = s.trim();
    if s.is_empty() {
        return;
    }
    if dst == s || dst.ends_with(s) {
        return;
    }
    if s.starts_with(dst.as_str()) && !dst.is_empty() {
        dst.clear();
        dst.push_str(s);
        return;
    }
    if !dst.is_empty() {
        dst.push('\n');
    }
    dst.push_str(s);
}

/// Claude が発話に混ぜる、ログで識別できる通知。
pub fn injected_user_turn(text: &str) -> Option<&'static str> {
    let text = text.trim_start();
    if text.starts_with("<task-notification>") {
        let status = text.split_once("<status>").and_then(|(_, rest)| rest.split_once("</status>"))
            .map(|(status, _)| status.trim());
        return Some(match status {
            Some("completed") => "バックグラウンドの作業が完了",
            Some("failed") => "バックグラウンドの作業が失敗",
            Some("stopped") => "バックグラウンドの作業を停止",
            _ => "バックグラウンドの通知",
        });
    }
    if text.starts_with("<local-command-") || text.starts_with("<command-name>") {
        return Some("ローカルコマンド");
    }
    if (text.starts_with("<system-reminder>") || text.starts_with("<system_reminder>"))
        && strip_wrapper(text).is_empty()
    {
        return Some("システムからの通知");
    }
    None
}

pub fn decode_message_entities(text: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    let mut rest = text;
    let mut decoded = String::new();
    while let Some(amp) = rest.find('&') {
        let after = &rest[amp + 1..];
        let entity = after.as_bytes().iter().take(13).position(|byte| *byte == b';').and_then(|end| {
            let name = &after[..end];
            let character = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => name.strip_prefix('#').and_then(|number| {
                    if let Some(hex) = number.strip_prefix(['x', 'X']) {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        number.parse().ok()
                    }
                }).filter(|number| *number != 0).and_then(char::from_u32),
            }?;
            Some((end + 1, character))
        });
        if let Some((len, character)) = entity {
            decoded.push_str(&rest[..amp]);
            decoded.push(character);
            rest = &after[len..];
        } else {
            decoded.push_str(&rest[..=amp]);
            rest = after;
        }
    }
    if rest.len() == text.len() {
        Cow::Borrowed(text)
    } else {
        decoded.push_str(rest);
        Cow::Owned(decoded)
    }
}

pub(super) fn strip_wrapper(raw: &str) -> String {
    let mut t = raw.trim().to_string();
    for (open, close) in [
        ("<environment_context>", "</environment_context>"),
        ("<hisyocode_project>", "</hisyocode_project>"),
        ("<hisyocode_plan_mode>", "</hisyocode_plan_mode>"),
        ("<hisyocode_handoff>", "</hisyocode_handoff>"),
        ("<skills_instructions>", "</skills_instructions>"),
        ("<permissions instructions>", "</permissions instructions>"),
        ("<permissions_instructions>", "</permissions_instructions>"),
        ("<system-reminder>", "</system-reminder>"),
        ("<system_reminder>", "</system_reminder>"),
        ("<recommended_plugins>", "</recommended_plugins>"),
        ("<developer_instructions>", "</developer_instructions>"),
        ("<user_instructions>", "</user_instructions>"),
        ("<agent_skills>", "</agent_skills>"),
        ("<available_skills>", "</available_skills>"),
        ("<role-instructions>", "</role-instructions>"),
        ("<role_instructions>", "</role_instructions>"),
    ] {
        loop {
            let Some(a) = t.find(open) else { break };
            if let Some(b) = t[a..].find(close) {
                t.replace_range(a..a + b + close.len(), " ");
            } else {
                t.replace_range(a.., "");
                break;
            }
        }
    }
    t = t.trim().to_string();
    // <task>…</task> は中身がユーザー文なのでタグだけ消す（閉じ忘れ・前後の引用符でも効く）
    t = t.replace("<task>", " ").replace("</task>", " ");
    t = t.trim().to_string();
    if let (Some(a), Some(b)) = (t.find("<user_query>"), t.find("</user_query>")) {
        let inner_start = a + "<user_query>".len();
        if inner_start <= b {
            t = t[inner_start..b].trim().to_string();
        }
    }
    t.lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

pub(super) enum GoalCmd {
    Set(String),
    Clear,
    Status(crate::session::GoalStatus),
}

pub(super) fn parse_goal_cmd(text: &str, codex: bool) -> Option<GoalCmd> {
    let t = text.trim();
    let rest = t.strip_prefix("/goal").filter(|rest| rest.starts_with(char::is_whitespace))
        .or_else(|| t.strip_prefix("goal ")).map(str::trim)?;
    if rest.is_empty() {
        return None;
    }
    let low = rest.to_ascii_lowercase();
    match low.as_str() {
        "pause" if codex => return Some(GoalCmd::Status(crate::session::GoalStatus::Paused)),
        "pause" => return Some(GoalCmd::Clear),
        "resume" if codex => return Some(GoalCmd::Status(crate::session::GoalStatus::Active)),
        _ => {}
    }
    if matches!(low.as_str(), "clear" | "stop" | "off" | "reset" | "none" | "cancel") {
        return Some(GoalCmd::Clear);
    }
    if let Some(s) = rest.strip_prefix("edit ") {
        let s = s.trim();
        if !s.is_empty() {
            return Some(GoalCmd::Set(s.to_string()));
        }
    }
    Some(GoalCmd::Set(rest.to_string()))
}

pub(super) fn extract_permit(v: &Value) -> Option<Permit> {
    let inner = v
        .pointer("/payload/type")
        .or(v.get("type"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let subtype = v
        .get("subtype")
        .or(v.pointer("/payload/subtype"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let kind = if inner == "exec_approval_request" || inner.contains("exec_approval") {
        "exec"
    } else if inner == "apply_patch_approval_request" || inner.contains("patch_approval") {
        "patch"
    } else if inner == "request_permissions"
        || inner == "request_permission"
        || inner == "permission"
        || inner == "permission_prompt"
        || subtype.contains("permission")
    {
        "perm"
    } else if inner == "request_user_input" {
        "input"
    } else if inner.contains("approval") && !inner.contains("review") {
        "exec"
    } else {
        return None;
    };
    let payload = v.get("payload").unwrap_or(v);
    let cmd = join_cmd(payload.get("command").or(payload.get("cmd")));
    let reason = payload
        .get("reason")
        .or(payload.get("prompt"))
        .or(payload.get("message"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let title = if !cmd.is_empty() {
        clip(&cmd, 80)
    } else if !reason.is_empty() {
        clip(&reason, 80)
    } else {
        "承認".into()
    };
    let detail = if !reason.is_empty() && reason != title {
        clip(&reason, 400)
    } else {
        clip(&cmd, 400)
    };
    let call_id = payload
        .get("call_id")
        .or(payload.get("callId"))
        .or(payload.get("id"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    Some(Permit {
        kind: kind.into(),
        title,
        detail,
        call_id,
    })
}

pub(super) fn clears_permit(v: &Value) -> bool {
    let inner = v
        .pointer("/payload/type")
        .or(v.get("type"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    matches!(
        inner,
        "exec_command_begin"
            | "patch_apply_begin"
            | "task_complete"
            | "turn_complete"
            | "agent_message"
            | "user_message"
            | "exec_approval"
            | "apply_patch_approval"
    ) || inner == "user"
        || inner == "assistant"
}

pub(super) fn join_cmd(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.trim().to_string();
    }
    if let Some(arr) = v.as_array() {
        return arr
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join(" ");
    }
    String::new()
}

pub(super) fn extract_thread_goal(v: &Value) -> Option<Option<crate::session::ThreadGoal>> {
    let has_type = |kind| v.get("type").and_then(Value::as_str) == Some(kind)
        || v.pointer("/payload/type").and_then(Value::as_str) == Some(kind);
    if has_type("thread_goal_cleared") {
        return Some(None);
    }
    if has_type("thread_goal_updated") {
        let mut goal = v.pointer("/payload/goal").or(v.get("goal"))?.clone();
        if let Some(fields) = goal.as_object_mut() {
            fields.entry("status").or_insert_with(|| Value::String("active".into()));
        }
        return serde_json::from_value(goal).ok().map(Some);
    }
    None
}

pub(super) fn goal_display_name(goal: &crate::session::ThreadGoal) -> String {
    use crate::session::GoalStatus::*;
    let objective = goal.objective.trim();
    match goal.status {
        Active => objective.to_string(),
        Complete => format!("完了 · {objective}"),
        Paused | Blocked | UsageLimited | BudgetLimited => format!("停止 · {objective}"),
    }
}

pub(super) fn extract_goal(v: &Value) -> Option<String> {
    for key in ["/goal", "/payload/goal", "/message/goal", "/goalCondition", "/payload/goalCondition"] {
        if let Some(s) = v.pointer(key).and_then(|x| x.as_str()) {
            let s = s.trim();
            if !s.is_empty() && s.len() < 2000 {
                return Some(s.to_string());
            }
        }
        if let Some(s) = v.pointer(&format!("{key}/objective")).and_then(|x| x.as_str()) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

pub(super) fn human_text(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.contains("Codex agent history added") || t.contains("untrusted evidence") {
        return String::new();
    }
    if t.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            let inner = v
                .get("rationale")
                .or(v.get("message"))
                .or(v.get("text"))
                .or(v.get("summary"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            return human_text(inner);
        }
        return t.to_string();
    }
    t.to_string()
}

pub(super) fn looks_like_year(s: &str) -> bool {
    s.len() == 4 && s.chars().all(|c| c.is_ascii_digit())
}

pub(super) fn message_role(v: &Value) -> Option<&'static str> {
    let su = v
        .pointer("/params/update/sessionUpdate")
        .or(v.pointer("/update/sessionUpdate"))
        .or(v.get("sessionUpdate"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    if !su.is_empty() {
        if su.contains("user_message") {
            return Some("user");
        }
        if su.contains("agent_message") || su.contains("assistant_message") {
            return Some("assistant");
        }
        if su.contains("thought") || su.contains("reason") {
            return Some("reasoning");
        }
        if su.contains("tool") {
            return Some("tool");
        }
    }
    let typ = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
    match typ {
        "user" | "human" | "user_message" | "user_input" => Some("user"),
        "assistant" | "agent_message" => Some("assistant"),
        "tool" | "tool_use" | "tool_result" | "function_call" => Some("tool"),
        "event_msg" => {
            let k = v.pointer("/payload/type").and_then(|x| x.as_str()).unwrap_or("");
            if k == "agent_message"
                || k == "assistant_message"
                || k == "agent_message_delta"
                || k == "agent_output"
            {
                Some("assistant")
            } else if k == "user_message" || k == "user_input" || k == "task_user_message" {
                Some("user")
            } else if k.contains("reason") || k == "thinking" || k.contains("reasoning") {
                Some("reasoning")
            } else {
                None
            }
        }
        "item.completed" | "item.started" | "item.updated" | "thread.item.completed" => {
            let k = v
                .pointer("/item/type")
                .or(v.pointer("/payload/item/type"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if k.contains("reason") || k == "thinking" {
                Some("reasoning")
            } else if k.contains("agent_message") || k.contains("assistant") || k == "message" {
                match v
                    .pointer("/item/role")
                    .or(v.pointer("/payload/item/role"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("assistant")
                {
                    "user" | "human" => Some("user"),
                    "tool" => Some("tool"),
                    _ => Some("assistant"),
                }
            } else if k.contains("tool") || k.contains("command") || k == "file_change" {
                Some("tool")
            } else {
                None
            }
        }
        "response_item" => {
            let k = v.pointer("/payload/type").and_then(|x| x.as_str()).unwrap_or("");
            if k == "reasoning" || k.contains("reason") {
                return Some("reasoning");
            }
            if k == "function_call" || k == "custom_tool_call" || k == "tool_use" {
                return Some("tool");
            }
            if k != "message" && k != "input_message" {
                return match v.pointer("/payload/role").and_then(|x| x.as_str()).unwrap_or("") {
                    "user" | "human" => Some("user"),
                    "assistant" => Some("assistant"),
                    _ => None,
                };
            }
            match v.pointer("/payload/role").and_then(|x| x.as_str()).unwrap_or("") {
                "user" | "human" => Some("user"),
                "assistant" => Some("assistant"),
                "tool" => Some("tool"),
                _ => None,
            }
        }
        _ => match v
            .pointer("/message/role")
            .or(v.get("role"))
            .or(v.pointer("/payload/role"))
            .and_then(|x| x.as_str())
        {
            Some("user") | Some("human") => Some("user"),
            Some("assistant") => Some("assistant"),
            Some("tool") => Some("tool"),
            _ => None,
        },
    }
}

pub(crate) fn parse_time(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Some(n) = v.as_u64() {
        return Some(if n < 1_000_000_000_000 { n * 1000 } else { n });
    }
    if let Some(n) = v.as_i64() {
        let u = n.max(0) as u64;
        return Some(if u < 1_000_000_000_000 { u * 1000 } else { u });
    }
    v.as_str().and_then(datetime_ms)
}

pub(crate) fn datetime_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.len() < 19 || !s.is_ascii() {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let tail = s.get(19..).unwrap_or("");
    let (millis, tz) = if let Some(after_dot) = tail.strip_prefix('.') {
        let digits = after_dot
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let fraction = &after_dot[..digits];
        let ms = fraction
            .bytes()
            .take(3)
            .zip([100, 10, 1])
            .map(|(digit, weight)| u64::from(digit - b'0') * weight)
            .sum::<u64>();
        (ms, &after_dot[digits..])
    } else {
        (0, tail)
    };
    let offset_secs = parse_tz_offset_secs(tz)?;
    let utc_secs = days * 86400 + hour * 3600 + min * 60 + sec - offset_secs;
    let seconds = u64::try_from(utc_secs).ok()?;
    seconds.checked_mul(1000)?.checked_add(millis)
}

fn parse_tz_offset_secs(tz: &str) -> Option<i64> {
    let tz = tz.trim();
    if tz.is_empty() || tz.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let sign = if tz.starts_with('+') {
        1i64
    } else if tz.starts_with('-') {
        -1i64
    } else {
        return None;
    };
    let rest = &tz[1..];
    let (hh, mm) = if let Some((h, m)) = rest.split_once(':') {
        (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
    } else if rest.len() == 4 {
        (rest[0..2].parse::<i64>().ok()?, rest[2..4].parse::<i64>().ok()?)
    } else if rest.len() == 2 {
        (rest.parse::<i64>().ok()?, 0)
    } else {
        return None;
    };
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(sign * (hh * 3600 + mm * 60))
}

pub(crate) fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub(super) fn infer_cwd(path: &Path) -> String {
    let s = path.to_string_lossy();
    if let Some(rest) = s.split("/sessions/").nth(1) {
        let slug = rest.split('/').next().unwrap_or("");
        if slug.contains('%') {
            return urlencoding_decode(slug);
        }
    }
    if let Some(rest) = s.split("/projects/").nth(1) {
        let slug = rest.split('/').next().unwrap_or("");
        return slug.trim_start_matches('-').replace('-', "/");
    }
    path.file_stem()
        .map(|s| s.to_string_lossy().into())
        .unwrap_or_default()
}

pub(super) fn urlencoding_decode(s: &str) -> String {
    fn hexval(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hexval(b[i + 1]), hexval(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn heartbeat_from(times: &[u64], now: u128) -> Vec<f64> {
    let mut buckets = vec![0.08_f64; 12];
    let window = 12 * 60 * 1000u128;
    for &at in times {
        let delta = now.saturating_sub(at as u128);
        if delta > window {
            continue;
        }
        let i = 11usize.saturating_sub((delta / 60_000) as usize);
        buckets[i] = (buckets[i] + 0.22).min(1.0);
    }
    buckets
}

pub(super) fn pulse_heartbeat(hb: &mut Vec<f64>, last_beat: u64, now: u128) {
    if hb.len() != 12 {
        *hb = vec![0.08; 12];
    }
    let age = now.saturating_sub(last_beat as u128);
    let peak = if age < 10_000 {
        0.98
    } else if age < RUNNING_MS {
        0.62
    } else if age < 3 * 60 * 1000 {
        0.28
    } else {
        0.08
    };
    for v in hb.iter_mut() {
        *v = (*v * 0.9).max(0.08);
    }
    if let Some(last) = hb.last_mut() {
        *last = (*last).max(peak);
    }
}

pub(super) fn usable_name(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t == "—" || t == "-" {
        return false;
    }
    if looks_like_year(t) {
        return false;
    }
    if looks_like_identity(t) {
        return false;
    }
    if t.ends_with('-') && t.chars().count() < 14 {
        return false;
    }
    true
}

fn session_label(stem: &str) -> String {
    let s = stem.trim();
    if let Some(i) = s.find("-20") {
        let pre = s[..i].trim_end_matches('-');
        if pre.chars().count() >= 2 && usable_name(pre) {
            return pre.to_string();
        }
    }
    s.chars().take(28).collect()
}

pub(super) fn display_name(title: Option<String>, goal: &str, first: &str, cwd: &str, path: &Path) -> String {
    if let Some(t) = title
        .as_deref()
        .map(str::trim)
        .filter(|t| usable_name(t) && !looks_like_nudge(t) && !looks_like_identity(t))
    {
        return clip(t, 48);
    }
    let g = goal_label(goal);
    if usable_name(&g) && !looks_like_nudge(&g) {
        return clip(&g, 48);
    }
    let task = first.strip_prefix("【runner から委譲された実装者としての実行条件】")
        .and_then(|text| text.split_once("--- runner からの依頼 ---"))
        .map(|(_, task)| task.trim_start().trim_start_matches('#').trim_start())
        .unwrap_or(first);
    let t = clip(task, 48);
    if usable_name(&t) && !looks_like_nudge(&t) && !looks_like_identity(&t) {
        return t;
    }
    if let Some(b) = basename(cwd).filter(|b| usable_name(b) && !looks_like_year(b) && !generic_session_stem(b)) {
        return b;
    }
    if let Some(stem) = path.file_stem() {
        let s = session_label(&stem.to_string_lossy());
        if usable_name(&s) && !generic_session_stem(&s) {
            return s;
        }
    }
    "無題".into()
}

fn goal_label(goal: &str) -> String {
    let t = goal.trim();
    for p in ["完了 · ", "停止 · "] {
        if let Some(r) = t.strip_prefix(p) {
            return r.to_string();
        }
    }
    t.into()
}

fn generic_session_stem(s: &str) -> bool {
    let t = s.trim();
    matches!(t, "rollout" | "session" | "thread" | "agent" | "chat" | "updates")
        || (t.len() >= 8 && t.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
}

pub(super) fn looks_like_identity(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let low = t.to_ascii_lowercase();
    t.starts_with("You are Grok")
        || t.starts_with("You are Claude")
        || t.starts_with("You are Codex")
        || t.contains("You are an interactive")
        || t.contains("Your main goal is to complete the user's request")
        || (t.contains("<user_query>") && t.contains("Grok"))
        || low.contains("<skills_instructions>")
        || low.contains("</skills_instructions>")
        || low.contains("<permissions")
        || low.contains("permissions instructions")
        || low.contains("<recommended_plugins>")
        || low.contains("<system-reminder>")
        || low.contains("<system_reminder>")
        || low.contains("## skills a skill is")
        || (t.starts_with('<') && (low.contains("instruction") || low.contains("skill")))
        // codex/claude 系が最初の user メッセージとして注入する指示ファイル。
        // 先頭がファイル名見出し かつ 注入マーカー同伴のときだけに絞る
        // (「# AGENTS.md を更新して」等の実ユーザー文は残す)
        || ((t.starts_with("# AGENTS.md") || t.starts_with("# CLAUDE.md"))
            && (low.contains("<instructions>") || low.contains("auto-generated")))
        || low.starts_with("<instructions>")
}

pub(super) fn looks_like_nudge(s: &str) -> bool {
    let t = s.trim();
    let n = t.chars().count();
    if n == 0 {
        return true;
    }
    if n > 32 {
        return false;
    }
    [
        "早く",
        "まだか",
        "まだ？",
        "まだ?",
        "続けて",
        "続けろ",
        "急げ",
        "どうなった",
        "進捗",
        "時間の無駄",
        "やれや",
        "待ってる",
        "死んでる",
        "生きてる",
        "進めて",
    ]
    .iter()
    .any(|m| t.contains(m))
}

pub(super) fn basename(path: &str) -> Option<String> {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}

pub(super) fn clip(s: &str, n: usize) -> String {
    let t: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() > n {
        format!("{}…", t.chars().take(n.saturating_sub(1)).collect::<String>())
    } else {
        t
    }
}

/// 会話本文。改行を残し、見出しやコードブロックが壊れるのを防ぐ。
pub(super) fn clip_body(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() > n {
        format!("{}…", t.chars().take(n.saturating_sub(1)).collect::<String>())
    } else {
        t.to_string()
    }
}

pub(super) fn hash(s: &str) -> String {
    let mut h: u32 = 2166136261;
    for b in s.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    format!("{h:x}")
}

pub(super) fn clip_reason(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() > n {
        format!("{}…", t.chars().take(n.saturating_sub(1)).collect::<String>())
    } else {
        t.into()
    }
}
