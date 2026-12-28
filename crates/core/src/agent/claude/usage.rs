use super::*;

pub(crate) fn claude_token_usage(usage: &Value) -> TokenUsage {
    TokenUsage {
        input: num(usage, "input_tokens"),
        cached_input: num(usage, "cache_read_input_tokens"),
        cache_write: num(usage, "cache_creation_input_tokens"),
        output: num(usage, "output_tokens"),
        reasoning: usage
            .get("output_tokens_details")
            .map(|d| num(d, "thinking_tokens"))
            .unwrap_or(0),
    }
}

pub(super) fn claude_reported_context_max(result: &Value) -> Option<u64> {
    let entries = result.get("modelUsage")?.as_object()?;
    entries.values().filter_map(|entry| {
        let entry = entry.as_object()?;
        let max = entry.get("contextWindow")?.as_u64()?;
        (max > 0).then_some(max)
    }).max()
}

pub(super) fn claude_message_context(usage: &Value) -> Option<u64> {
    let sample = usage.get("iterations").and_then(Value::as_array).and_then(|iterations| {
        iterations.iter().rfind(|item| item.get("type").and_then(Value::as_str) == Some("message"))
    }).unwrap_or(usage);
    let input = num(sample, "input_tokens")
        .saturating_add(num(sample, "cache_read_input_tokens"))
        .saturating_add(num(sample, "cache_creation_input_tokens"));
    (input > 0).then(|| input.saturating_add(num(sample, "output_tokens")))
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

const USAGE_REQUEST_PREFIX: &str = "hisyocode-usage-";

pub(super) const CONTEXT_REQUEST_PREFIX: &str = "hisyocode-context-";

const ACCOUNT_REQUEST_PREFIX: &str = "hisyocode-account-";

/// ターン完了後、最初にプラン名を問い合わせてから使用量を取得する。
pub(super) fn request_usage(proc: &Arc<ChildProc>, state: &Arc<Mutex<LiveState>>) {
    let account_request = {
        let mut st = lock(state);
        if st.plan_requested {
            None
        } else {
            st.plan_requested = true;
            let n = st.next_control.fetch_add(1, Ordering::Relaxed);
            Some(json!({
                "type": "control_request",
                "request_id": format!("{ACCOUNT_REQUEST_PREFIX}{n}"),
                "request": {"subtype": "initialize"},
            }))
        }
    };
    if let Some(command) = account_request {
        let _ = write_json(proc, &command);
    }
    let n = lock(state).next_control.fetch_add(1, Ordering::Relaxed);
    let command = json!({
        "type": "control_request",
        "request_id": format!("{USAGE_REQUEST_PREFIX}{n}"),
        "request": {"subtype": "get_usage", "skip_behaviors": true},
    });
    let _ = write_json(proc, &command);
}

/// subscription_type は Max と Ultra を区別しないため、initialize の製品名で表示を補う。
pub(super) fn handle_account_response(value: &Value, state: &Arc<Mutex<LiveState>>) -> bool {
    let is_account = value
        .pointer("/response/request_id")
        .and_then(Value::as_str)
        .is_some_and(|id| id.starts_with(ACCOUNT_REQUEST_PREFIX));
    if !is_account {
        return false;
    }
    if value.pointer("/response/subtype").and_then(Value::as_str) != Some("success") {
        return true;
    }
    if let Some(name) = account_plan_name(value) {
        lock(state).plan_name = Some(name);
    }
    true
}

/// `initialize` の応答から、プラン名として解釈できる製品名を取り出す。
pub(super) fn account_plan_name(value: &Value) -> Option<String> {
    let name = value
        .pointer("/response/response/account/subscriptionType")
        .and_then(Value::as_str)?;
    let name = name.strip_prefix("Claude ").unwrap_or(name);
    crate::usage::plan_label(name).is_some().then(|| name.to_string())
}

/// `get_usage` の応答から (5 時間と週間の枠, モデル別の枠) を作る。
fn usage_windows(response: &Value) -> (Vec<RateWindow>, Vec<RateWindow>) {
    let limits = response.get("rate_limits");
    let mut windows = Vec::new();
    for (key, label) in [("five_hour", "5h"), ("seven_day", "7d")] {
        if let Some(w) = usage_window(limits.and_then(|l| l.get(key)), label) {
            windows.push(w);
        }
    }
    let mut scoped = Vec::new();
    if let Some(items) = limits.and_then(|l| l.get("model_scoped")).and_then(Value::as_array) {
        for item in items {
            let Some(name) = item.get("display_name").and_then(Value::as_str) else {
                continue;
            };
            if let Some(w) = usage_window(Some(item), &format!("{name} 週間")) {
                scoped.push(w);
            }
        }
    }
    (windows, scoped)
}

/// モデルを動かさず `get_usage` だけを問い合わせて枠を取る。
pub(in crate::agent) fn probe_rate_limits(
    location: &Location,
    account: Option<&str>,
) -> Result<Option<RateLimitSnapshot>, &'static str> {
    let home = crate::sys::home_dir();
    let profile = crate::providers::account_profiles::selected(&home, location, "claude", account)
        .map_err(|_| "rate_launch_failed")?;
    let args: Vec<String> = [
        "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
        "--no-session-persistence", "--setting-sources=", "--strict-mcp-config",
    ].map(String::from).into();
    let env = super::super::location::agent_env_cached(location).map_err(|_| "rate_launch_failed")?;
    let (program, args) = if matches!(location, Location::Native) {
        native_claude_command(args)
    } else {
        ("claude".into(), args)
    };
    let cwd = matches!(location, Location::Wsl { .. }).then(|| "/".to_string());
    let mut spec = CommandSpec { program, args, cwd, env };
    if let Some(profile) = &profile {
        profile.configure("claude", location, &mut spec);
    }
    let launch = build_launch(location, &spec, HostOs::current()).map_err(|_| "rate_launch_failed")?;
    let proc = ChildProc::spawn(&launch).map_err(|_| "rate_launch_failed")?;
    let result = probe_over(&proc);
    let _ = proc.stop(STOP_GRACE);
    result
}

