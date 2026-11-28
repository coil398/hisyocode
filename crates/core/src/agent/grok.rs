//! Grok（`grok` CLI）の ACP アダプタ。
//!
//! `grok agent --no-leader stdio` が ACP v1 を stdio で話す（`grok agent --help`）。
//! initialize の応答は loadSession と sessionCapabilities の list / resume / close を返す。
//! `--no-leader` は共有の leader プロセスに繋がず、このスレッド専用の子を立てる。
//!
//! - `PermissionMode::FullAccess` のときだけ `--always-approve` を `stdio` の前に付ける。
//!   ほかのモードは承認要求を ACP の session/request_permission で受ける。
//! - モデルと推論の強さは `agent` の `--model` / `--reasoning-effort` で渡す。
//! - fork と利用上限イベントは ACP に無いので false。
//!
//! 認証は利用者が `grok login` で済ませる。認証ファイルは読まない。

use super::acp::{AcpAdapter, AcpProfile};
use super::{Adapter, AgentError, Availability, Capabilities, Live, ProviderId, StartParams};
use crate::session::PermissionMode;
use std::sync::mpsc::Sender;

pub fn cli_args(params: &StartParams) -> Vec<String> {
    let mut args: Vec<String> = vec!["agent".into(), "--no-leader".into()];
    if let Some(model) = params.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        args.push("--model".into());
        args.push(model.into());
    }
    if let Some(effort) = params.effort.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
        args.push("--reasoning-effort".into());
        args.push(effort.into());
    }
    if matches!(params.permission_mode, PermissionMode::FullAccess) {
        args.push("--always-approve".into());
    }
    args.push("stdio".into());
    args
}

pub fn profile() -> AcpProfile {
    AcpProfile {
        id: "grok",
        program: "grok",
        steer: false,
        resume_method: Some("session/resume"),
        images: true,
        fork: false,
        rate_limits: false,
        args: cli_args,
    }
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
    use super::{cli_args, GrokAdapter};
    use crate::agent::Adapter;
    use crate::session::PermissionMode;
    use std::path::PathBuf;

    fn params(mode: PermissionMode, model: Option<&str>, effort: Option<&str>) -> crate::agent::StartParams {
        crate::agent::StartParams {
            cwd: PathBuf::from("/tmp/example"),
            additional_folders: Vec::new(),
            model: model.map(Into::into),
            permission_mode: mode,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            effort: effort.map(Into::into),
            location: Default::default(),
        }
    }

    #[test]
    fn capabilities() {
        let a = GrokAdapter::new();
        let caps = a.capabilities();
        assert_eq!(a.id().as_str(), "grok");
        assert!(caps.resume && caps.approvals && caps.interrupt);
        assert!(!caps.fork && !caps.rate_limits && !caps.steer);
    }

    #[test]
    fn args_put_options_before_stdio() {
        assert_eq!(
            cli_args(&params(PermissionMode::Supervised, None, None)),
            ["agent", "--no-leader", "stdio"]
        );
        assert_eq!(
            cli_args(&params(PermissionMode::FullAccess, Some("grok-4.7"), Some("high"))),
            ["agent", "--no-leader", "--model", "grok-4.7", "--reasoning-effort", "high", "--always-approve", "stdio"]
        );
        assert_eq!(
            cli_args(&params(PermissionMode::Auto, Some("  "), None)),
            ["agent", "--no-leader", "stdio"]
        );
    }
}
