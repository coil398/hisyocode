//! Grok（`grok` CLI）の ACP アダプタ。
//!
//! `grok agent --no-leader stdio` が ACP v1 を stdio で話す（`grok agent --help`）。
//! initialize の応答は loadSession と sessionCapabilities の list / resume / close を返す。
//! `--no-leader` は共有の leader プロセスに繋がず、このスレッド専用の子を立てる。
//!
//! - 承認方法は ACP のセッション設定と承認応答で適用する。
//! - モデルと推論の強さは ACP セッションの選択肢を使う。
//! - 作業中の送信は `sendNow` で動いているコマンドをバックグラウンドに回して受け取る。
//! - fork と利用上限イベントは ACP に無いので false。
//!
//! 認証は利用者が `grok login` で済ませる。認証ファイルは読まない。
//! 利用枠は ACP 拡張 `x.ai/billing`（ワイヤ上は `_x.ai/billing`）を `grok agent` に問い合わせる。
//! 応答の形は xai-org/grok-build のソースに合わせた。実アカウントでの応答は未検証。

use super::acp::{AcpAdapter, AcpProfile, AcpSteer};
use super::location::Location;
use super::{
    Adapter, AgentError, Availability, Capabilities, Live, ProviderId, RateLimitSnapshot, RateWindow, StartParams,
};
use serde_json::Value;
use std::sync::mpsc::Sender;

pub fn cli_args(_: &StartParams) -> Vec<String> {
    vec!["agent".into(), "--no-leader".into(), "stdio".into()]
}

pub fn profile() -> AcpProfile {
    AcpProfile {
        native_instructions: false,
        id: "grok",
        program: "grok",
        steer: AcpSteer::SendNow,
        resume_method: Some("session/resume"),
        images: true,
        fork: false,
        rate_limits: false,
        fixed_args: Vec::new(),
        args: cli_args,
    }
}

pub(super) fn probe_rate_limits(location: &Location) -> Result<Option<RateLimitSnapshot>, &'static str> {
    let billing = AcpAdapter::new(profile()).probe_ext(location, "_x.ai/billing")?;
    Ok(Some(RateLimitSnapshot { windows: parse_billing(&billing), plan: None }))
}

/// `x.ai/billing` の応答（`config` は camelCase）から、今の期間の使用率を読む。
fn parse_billing(billing: &Value) -> Vec<RateWindow> {
    let Some(config) = billing.get("config").filter(|config| config.is_object()) else { return Vec::new() };
    let cents = |name: &str| config.pointer(&format!("/{name}/val")).and_then(Value::as_f64);
    let percent = config.get("creditUsagePercent").and_then(Value::as_f64).or_else(|| {
        let limit = cents("monthlyLimit").filter(|limit| *limit > 0.)?;
        Some(cents("used")? / limit * 100.)
    });
    let Some(percent) = percent else { return Vec::new() };
    let kind = config.pointer("/currentPeriod/type").and_then(Value::as_str);
    let (label, window_minutes) = match kind {
        Some(kind) if kind.contains("WEEKLY") => ("7d", Some(10_080)),
        Some(kind) if !kind.contains("MONTHLY") => return Vec::new(),
        _ => ("Monthly", None),
    };
    let resets_at_ms = config
        .pointer("/currentPeriod/end")
        .or_else(|| config.get("billingPeriodEnd"))
        .and_then(Value::as_str)
        .and_then(crate::scan::datetime_ms);
    vec![RateWindow {
        label: label.into(),
        used_percent: percent.clamp(0., 100.) as f32,
        window_minutes,
        resets_at_ms,
    }]
}

pub struct GrokAdapter {
    inner: AcpAdapter,
}

impl Default for GrokAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl GrokAdapter {
    pub fn new() -> Self {
        Self {
            inner: AcpAdapter::new(profile()),
        }
    }
}

impl Adapter for GrokAdapter {
    fn id(&self) -> ProviderId {
        self.inner.id()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn probe(&self) -> Availability {
        self.inner.probe()
    }

    fn start(
        &self,
        params: StartParams,
        events: Sender<super::AgentEvent>,
    ) -> Result<Box<dyn Live>, AgentError> {
        self.inner.start(params, events)
    }
}

#[cfg(test)]
mod tests {
    use super::{cli_args, parse_billing, GrokAdapter};
    use serde_json::json;
    use crate::agent::Adapter;
    use crate::session::PermissionMode;
    use std::path::PathBuf;

    fn params(mode: PermissionMode) -> crate::agent::StartParams {
        crate::agent::StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: PathBuf::from("/tmp/example"),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: mode,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: None,
            fork_from_native_id: None,
            effort: None,
            location: Default::default(),
        }
    }

    #[test]
    fn capabilities() {
        let a = GrokAdapter::new();
        let caps = a.capabilities();
        assert_eq!(a.id().as_str(), "grok");
        assert!(caps.resume && caps.approvals && caps.interrupt);
        assert!(!caps.fork && !caps.rate_limits && caps.steer);
    }

    #[test]
    fn all_permission_modes_use_the_same_acp_startup() {
        assert_eq!(
            cli_args(&params(PermissionMode::Supervised)),
            ["agent", "--no-leader", "stdio"]
        );
        assert_eq!(
            cli_args(&params(PermissionMode::FullAccess)),
            ["agent", "--no-leader", "stdio"]
        );
        assert_eq!(
            cli_args(&params(PermissionMode::Auto)),
            ["agent", "--no-leader", "stdio"]
        );
    }

    #[test]
    fn billing_percent_and_period_become_one_window() {
        let weekly = parse_billing(&json!({
            "config": {"creditUsagePercent": 37.5, "currentPeriod": {
                "type": "USAGE_PERIOD_TYPE_WEEKLY", "start": "2026-11-16T00:00:00Z", "end": "2026-11-23T00:00:00Z"}},
            "subscription_tier": "SuperGrok"
        }));
        assert_eq!(weekly.len(), 1);
        assert_eq!((weekly[0].label.as_str(), weekly[0].used_percent, weekly[0].window_minutes), ("7d", 37.5, Some(10_080)));
        assert_eq!(weekly[0].resets_at_ms, crate::scan::datetime_ms("2026-11-23T00:00:00Z"));

        let legacy = parse_billing(&json!({
            "config": {"monthlyLimit": {"val": 2000}, "used": {"val": 500}, "billingPeriodEnd": "2026-12-01T00:00:00Z"}
        }));
        assert_eq!((legacy[0].label.as_str(), legacy[0].used_percent), ("Monthly", 25.));
        assert!(legacy[0].resets_at_ms.is_some());

        assert!(parse_billing(&json!({"config": {"monthlyLimit": {"val": 2000}}})).is_empty());
        assert!(parse_billing(&json!({"config": {"creditUsagePercent": 10, "currentPeriod": {"type": "USAGE_PERIOD_TYPE_DAILY"}}})).is_empty());
        assert!(parse_billing(&json!({"config": {}})).is_empty());
        assert!(parse_billing(&json!({})).is_empty());
    }
}