fn probe_over(proc: &ChildProc) -> Result<Option<RateLimitSnapshot>, &'static str> {
    let lines = proc.take_lines().ok_or("rate_output_missing")?;
    let requests = [
        json!({"type": "control_request", "request_id": format!("{ACCOUNT_REQUEST_PREFIX}1"),
            "request": {"subtype": "initialize"}}),
        json!({"type": "control_request", "request_id": format!("{USAGE_REQUEST_PREFIX}2"),
            "request": {"subtype": "get_usage", "skip_behaviors": true}}),
    ];
    for request in &requests {
        write_json(proc, request).map_err(|_| "rate_launch_failed")?;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut plan = None;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        let line = match lines.recv_timeout(wait) {
            Ok(ProcLine::Line(line)) => line,
            Ok(ProcLine::Oversize { .. }) => continue,
            Ok(ProcLine::Closed { .. }) | Err(_) => return Err("rate_output_missing"),
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("control_response") {
            continue;
        }
        let id = value.pointer("/response/request_id").and_then(Value::as_str).unwrap_or("");
        if id.starts_with(ACCOUNT_REQUEST_PREFIX) {
            plan = account_plan_name(&value).or(plan);
        } else if id.starts_with(USAGE_REQUEST_PREFIX) {
            return usage_snapshot(&value, plan);
        }
    }
}

/// `get_usage` の応答から snapshot を作る。未ログインは `NOT_SIGNED_IN`。
pub(super) fn usage_snapshot(value: &Value, plan: Option<String>) -> Result<Option<RateLimitSnapshot>, &'static str> {
    if value.pointer("/response/subtype").and_then(Value::as_str) != Some("success") {
        return Err("rate_output_missing");
    }
    let response = value.pointer("/response/response").ok_or("rate_output_missing")?;
    if response.get("rate_limits_available").and_then(Value::as_bool) == Some(false) {
        return Err(super::super::limit_probe::NOT_SIGNED_IN);
    }
    let (mut windows, scoped) = usage_windows(response);
    windows.extend(scoped);
    let plan = plan.or_else(|| {
        response
            .get("subscription_type")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
    });
    Ok(Some(RateLimitSnapshot { windows, plan }))
}

/// `get_usage` の応答なら使用量を流して true を返す。それ以外は false。
pub(super) fn handle_usage_response(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) -> bool {
    let is_usage = value
        .pointer("/response/request_id")
        .and_then(Value::as_str)
        .is_some_and(|id| id.starts_with(USAGE_REQUEST_PREFIX));
    if !is_usage {
        return false;
    }
    if value.pointer("/response/subtype").and_then(Value::as_str) != Some("success") {
        return true;
    }
    let Some(response) = value.pointer("/response/response") else {
        return true;
    };
    let (mut windows, scoped) = usage_windows(response);
    windows.extend(scoped.iter().cloned());
    lock(state).model_scoped_limits = scoped;
    if windows.is_empty() {
        return true;
    }
    let plan = lock(state).plan_name.clone().or_else(|| {
        response
            .get("subscription_type")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
    });
    let _ = events.send(AgentEvent::RateLimits {
        snapshot: RateLimitSnapshot { windows, plan },
    });
    true
}

