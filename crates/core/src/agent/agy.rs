//! Agy（`agy` CLI）の ACP アダプタ。
//!
//! 公式ドキュメント:
//! - <https://antigravity.google/docs/cli/acp/>
//! - <https://antigravity.google/docs/ide/extensions/acp/>
//!
//! 子プロセスは `agy acp` を `location::build_launch` 経由で起動する。通信は
//! ACP v1。サーバ識別はドキュメント上 "Antigravity ACP Server"。
//!
//! 公式に書かれた能力:
//! - セッションの load / resume / list / close。
//! - 実行中に `session/prompt` を送るとそのターンを steer する。
//! - 承認は Allow と Deny。選択肢の kind は公式 ACP の
//!   `allow_once` / `reject_once` 等に合わせて選ぶ。
//! - 承認方法は ACP のセッション設定と承認応答で適用する。
//! - モデルと思考量はセッションが返す選択肢を使う。
//!
//! fork は公式ページに無いので未対応。利用上限イベントも公式に無いので
//! `rate_limits` は false。
//!
//! 認証は利用者が `agy` または `agy acp --login` で済ませる。認証ファイルは読まない。

use super::acp::{AcpAdapter, AcpProfile, AcpSteer};
use super::{Adapter, AgentError, Availability, Capabilities, Live, ProviderId, StartParams};
use std::sync::mpsc::Sender;

pub fn profile() -> AcpProfile {
    AcpProfile {
        native_instructions: true,
        id: "agy",
        program: "agy",
        steer: AcpSteer::Prompt,
        resume_method: Some("session/resume"),
        images: true,
        fork: false,
        rate_limits: false,
        fixed_args: Vec::new(),
        args: cli_args,
    }
}

pub fn cli_args(params: &StartParams) -> Vec<String> {
    let mut args = vec!["acp".into()];
    args.extend(params.additional_folders.iter().flat_map(|dir| ["--add-dir".into(), dir.clone()]));
    args
}

pub struct AgyAdapter {
    inner: AcpAdapter,
}

impl Default for AgyAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl AgyAdapter {
    pub fn new() -> Self {
        Self {
            inner: AcpAdapter::new(profile()),
        }
    }
}

impl Adapter for AgyAdapter {
    fn native_instructions(&self) -> bool { self.inner.native_instructions() }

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
    use super::{cli_args, AgyAdapter};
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
    fn capabilities_match_official_docs() {
        let caps = AgyAdapter::new().capabilities();
        assert!(caps.resume);
        assert!(caps.steer);
        assert!(caps.interrupt);
        assert!(caps.approvals);
        assert!(caps.models);
        assert!(!caps.fork);
        assert!(!caps.rate_limits);
        assert_eq!(AgyAdapter::new().id().as_str(), "agy");
    }

    #[test]
    fn all_permission_modes_use_the_same_acp_startup() {
        for mode in crate::providers::mode_filter::ALL {
            assert_eq!(cli_args(&params(mode)), ["acp"]);
        }
    }
}
