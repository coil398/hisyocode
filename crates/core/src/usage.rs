//! ライブ利用量の表示と計算。

use crate::agent::RateWindow;
use crate::model_prefs::ModelPrefs;
use crate::session::{ReportedUsage, TokenUsage};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub fn format_tokens(value: u64) -> String {
    const UNITS: [&str; 4] = ["k", "M", "B", "T"];
    if value < 1_000 {
        return value.to_string();
    }
    let mut scaled = value as f64 / 1_000.0;
    let mut unit = 0;
    while scaled >= 999.95 && unit < UNITS.len() - 1 {
        scaled /= 1_000.0;
        unit += 1;
    }
    format!("{scaled:.1}{}", UNITS[unit])
}

pub fn format_exact_tokens(value: u64) -> String {
    let digits = value.to_string();
    let mut formatted = String::new();
    for (index, digit) in digits.char_indices() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(digit);
    }
    formatted
}

pub fn format_usage_tokens(value: u64) -> String {
    const UNITS: [&str; 6] = ["k", "M", "B", "T", "P", "E"];
    if value < 1_000 {
        return value.to_string();
    }
    let mut scaled = value as f64 / 1_000.0;
    let mut unit = 0;
    while scaled >= 999.5 && unit < UNITS.len() - 1 {
        scaled /= 1_000.0;
        unit += 1;
    }
    let decimals = if scaled >= 100.0 { 0 } else if scaled >= 10.0 { 1 } else { 2 };
    let rounded = format!("{scaled:.decimals$}");
    let number = if decimals == 0 { &rounded } else { rounded.trim_end_matches('0').trim_end_matches('.') };
    format!("{number}{}", UNITS[unit])
}

pub fn format_context_tokens(value: Option<u64>) -> String {
    let Some(value) = value else { return "0".into() };
    if value < 1_000 {
        return value.to_string();
    }
    if value < 10_000 {
        return format!("{}k", format!("{:.1}", value as f64 / 1_000.0).trim_end_matches(".0"));
    }
    if value < 999_500 {
        return format!("{}k", (value + 500) / 1_000);
    }
    format!("{}M", format!("{:.1}", value as f64 / 1_000_000.0).trim_end_matches(".0"))
}

pub fn format_usd(value: f64) -> String {
    format!("${value:.2}")
}

pub fn format_usage_usd(value: f64) -> String {
    if value > 0. && value < 0.01 {
        "<$0.01".into()
    } else {
        format_usd(value)
    }
}

pub fn format_percent(share: f64, digits: usize) -> String {
    let percent = share * 100.0;
    let smallest = 10_f64.powi(-(digits as i32));
    if percent > 0.0 && percent < smallest {
        format!("<{smallest:.digits$}%")
    } else {
        format!("{percent:.digits$}%")
    }
}

pub fn used_percentage(used: u64, max: Option<u64>) -> Option<f64> {
    let max = max.filter(|max| *max > 0)?;
    Some((used as f64 / max as f64 * 100.0).min(100.0))
}

pub fn context_window_max(model: &str) -> Option<u64> {
    let model = model.to_ascii_lowercase();
    if model.ends_with("[1m]") || [
        "claude-fable-5",
        "claude-fable-5-2",
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-opus-4-8",
        "claude-opus-4-7",
        "claude-opus-4-6",
        "claude-sonnet-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
    ].iter().any(|known| model.starts_with(known)) {
        return Some(1_000_000);
    }
    if ["claude-opus-4-5", "claude-haiku-4-5", "claude-sonnet-4-6"].iter().any(|known| model.starts_with(known)) {
        return Some(200_000);
    }
    None
}

pub fn claude_auto_compact_threshold(
    cwd: Option<&Path>,
    model: &str,
    max_tokens: Option<u64>,
) -> Option<u64> {
    let window = claude_auto_compact_window(cwd, model)?;
    claude_threshold(window, max_tokens)
}

pub fn claude_auto_compact_window(cwd: Option<&Path>, model: &str) -> Option<u64> {
    ClaudeCompactSettings::load(cwd).window(model)
}

const CLAUDE_COMPACT_ENV: [&str; 3] = [
    "DISABLE_COMPACT",
    "DISABLE_AUTO_COMPACT",
    "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
];

#[derive(Default)]
pub(crate) struct ClaudeCompactSettings {
    files: Vec<Value>,
    env: [Option<String>; 3],
}

