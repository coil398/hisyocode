//! Grok（`grok` CLI）の ACP アダプタ。
//!
//! `grok agent --no-leader stdio` が ACP v1 を stdio で話す（`grok agent --help`）。
//! initialize の応答は loadSession と sessionCapabilities の list / resume / close を返す。
//! `--no-leader` は共有の leader プロセスに繋がず、このスレッド専用の子を立てる。
//!
//! - 承認方法は ACP のセッション設定と承認応答で適用する。
//! - モデルと推論の強さは ACP セッションの選択肢を使う。
//! - fork と利用上限イベントは ACP に無いので false。
//!
//! 認証は利用者が `grok login` で済ませる。認証ファイルは読まない。

use super::acp::{AcpAdapter, AcpProfile};
use super::{Adapter, AgentError, Availability, Capabilities, Live, ProviderId, StartParams};
use std::sync::mpsc::Sender;

pub fn cli_args(_: &StartParams) -> Vec<String> {
    vec!["agent".into(), "--no-leader".into(), "stdio".into()]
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
        fixed_args: Vec::new(),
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

    fn params(mode: PermissionMode) -> crate::agent::StartParams {
        crate::agent::StartParams {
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
        assert!(!caps.fork && !caps.rate_limits && !caps.steer);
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
}
