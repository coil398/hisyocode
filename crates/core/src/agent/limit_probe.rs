//! OpenCode Go と Cursor の利用枠。各社の公開 API を、CLI が保存したログイン情報で読む。
//!
//! - OpenCode Go: `GET https://opencode.ai/inference/go/v1/usage`（公式ドキュメントの Usage API）。
//!   鍵は OpenCode の `auth.json` の `opencode-go.key`。
//! - Cursor: cursor-agent が使う `aiserver.v1.DashboardService/GetCurrentPeriodUsage`（Connect JSON）。
//!   トークンは cursor-agent の `auth.json` の `accessToken`。更新はせず、期限切れなら何も出さない。
//!
//! ログイン情報は読むだけで書き換えず、値をログに出さない。
//! 実アカウントでの応答は未検証で、形は公式ドキュメントと cursor-agent のバンドルに合わせた。

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::location::Location;
use super::{RateLimitSnapshot, RateWindow};
use crate::providers::provider_paths::ProviderPaths;

/// ログインしていない、または利用枠のあるプランに入っていない。利用枠の欄に何も出さない。
pub(super) const NOT_SIGNED_IN: &str = "not_signed_in";

const OPENCODE_GO_URL: &str = "https://opencode.ai/inference/go/v1/usage";
const CURSOR_USAGE_URL: &str = "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage";
const TIMEOUT: Duration = Duration::from_secs(20);

pub(super) fn opencode_go(location: &Location) -> Result<Option<RateLimitSnapshot>, &'static str> {
    let paths = ProviderPaths::resolve(&crate::sys::home_dir(), location).map_err(|_| "location")?;
    let key = read_json(&paths.opencode_data().join("auth.json"))
        .and_then(|auth| opencode_go_key(&auth))
        .ok_or(NOT_SIGNED_IN)?;
    let body = fetch(client()?.get(OPENCODE_GO_URL).bearer_auth(key))?;
    Ok(Some(RateLimitSnapshot { windows: parse_opencode_go(&body), plan: None }))
}

pub(super) fn cursor(location: &Location) -> Result<Option<RateLimitSnapshot>, &'static str> {
    let paths = ProviderPaths::resolve(&crate::sys::home_dir(), location).map_err(|_| "location")?;
    let token = read_json(&cursor_auth_path(&paths, location))
        .and_then(|auth| auth.get("accessToken").and_then(Value::as_str).map(str::to_owned))
        .filter(|token| !token.is_empty())
        .ok_or(NOT_SIGNED_IN)?;
    if jwt_expired(&token, super::supervisor::now_ms()) {
        return Err("auth_expired");
    }
    let request = client()?
        .post(CURSOR_USAGE_URL)
        .bearer_auth(token)
        .header("Connect-Protocol-Version", "1")
        .header("Content-Type", "application/json")
        .body("{}");
    let body = fetch(request)?;
    Ok(Some(RateLimitSnapshot { windows: parse_cursor_usage(&body), plan: None }))
}

fn client() -> Result<reqwest::blocking::Client, &'static str> {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("hisyocode/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(8))
        .timeout(TIMEOUT)
        .build()
        .map_err(|_| "rate_launch_failed")
}

fn fetch(request: reqwest::blocking::RequestBuilder) -> Result<Value, &'static str> {
    let response = request.send().map_err(|_| "rate_probe_failed")?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err("auth_expired");
    }
    if status == reqwest::StatusCode::FORBIDDEN {
        return Err(NOT_SIGNED_IN);
    }
    if !status.is_success() {
        return Err("rate_exit_failed");
    }
    serde_json::from_slice(&response.bytes().map_err(|_| "rate_probe_failed")?).map_err(|_| "rate_output_missing")
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn opencode_go_key(auth: &Value) -> Option<String> {
    auth.pointer("/opencode-go/key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
}

/// cursor-agent の `auth.json` の場所。macOS は `~/.cursor`、Windows は `%APPDATA%\Cursor`、それ以外は XDG。
fn cursor_auth_path(paths: &ProviderPaths, location: &Location) -> PathBuf {
    match location {
        Location::Wsl { .. } => paths.home.join(".config/cursor/auth.json"),
        Location::Native if cfg!(windows) => std::env::var_os("APPDATA")
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| paths.home.join("AppData/Roaming"), PathBuf::from)
            .join("Cursor/auth.json"),
        Location::Native if cfg!(target_os = "macos") => paths.home.join(".cursor/auth.json"),
        Location::Native => std::env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| paths.home.join(".config"), PathBuf::from)
            .join("cursor/auth.json"),
    }
}

/// JWT の `exp`（秒）を過ぎているか。読めないトークンは期限内として扱い、サーバーの判断に任せる。
fn jwt_expired(token: &str, now_ms: u64) -> bool {
    let Some(payload) = token.split('.').nth(1) else { return false };
    let Some(bytes) = base64_url_decode(payload) else { return false };
    let Ok(claims) = serde_json::from_slice::<Value>(&bytes) else { return false };
    claims.get("exp").and_then(Value::as_u64).is_some_and(|exp| exp.saturating_mul(1000) <= now_ms)
}