impl ClaudeCompactSettings {
    pub(crate) fn load(cwd: Option<&Path>) -> Self {
        let home = crate::sys::home_dir();
        let paths = crate::provider_paths::ProviderPaths::native(&home);
        let config_dir = paths.claude();
        let mut paths = Vec::new();
        if let Some(cwd) = cwd {
            if let Some(root) = claude_local_settings_root(cwd).filter(|root| root != cwd && root != &home) {
                paths.push(root.join(".claude/settings.local.json"));
            }
            paths.push(cwd.join(".claude/settings.local.json"));
            paths.push(cwd.join(".claude/settings.json"));
        }
        paths.push(config_dir.join("settings.json"));
        let files = paths.into_iter().filter_map(|path| {
            let contents = std::fs::read(path).ok()?;
            Some(parse_claude_compact_settings(&contents))
        }).collect();
        Self { files, env: CLAUDE_COMPACT_ENV.map(|name| std::env::var(name).ok()) }
    }

    #[cfg(test)]
    pub(crate) fn from_files(files: Vec<Value>) -> Self {
        Self { files, env: Default::default() }
    }

    pub(crate) fn window(&self, model: &str) -> Option<u64> {
        resolve_claude_auto_compact_window(&self.files, |name| {
            let index = CLAUDE_COMPACT_ENV.iter().position(|key| *key == name)?;
            self.env[index].clone()
        }, model)
    }
}

fn parse_claude_compact_settings(contents: &[u8]) -> Value {
    if let Ok(settings) = serde_json::from_slice(contents) {
        return settings;
    }
    // Claude's env reader accepts JSON comments and trailing commas. The compact keys use JSON.
    let mut stripped = Vec::with_capacity(contents.len());
    let mut bytes = contents.iter().copied().peekable();
    let mut comma = None;
    while let Some(byte) = bytes.next() {
        match (byte, bytes.peek()) {
            (b'/', Some(b'/')) => {
                while bytes.next_if(|byte| !matches!(byte, b'\r' | b'\n')).is_some() {}
                stripped.push(b' ');
                continue;
            }
            (b'/', Some(b'*')) => {
                bytes.next();
                loop {
                    match bytes.next() {
                        Some(b'*') if bytes.next_if_eq(&b'/').is_some() => break,
                        None => return Value::Null,
                        _ => {}
                    }
                }
                stripped.push(b' ');
                continue;
            }
            (b'"', _) => {
                comma = None;
                stripped.push(byte);
                while let Some(byte) = bytes.next() {
                    stripped.push(byte);
                    match byte {
                        b'"' => break,
                        b'\\' => stripped.extend(bytes.next()),
                        _ => {}
                    }
                }
                continue;
            }
            _ => {}
        }
        if matches!(byte, b'}' | b']') {
            if let Some(index) = comma {
                stripped[index] = b' ';
            }
        }
        if !byte.is_ascii_whitespace() {
            comma = (byte == b',').then_some(stripped.len());
        }
        stripped.push(byte);
    }
    let settings = serde_json::from_slice::<Value>(&stripped).unwrap_or(Value::Null);
    serde_json::json!({ "env": settings.get("env") })
}

fn claude_local_settings_root(cwd: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        return None;
    }
    let checkout = cwd.ancestors().find(|path| path.join(".git").exists())?;
    let main = (|| {
        let pointer = std::fs::read_to_string(checkout.join(".git")).ok()?;
        let git_dir = checkout.join(pointer.trim().strip_prefix("gitdir:")?.trim());
        let common = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
        let common = git_dir.join(common.trim()).canonicalize().ok()?;
        (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf)).flatten()
    })();
    Some(main.unwrap_or_else(|| checkout.to_path_buf()))
}

fn resolve_claude_auto_compact_window(
    settings: &[Value],
    environment: impl Fn(&str) -> Option<String>,
    model: &str,
) -> Option<u64> {
    let env = |name| {
        settings.iter().find_map(|settings| {
            settings.get("env")?.get(name)?.as_str().map(str::to_owned)
        }).or_else(|| environment(name))
    };
    if ["DISABLE_COMPACT", "DISABLE_AUTO_COMPACT"].into_iter().any(|name| {
        env(name).is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
    }) || settings.iter().find_map(|settings| settings.get("autoCompactEnabled")?.as_bool()) == Some(false) {
        return None;
    }

    let valid_window = |value: f64| {
        ((100_000.0..=1_000_000.0).contains(&value) && value.fract() == 0.0).then_some(value as u64)
    };
    let model = model.trim();
    let model = if model.to_ascii_lowercase().ends_with("[1m]") {
        &model[..model.len() - 4]
    } else {
        model
    };
    env("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .and_then(|value| valid_window(value.trim().parse().ok()?))
        .or_else(|| {
            settings.iter().find_map(|settings| {
                let model_window = settings.get("modelSettings").and_then(|models| {
                    models.get(model).or_else(|| {
                        models.as_object().and_then(|obj| {
                            obj.iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case(model))
                                .map(|(_, v)| v)
                        })
                    })
                })
                    .and_then(|model| model.get("autoCompactWindow"));
                if model_window.and_then(Value::as_str) == Some("auto") {
                    return Some(0);
                }
                model_window.and_then(Value::as_f64).and_then(valid_window)
                    .or_else(|| settings.get("autoCompactWindow")?.as_f64().and_then(valid_window))
            })
        })
}