pub(super) fn handle_context_response(value: &Value, state: &Arc<Mutex<LiveState>>, events: &Sender<AgentEvent>) -> bool {
    let is_context = value.pointer("/response/request_id").and_then(Value::as_str)
        .is_some_and(|id| id.starts_with(CONTEXT_REQUEST_PREFIX));
    if !is_context {
        return false;
    }
    if value.pointer("/response/subtype").and_then(Value::as_str) == Some("success") {
        let enabled = value.pointer("/response/response/isAutoCompactEnabled").and_then(Value::as_bool);
        let threshold = value.pointer("/response/response/autoCompactThreshold").and_then(Value::as_u64);
        if let (Some(enabled), Some(threshold)) = (enabled, threshold) {
            let context = &mut lock(state).context;
            context.reported_threshold = Some(enabled.then_some(threshold));
            if let Some(used) = context.used {
                context.publish(used, events);
            }
        }
    }
    true
}

/// `get_usage` の窓。utilization は 0-100 のパーセント。
fn usage_window(value: Option<&Value>, label: &str) -> Option<RateWindow> {
    let value = value?;
    let used = value
        .get("utilization_precise")
        .and_then(Value::as_f64)
        .or_else(|| value.get("utilization").and_then(Value::as_f64))?;
    let used_percent = if used.is_finite() { used.clamp(0.0, 1000.0) as f32 } else { 0.0 };
    Some(RateWindow {
        label: label.to_string(),
        used_percent,
        window_minutes: Some(if label == "5h" { 300 } else { 10080 }),
        resets_at_ms: value
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(crate::scan::datetime_ms),
    })
}

/// `get_usage` で得たモデル別の週間枠を、`rate_limit_event` の snapshot に引き継ぐ。
/// 同じ枠の `7d-overage` は重複するので落とす。
pub(super) fn with_model_scoped(mapped: Mapped, state: &Arc<Mutex<LiveState>>) -> Mapped {
    let Mapped::Event(AgentEvent::RateLimits { mut snapshot }) = mapped else {
        return mapped;
    };
    let scoped = lock(state).model_scoped_limits.clone();
    if !scoped.is_empty() {
        snapshot.windows.retain(|w| w.label != "7d-overage");
        snapshot.windows.extend(scoped);
    }
    Mapped::Event(AgentEvent::RateLimits { snapshot })
}

/// `rate_limit_info` の形は Claude Code 2.1.280 のバイナリ内 zod 定義に合わせた。
/// サインイン済みの実イベントは未検証。
pub(super) fn map_rate_limits(value: &Value) -> Mapped {
    let info = value
        .get("rate_limit_info")
        .or_else(|| value.get("rateLimitInfo"))
        .cloned()
        .or_else(|| {
            if value.get("status").is_some() && value.get("unifiedWindows").is_some() {
                Some(value.clone())
            } else {
                None
            }
        });
    let Some(info) = info else {
        return Mapped::Ignore;
    };
    let mut windows = Vec::new();
    if let Some(unified) = info.get("unifiedWindows") {
        if let Some(w) = window_from(unified.get("five_hour"), "5h", 300) {
            windows.push(w);
        }
        if let Some(w) = window_from(unified.get("seven_day"), "7d", 10080) {
            windows.push(w);
        }
        if let Some(w) = window_from(
            unified.get("seven_day_overage_included"),
            "7d-overage",
            10080,
        ) {
            windows.push(w);
        }
    }
    if windows.is_empty() {
        let typ = info.get("rateLimitType").and_then(Value::as_str);
        if let Some(w) = window_from(Some(&info), typ_label(typ), typ_minutes(typ)) {
            windows.push(w);
        }
    }
    if windows.is_empty() {
        return Mapped::Ignore;
    }
    Mapped::Event(AgentEvent::RateLimits {
        snapshot: RateLimitSnapshot {
            windows,
            plan: None,
        },
    })
}

fn typ_label(typ: Option<&str>) -> &str {
    match typ {
        Some("five_hour") => "5h",
        Some("seven_day") => "7d",
        Some(other) => other,
        None => "window",
    }
}

fn typ_minutes(typ: Option<&str>) -> u32 {
    match typ {
        Some("five_hour") => 300,
        Some("seven_day") => 10080,
        _ => 0,
    }
}

fn window_from(value: Option<&Value>, label: &str, window_minutes: u32) -> Option<RateWindow> {
    let value = value?;
    if value.is_null() {
        return None;
    }
    let used = value.get("utilization").and_then(Value::as_f64).map(|u| {
        let pct = u * 100.0;
        if pct.is_finite() {
            pct.clamp(0.0, 1000.0) as f32
        } else {
            0.0
        }
    })?;
    let resets_at_ms = value.get("resetsAt").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().map(|n| n as i64))
            .or_else(|| v.as_u64().map(|n| n as i64))
            .filter(|n| *n >= 0)
            .map(|sec| (sec as u64).saturating_mul(1000))
    });
    Some(RateWindow {
        label: label.to_string(),
        used_percent: used,
        window_minutes: if window_minutes == 0 {
            None
        } else {
            Some(window_minutes)
        },
        resets_at_ms,
    })
}