fn base64_url_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for byte in text.bytes().filter(|byte| *byte != b'=') {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        buffer = buffer << 6 | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// 数値でも、int64 の JSON 表現（文字列）でも読む。
fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

pub(super) fn parse_opencode_go(body: &Value) -> Vec<RateWindow> {
    [("rolling", "5h", Some(300)), ("weekly", "7d", Some(10_080)), ("monthly", "Monthly", None)]
        .into_iter()
        .filter_map(|(key, label, window_minutes)| {
            let meter = body.pointer(&format!("/usage/{key}"))?;
            let percent = number(meter.get("percent"))?;
            Some(RateWindow {
                label: label.into(),
                used_percent: percent.clamp(0., 100.) as f32,
                window_minutes,
                resets_at_ms: meter.get("resetsAt").and_then(Value::as_str).and_then(crate::scan::datetime_ms),
            })
        })
        .collect()
}

pub(super) fn parse_cursor_usage(body: &Value) -> Vec<RateWindow> {
    let Some(plan) = body.get("planUsage").filter(|plan| plan.is_object()) else { return Vec::new() };
    let total = number(plan.get("totalPercentUsed")).or_else(|| {
        let limit = number(plan.get("limit")).filter(|limit| *limit > 0.)?;
        Some(number(plan.get("includedSpend")).unwrap_or(0.) / limit * 100.)
    });
    // 枠があるプランでは、省かれた内訳は 0% として扱う
    let has_limit = total.is_some();
    let breakdown = |key: &str| number(plan.get(key)).or(has_limit.then_some(0.));
    let resets_at_ms = number(body.get("billingCycleEnd")).filter(|end| *end > 0.).map(|end| end as u64);
    [
        (total, "Monthly"),
        (breakdown("autoPercentUsed"), "Auto 月間"),
        (breakdown("apiPercentUsed"), "API 月間"),
    ]
    .into_iter()
    .filter_map(|(percent, label)| {
        Some(RateWindow {
            label: label.into(),
            used_percent: percent?.clamp(0., 100.) as f32,
            window_minutes: None,
            resets_at_ms,
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn opencode_go_meters_become_windows() {
        let body = json!({"usage": {
            "rolling": {"status": "ok", "percent": 30, "resetsAt": "2026-11-21T15:00:00.000Z"},
            "weekly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-11-23T00:00:00.000Z"},
            "monthly": {"status": "ok", "percent": 50}
        }});
        let windows = parse_opencode_go(&body);
        assert_eq!(windows.iter().map(|w| (w.label.as_str(), w.used_percent)).collect::<Vec<_>>(),
            [("5h", 30.), ("7d", 100.), ("Monthly", 50.)]);
        assert_eq!(windows[0].window_minutes, Some(300));
        assert_eq!(windows[0].resets_at_ms, crate::scan::datetime_ms("2026-11-21T15:00:00Z"));
        assert_eq!(windows[2].resets_at_ms, None);
        assert!(parse_opencode_go(&json!({"usage": {}})).is_empty());
    }

    #[test]
    fn opencode_go_key_is_read_from_auth_file_shape() {
        let auth = json!({"openai": {"type": "api", "key": "a"}, "opencode-go": {"type": "api", "key": "go-key"}});
        assert_eq!(opencode_go_key(&auth).as_deref(), Some("go-key"));
        assert_eq!(opencode_go_key(&json!({"opencode-go": {"key": ""}})), None);
        assert_eq!(opencode_go_key(&json!({})), None);
    }

    #[test]
    fn cursor_usage_reads_percent_and_int64_cycle_end() {
        let body = json!({
            "billingCycleStart": "1795000000000",
            "billingCycleEnd": "1797600000000",
            "planUsage": {"totalPercentUsed": 42.5, "autoPercentUsed": 10.0, "apiPercentUsed": 80.0}
        });
        let windows = parse_cursor_usage(&body);
        assert_eq!(windows.iter().map(|w| (w.label.as_str(), w.used_percent)).collect::<Vec<_>>(),
            [("Monthly", 42.5), ("Auto 月間", 10.), ("API 月間", 80.)]);
        assert!(windows.iter().all(|w| w.resets_at_ms == Some(1_797_600_000_000)));
    }

    #[test]
    fn cursor_usage_falls_back_to_spend_over_limit_and_hides_absent_values() {
        let body = json!({"planUsage": {"includedSpend": 500.0, "limit": 2000.0}});
        let windows = parse_cursor_usage(&body);
        assert_eq!(windows.iter().map(|w| (w.label.as_str(), w.used_percent)).collect::<Vec<_>>(),
            [("Monthly", 25.), ("Auto 月間", 0.), ("API 月間", 0.)]);
        assert_eq!(windows[0].resets_at_ms, None);
        let unused = parse_cursor_usage(&json!({"planUsage": {"limit": 2000.0}}));
        assert_eq!(unused[0].used_percent, 0.);
        assert_eq!(unused.iter().map(|w| (w.label.as_str(), w.used_percent)).collect::<Vec<_>>(),
            [("Monthly", 0.), ("Auto 月間", 0.), ("API 月間", 0.)]);
        assert!(parse_cursor_usage(&json!({"planUsage": {"limit": 0}})).is_empty());
        assert!(parse_cursor_usage(&json!({})).is_empty());
    }

    #[test]
    fn jwt_expiry_uses_the_exp_claim() {
        let token = format!("e30.{}.x", ["eyJleHAi", "OjEwMDB9"].concat());
        assert!(jwt_expired(&token, 1_000_000));
        assert!(!jwt_expired(&token, 999_999));
        assert!(!jwt_expired("not-a-jwt", u64::MAX));
    }
}