pub fn claude_threshold(window: u64, max_tokens: Option<u64>) -> Option<u64> {
    // Claude caps the configured window at the model limit and reserves 33k tokens for compaction.
    if max_tokens.is_some_and(|max| window >= max) {
        return None;
    }
    window.checked_sub(33_000).filter(|threshold| *threshold > 0)
}

pub(crate) fn claude_post_compact_tokens(value: &Value) -> Option<u64> {
    value.pointer("/compact_metadata/post_tokens")
        .or_else(|| value.pointer("/compactMetadata/postTokens"))
        .and_then(Value::as_f64)
        .filter(|tokens| *tokens > 0.0)
        .map(|tokens| tokens.round() as u64)
}

pub(crate) fn claude_reported_usage(value: &Value, usage: &TokenUsage) -> Option<ReportedUsage> {
    if value.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let model = value.pointer("/message/model")?.as_str()?;
    if model.is_empty() || model == "<synthetic>" {
        return None;
    }
    let cost_usd = value.get("costUSD").and_then(Value::as_number).cloned();
    let service_tier = match value.pointer("/message/usage/speed").and_then(Value::as_str) {
        Some(speed @ ("standard" | "fast")) => Some(speed.to_owned()),
        _ => None,
    };
    if cost_usd.is_none() && service_tier.is_none() {
        return None;
    }
    Some(ReportedUsage {
        request: claude_usage_key(value),
        model: model.into(),
        usage: usage.clone(),
        cost_usd,
        service_tier,
    })
}

pub(crate) fn claude_usage_key(value: &Value) -> Option<(String, String)> {
    let message = value.pointer("/message/id").and_then(Value::as_str);
    let request = value.get("requestId").and_then(Value::as_str);
    (message.is_some() || request.is_some())
        .then(|| (message.unwrap_or_default().into(), request.unwrap_or_default().into()))
}

pub(crate) fn merge_reported_usage(records: &mut Vec<ReportedUsage>, next: ReportedUsage) {
    if let Some(held) = next.request.as_ref().and_then(|key| {
        records.iter_mut().find(|held| held.request.as_ref() == Some(key))
    }) {
        held.usage.keep_max(&next.usage);
        if next.cost_usd.as_ref().and_then(serde_json::Number::as_f64)
            > held.cost_usd.as_ref().and_then(serde_json::Number::as_f64)
        {
            held.cost_usd = next.cost_usd;
        }
        if next.service_tier.is_some() {
            held.service_tier = next.service_tier;
        }
    } else {
        records.push(next);
    }
}

pub fn auto_compact_tick(threshold: Option<u64>, max_tokens: Option<u64>) -> Option<f32> {
    let (threshold, max_tokens) = (threshold?, max_tokens?);
    (threshold > 0 && threshold < max_tokens).then(|| (threshold as f64 / max_tokens as f64) as f32)
}

/// 利用枠の長さの呼び名。画面すべてで同じ。
pub fn window_label(window: &RateWindow) -> &str {
    match (window.window_minutes, window.label.as_str()) {
        (Some(300), "Session" | "5h") => "5 時間",
        (_, "Session") => "セッション",
        (_, "Weekly" | "weekly" | "7d") => "週間",
        (_, "Monthly") => "月間",
        (_, "7d-overage") => "週間（超過込み）",
        (_, other) => other,
    }
}

/// 「週間 6.0% 使用（リセット あと 5 日）」。
pub fn window_summary(window: &RateWindow, now_ms: u64) -> String {
    let display = crate::usage_history::limit_display(window, now_ms);
    let mut text = format!("{} {} 使用", window_label(window), display.percent);
    if let Some(reset) = display.reset {
        text.push_str(&format!("（リセット {reset}）"));
    }
    text
}

/// 今のペースでリセットまで持つか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forecast {
    Enough,
    /// 使い切るまでのミリ秒。
    Exhausts(u64),
}

/// 枠の使用量が経過時間に比例して増え続けると仮定した見込み。経過が窓の 5% 未満、
/// 窓の長さやリセットが不明、すでに使い切っているときは出さない。
pub fn forecast(window: &RateWindow, now_ms: u64) -> Option<Forecast> {
    let total = u64::from(window.window_minutes?) * 60_000;
    let remaining = window.resets_at_ms?.checked_sub(now_ms).filter(|left| *left > 0 && *left < total)?;
    let elapsed = (total - remaining) as f64;
    let used = f64::from(window.used_percent.max(0.));
    if elapsed < total as f64 * 0.05 || used >= 100. {
        return None;
    }
    let until_full = (100. - used) / (used / elapsed);
    Some(if used > 0. && until_full < remaining as f64 {
        Forecast::Exhausts(until_full as u64)
    } else {
        Forecast::Enough
    })
}

/// プランの内部 ID を製品名にする。知らない ID は出さない。
pub fn plan_label(plan: &str) -> Option<&'static str> {
    Some(match plan.trim().to_ascii_lowercase().as_str() {
        "free" => "Free",
        "go" => "Go",
        "plus" => "Plus",
        "pro" => "Pro",
        "prolite" => "Pro Lite",
        "promax" => "Pro Max",
        "max" => "Max",
        "team" => "Team",
        "business" => "Business",
        "enterprise" => "Enterprise",
        "edu" => "Edu",
        _ => return None,
    })
}

pub fn kind_for_duration(minutes: Option<u32>) -> &'static str {
    match minutes {
        Some(43_200..) => "monthly",
        Some(10_080..=43_199) => "weekly",
        Some(_) => "session",
        None => "unknown",
    }
}

pub fn pace_of(used_percent: f64, elapsed_share: f64) -> &'static str {
    let gap = used_percent - elapsed_share.clamp(0.0, 1.0) * 100.0;
    if gap > 5.0 { "ahead" }
    else if gap < -5.0 { "under" }
    else { "on" }
}

pub fn price_usage(
    document: Option<&Value>,
    model: &str,
    usage: &TokenUsage,
    tier: Option<&str>,
    prefs: &ModelPrefs,
    reported_cost_usd: Option<f64>,
) -> Option<f64> {
    quote_usage(document, model, usage, tier, prefs, reported_cost_usd).map(|quote| quote.usd)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsageQuote {
    pub usd: f64,
    pub source: PriceSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceSource {
    Custom,
    Reported,
    Table,
    TableThreadTier,
    TableUnknownTier,
}

pub fn quote_usage(
    document: Option<&Value>,
    model: &str,
    usage: &TokenUsage,
    tier: Option<&str>,
    prefs: &ModelPrefs,
    reported_cost_usd: Option<f64>,
) -> Option<UsageQuote> {
    if let Some(price) = prefs.prices.get(model.trim()) {
        let rate = |amount: &str| amount.parse::<f64>().ok()
            .filter(|amount| amount.is_finite() && *amount >= 0.0)
            .map(|amount| amount / 1_000_000.0);
        if let (Some(input), Some(output)) = (rate(&price.input), rate(&price.output)) {
            let cache_read = price.cache_read.as_deref().and_then(rate).unwrap_or(input);
            let cache_write = price.cache_write.as_deref().and_then(rate).unwrap_or(input);
            return Some(UsageQuote {
                usd: usage.input as f64 * input
                    + usage.cached_input as f64 * cache_read
                    + usage.cache_write as f64 * cache_write
                    + usage.output as f64 * output,
                source: PriceSource::Custom,
            });
        }
    }
    reported_cost_usd
        .filter(|cost| cost.is_finite())
        .map(|usd| UsageQuote { usd, source: PriceSource::Reported })
        .or_else(|| {
            let usd = price_litellm_tier(document?, model, usage, tier)?;
            Some(UsageQuote { usd, source: PriceSource::Table })
        })
}

/// 料金区分や費用が分かるリクエストと、ターン合計に残る使用量を一度ずつ渡す。
pub fn turn_usage_parts<'a>(
    turn: &'a crate::session::Turn,
    model: Option<&'a str>,
) -> impl Iterator<Item = (Option<&'a str>, TokenUsage, Option<f64>, Option<&'a str>)> + 'a {
    let mut remaining = turn.usage.clone().unwrap_or_default();
    for request in &turn.reported_usage {
        remaining = remaining.saturating_sub(&request.usage);
    }
    let residual = (turn.usage.is_some()
        && (turn.reported_usage.is_empty() || remaining != TokenUsage::default()))
        .then_some((model, remaining, None, None));
    turn.reported_usage.iter()
        .map(|request| (
            Some(request.model.as_str()),
            request.usage.clone(),
            request.cost_usd.as_ref().and_then(serde_json::Number::as_f64),
            request.service_tier.as_deref(),
        ))
        .chain(residual)
}

pub fn price_litellm(document: &serde_json::Value, model: &str, usage: &crate::session::TokenUsage) -> Option<f64> {
    price_litellm_rates(litellm_rates(document, model)?, usage)
}

fn litellm_rates<'a>(document: &'a Value, model: &str) -> Option<&'a serde_json::Map<String, Value>> {
    let key = model.trim().to_ascii_lowercase();
    let key = key.split('[').next().unwrap_or(&key);
    let models = document.as_object()?;
    let maker = if key.starts_with("claude-") { "anthropic" }
        else if key.starts_with("gpt-") || key.contains("codex") { "openai" }
        else if key.starts_with("grok-") { "xai" }
        else { "" };
    models.get(key)
        .or_else(|| (!maker.is_empty()).then(|| models.get(&format!("{maker}/{key}"))).flatten())
        .or_else(|| {
            let aliases: Vec<_> = models.iter().filter(|(name, _)| {
                name.rsplit('/').next().is_some_and(|bare| bare.eq_ignore_ascii_case(key))
            }).collect();
            (aliases.len() == 1).then(|| aliases[0].1)
        })?.as_object()
}

fn price_litellm_rates(entry: &serde_json::Map<String, Value>, usage: &TokenUsage) -> Option<f64> {
    let base_input = entry.get("input_cost_per_token")?.as_f64()?;
    let base_output = entry.get("output_cost_per_token")?.as_f64()?;
    let prompt = usage.input.saturating_add(usage.cached_input).saturating_add(usage.cache_write);
    let tier = entry.keys().filter_map(|name| {
        let threshold = name.strip_prefix("input_cost_per_token_above_")?.strip_suffix("k_tokens")?.parse::<u64>().ok()?;
        let tokens = threshold.checked_mul(1_000)?;
        (prompt > tokens).then_some((tokens, threshold))
    }).max_by_key(|(tokens, _)| *tokens);
    // 段階の値が無ければ基本料金、キャッシュの値が無ければ入力料金を使う。
    let (input_rate, output_rate, cache_read_rate, cache_write_rate) = if let Some((_, threshold)) = tier {
        let suffix = format!("above_{threshold}k_tokens");
        let input = entry.get(&format!("input_cost_per_token_{suffix}")).and_then(serde_json::Value::as_f64).unwrap_or(base_input);
        let output = entry.get(&format!("output_cost_per_token_{suffix}")).and_then(serde_json::Value::as_f64).unwrap_or(base_output);
        let read = entry.get(&format!("cache_read_input_token_cost_{suffix}")).and_then(serde_json::Value::as_f64)
            .unwrap_or_else(|| if base_input > 0.0 { input * entry.get("cache_read_input_token_cost").and_then(serde_json::Value::as_f64).unwrap_or(base_input) / base_input } else { input });
        let write = entry.get(&format!("cache_creation_input_token_cost_{suffix}")).and_then(serde_json::Value::as_f64)
            .unwrap_or_else(|| if base_input > 0.0 { input * entry.get("cache_creation_input_token_cost").and_then(serde_json::Value::as_f64).unwrap_or(base_input) / base_input } else { input });
        (input, output, read, write)
    } else {
        (
            base_input,
            base_output,
            entry.get("cache_read_input_token_cost").and_then(serde_json::Value::as_f64).unwrap_or(base_input),
            entry.get("cache_creation_input_token_cost").and_then(serde_json::Value::as_f64).unwrap_or(base_input),
        )
    };
    Some(
        usage.input as f64 * input_rate
            + usage.cached_input as f64 * cache_read_rate
            + usage.cache_write as f64 * cache_write_rate
            + usage.output as f64 * output_rate,
    )
}

pub fn price_litellm_tier(document: &serde_json::Value, model: &str, usage: &crate::session::TokenUsage, tier: Option<&str>) -> Option<f64> {
    let Some(tier) = tier.filter(|tier| matches!(*tier, "fast" | "priority" | "ultrafast")) else { return price_litellm(document, model, usage) };
    let suffix = if tier == "ultrafast" { "_ultrafast" } else { "_priority" };
    let mut rates = litellm_rates(document, model)?.clone();
    let fields = ["input_cost_per_token", "output_cost_per_token", "cache_read_input_token_cost", "cache_creation_input_token_cost"];
    let multiplier = if tier == "fast" || tier == "priority" { rates.get("provider_specific_entry").and_then(|v| v.get("fast")).and_then(serde_json::Value::as_f64) } else { None };
    if multiplier.is_none() && !fields[..2].iter().all(|field| {
        rates.get(&format!("{field}{suffix}")).and_then(Value::as_f64).is_some()
    }) {
        return None;
    }
    for field in fields {
        let specific = format!("{field}{suffix}");
        if let Some(value) = rates.get(&specific).cloned() { rates.insert(field.into(), value); }
        else if let (Some(base), Some(multiple)) = (rates.get(field).and_then(serde_json::Value::as_f64), multiplier) { rates.insert(field.into(), serde_json::json!(base * multiple)); }
    }
    price_litellm_rates(&rates, usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_usage_tokens_at_three_significant_digits() {
        for (value, expected) in [
            (0, "0"),
            (999, "999"),
            (1_234, "1.23k"),
            (23_141, "23.1k"),
            (147_633, "148k"),
            (999_499, "999k"),
            (999_500, "1M"),
            (7_595_788, "7.6M"),
            (u64::MAX, "18.4E"),
        ] {
            assert_eq!(format_usage_tokens(value), expected);
        }
    }

    #[test]
    fn formats_tokens_and_context_like_t3() {
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_000), "1.0k");
        assert_eq!(format_tokens(34_923), "34.9k");
        assert_eq!(format_tokens(999_949), "999.9k");
        assert_eq!(format_tokens(999_950), "1.0M");
        assert_eq!(format_tokens(7_703_719), "7.7M");
        assert_eq!(format_exact_tokens(0), "0");
        assert_eq!(format_exact_tokens(7_703_719), "7,703,719");
        assert_eq!(format_context_tokens(Some(9_500)), "9.5k");
        assert_eq!(format_context_tokens(Some(999_500)), "1M");
    }

    #[test]
    fn formats_usage_usd_with_cents_and_subcent_amounts() {
        assert_eq!(format_usage_usd(0.), "$0.00");
        assert_eq!(format_usage_usd(0.0001), "<$0.01");
        assert_eq!(format_usage_usd(0.0099), "<$0.01");
        assert_eq!(format_usage_usd(0.01), "$0.01");
        assert_eq!(format_usage_usd(2.7205506), "$2.72");
        assert_eq!(format_usage_usd(1.236), "$1.24");
    }

    #[test]
    fn formats_percent_and_caps_context() {
        assert_eq!(format_percent(0.0001, 1), "<0.1%");
        assert_eq!(used_percentage(110, Some(100)), Some(100.0));
        assert_eq!(used_percentage(1, Some(0)), None);
    }

    #[test]
    fn maps_context_and_limits() {
        assert_eq!(context_window_max("claude-sonnet-4-6"), Some(200_000));
        assert_eq!(context_window_max("claude-sonnet-4-6[1m]"), Some(1_000_000));
        assert_eq!(context_window_max("claude-haiku-4-5"), Some(200_000));
        assert_eq!(context_window_max("gpt-6.1-codex"), None);
        assert_eq!(kind_for_duration(Some(300)), "session");
        assert_eq!(kind_for_duration(Some(10_080)), "weekly");
        assert_eq!(kind_for_duration(Some(43_200)), "monthly");
        assert_eq!(pace_of(80.0, 0.5), "ahead");
        let window = RateWindow { label: "5h".into(), used_percent: 40.4, window_minutes: Some(300), resets_at_ms: None };
        assert_eq!(window_summary(&window, 0), "5 時間 40.4% 使用");
        let weekly = RateWindow { label: "Weekly".into(), used_percent: 6.0, window_minutes: Some(10_080), resets_at_ms: Some(5 * 86_400_000 + 14 * 3_600_000) };
        assert_eq!(window_summary(&weekly, 0), "週間 6.0% 使用（リセット あと 5 日 14 時間）");
        assert_eq!(plan_label("promax"), Some("Pro Max"));
        assert_eq!(plan_label("self_serve_unknown"), None);
        assert_eq!(crate::session::remaining_time(90_000, 0), "あと 2 分");
        assert_eq!(crate::session::remaining_time(3_600_000, 0), "あと 1 時間");
        assert_eq!(crate::session::remaining_time(30_000, 0), "あと 1 分未満");
        let mut weekly = weekly;
        weekly.resets_at_ms = Some(5 * 86_400_000);
        weekly.used_percent = 60.;
        // 2 日経過で 60%: あと 1.33 日で 100%、リセットまで 3 日。
        assert!(matches!(forecast(&weekly, 0), Some(Forecast::Exhausts(ms)) if ms.abs_diff(115_200_000) < 1000));
        weekly.used_percent = 10.;
        assert_eq!(forecast(&weekly, 0), Some(Forecast::Enough));
        assert_eq!(forecast(&weekly, 6 * 86_400_000), None);
    }

    #[test]
    fn claude_compaction_threshold_reserves_tokens_and_only_draws_inside_the_window() {
        use serde_json::json;

        for (model, window, threshold, tick) in [
            ("claude-sonnet-4-6", None, None, None),
            ("claude-sonnet-4-6", Some(150_000), Some(117_000), Some(0.585)),
            ("claude-sonnet-4-6", Some(200_000), None, None),
            ("claude-sonnet-4-6", Some(650_000), None, None),
            ("uncatalogued-model", Some(650_000), Some(617_000), None),
        ] {
            let max = context_window_max(model);
            let settings = [json!({"autoCompactWindow": window})];
            let resolved = resolve_claude_auto_compact_window(&settings, |_| None, model).and_then(|window| claude_threshold(window, max));
            assert_eq!(resolved, threshold, "{model} {window:?}");
            assert_eq!(auto_compact_tick(resolved, max), tick, "{model} {window:?}");
        }
        for threshold in [None, Some(0), Some(200_000), Some(250_000)] {
            assert_eq!(auto_compact_tick(threshold, Some(200_000)), None);
        }
        assert_eq!(auto_compact_tick(Some(117_000), Some(0)), None);
    }

    #[test]
    fn claude_compaction_reads_model_settings_and_environment_in_precedence_order() {
        use serde_json::json;

        let user = json!({"autoCompactWindow": 500_000});
        let cases = [
            (vec![user.clone()], None, Some(467_000)),
            (vec![json!({"autoCompactWindow": 400_000}), user.clone()], None, Some(367_000)),
            (vec![json!({"modelSettings":{"claude-opus-5-5":{"autoCompactWindow":450_000}}}), user.clone()], None, Some(417_000)),
            (vec![json!({"modelSettings":{"claude-opus-5-5":{"autoCompactWindow":"auto"}}}), user.clone()], None, None),
            (vec![json!({"autoCompactWindow":"auto"}), user.clone()], None, Some(467_000)),
            (vec![json!({"autoCompactWindow":50_000}), user.clone()], None, Some(467_000)),
            (vec![json!({"autoCompactWindow":"invalid"})], None, None),
            (vec![json!({"autoCompactWindow":500_000,"modelSettings":null})], None, Some(467_000)),
            (vec![json!({"autoCompactWindow":400_000,"autoCompactEnabled":false})], None, None),
            (vec![user.clone()], Some(("DISABLE_AUTO_COMPACT", "1")), None),
            (vec![user.clone()], Some(("DISABLE_COMPACT", " Yes ")), None),
            (vec![user.clone()], Some(("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "300000")), Some(267_000)),
            (vec![json!({"env":{"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"300000"}}), user], Some(("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "400000")), Some(267_000)),
        ];
        for (settings, environment, expected) in cases {
            let get_env = |name: &str| environment.filter(|(key, _)| *key == name).map(|(_, value)| value.to_owned());
            let threshold = resolve_claude_auto_compact_window(
                &settings, get_env, "claude-opus-5-5[1m]",
            ).and_then(|window| claude_threshold(window, Some(1_000_000)));
            assert_eq!(threshold, expected, "{settings:?} {environment:?}");
        }
    }

    #[test]
    fn claude_compaction_env_accepts_comments_and_trailing_commas() {
        let local = parse_claude_compact_settings(br#"{
            // startup env
            "env": {
                "URL": "https://example.test/\"/*kept*/",
                "CLAUDE_CODE_AUTO_COMPACT_WINDOW": /* next window */ "350000",
            },
            "autoCompactEnabled": false,
        }"#);
        assert_eq!(local["env"]["URL"], "https://example.test/\"/*kept*/");
        assert!(local.get("autoCompactEnabled").is_none());
        let user = serde_json::json!({"env": {"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"450000"}});
        assert_eq!(
            resolve_claude_auto_compact_window(&[local, user], |_| Some("500000".into()), "model"),
            Some(350_000),
        );
        assert_eq!(parse_claude_compact_settings(b"{/* unclosed"), Value::Null);
    }

    #[test]
    fn custom_prices_override_public_rates_and_ignore_speed_and_context_tiers() {
        let prefs: ModelPrefs = serde_json::from_value(serde_json::json!({"prices": {
            "example-model": {"input":"2", "output":"8", "cacheRead":"0.5", "cacheWrite":"3"}
        }})).unwrap();
        let table = serde_json::json!({"example-model": {
            "input_cost_per_token": 1e-6,
            "output_cost_per_token": 5e-6,
            "input_cost_per_token_above_100k_tokens": 2e-6,
            "input_cost_per_token_ultrafast": 4e-6,
            "provider_specific_entry": {"fast": 2.0}
        }});
        let usage = TokenUsage {
            input: 1_000_000, cached_input: 1_000_000, cache_write: 1_000_000,
            output: 1_000_000, reasoning: 500_000,
        };
        for tier in [None, Some("fast"), Some("priority"), Some("ultrafast")] {
            assert_eq!(price_usage(Some(&table), "example-model", &usage, tier, &prefs, None), Some(13.5));
            assert_eq!(price_usage(Some(&table), "example-model", &usage, tier, &prefs, Some(42.0)), Some(13.5));
        }
        let defaults = ModelPrefs::default();
        assert_eq!(price_usage(Some(&table), "example-model", &usage, None, &defaults, Some(42.0)), Some(42.0));
        assert_eq!(price_usage(None, "unknown-model", &usage, None, &defaults, Some(0.0)), Some(0.0));
    }

    #[test]
    fn custom_prices_work_offline_and_default_cache_rates_to_input() {
        let prefs: ModelPrefs = serde_json::from_value(serde_json::json!({"prices": {
            "example-model": {"input":"2", "output":"8"}
        }})).unwrap();
        let usage = TokenUsage {
            input: 1_000_000, cached_input: 1_000_000, cache_write: 1_000_000,
            output: 1_000_000, reasoning: 500_000,
        };
        assert_eq!(price_usage(None, "example-model", &usage, None, &prefs, None), Some(14.0));
    }

    #[test]
    fn custom_prices_preserve_zero_and_match_exact_trimmed_model_ids() {
        let prefs: ModelPrefs = serde_json::from_value(serde_json::json!({"prices": {
            "vendor/example-model[1m]": {"input":"0", "output":"0"}
        }})).unwrap();
        let usage = TokenUsage { input: 1, cached_input: 2, cache_write: 3, output: 4, reasoning: 0 };
        assert_eq!(price_usage(None, " vendor/example-model[1m] ", &usage, None, &prefs, None), Some(0.0));
        for model in ["example-model[1m]", "vendor/example-model", "vendor/Example-model[1m]", "other/example-model[1m]"] {
            assert_eq!(price_usage(None, model, &usage, None, &prefs, None), None, "{model}");
        }
    }

    #[test]
    fn prices_litellm_rates_and_leaves_unknown_models_unpriced() {
        let table = serde_json::json!({
            "anthropic/claude-sonnet": {
                "input_cost_per_token": 0.000003,
                "output_cost_per_token": 0.000015,
                "cache_read_input_token_cost": 0.0000003,
                "cache_creation_input_token_cost": 0.00000375
            }
        });
        let usage = crate::session::TokenUsage { input: 100, cached_input: 50, cache_write: 10, output: 20, reasoning: 5 };
        assert!((price_litellm(&table, "claude-sonnet", &usage).unwrap() - 0.0006525).abs() < 1e-9);
        assert_eq!(price_litellm(&table, "unknown-model", &usage), None);
    }

    #[test]
    fn prices_prompt_with_litellm_context_tier() {
        let table = serde_json::json!({
            "openai/gpt-example": {
                "input_cost_per_token": 0.000001,
                "output_cost_per_token": 0.000002,
                "input_cost_per_token_above_100k_tokens": 0.000003,
                "output_cost_per_token_above_100k_tokens": 0.000006
            }
        });
        let usage = crate::session::TokenUsage { input: 100_001, cached_input: 0, cache_write: 0, output: 0, reasoning: 0 };
        assert!((price_litellm(&table, "gpt-example", &usage).unwrap() - 0.300003).abs() < 1e-9);
    }

    #[test]
    fn prices_priority_and_ultrafast_rates() {
        let table = serde_json::json!({"anthropic/claude-fast": {
            "input_cost_per_token": 1e-6,
            "output_cost_per_token": 2e-6,
            "provider_specific_entry": {"fast": 2.0},
            "input_cost_per_token_ultrafast": 4e-6,
            "output_cost_per_token_ultrafast": 8e-6
        }});
        let usage = crate::session::TokenUsage { input: 10, cached_input: 0, cache_write: 0, output: 10, reasoning: 0 };
        assert!((price_litellm_tier(&table, "claude-fast", &usage, Some("priority")).unwrap() - 0.00006).abs() < 1e-12);
        assert!((price_litellm_tier(&table, "claude-fast", &usage, Some("ultrafast")).unwrap() - 0.00012).abs() < 1e-12);
        assert!((price_litellm_tier(&table, "claude-fast", &usage, Some("standard")).unwrap() - 0.00003).abs() < 1e-12);
        let standard_only = serde_json::json!({"claude-fast": {
            "input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
        }});
        assert_eq!(price_litellm_tier(&standard_only, "claude-fast", &usage, Some("fast")), None);
    }
}
