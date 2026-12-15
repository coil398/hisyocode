//! OpenCode の ACP アダプタ。
//!
//! 公式ドキュメント <https://opencode.ai/docs/cli/acp/> に従い、子プロセスは
//! `opencode acp` を `location::build_launch` 経由で起動する。通信は ACP v1。
//!
//! 公式に書かれた能力:
//! - `session/load` / `session/resume` / `session/close` / `session/list` / `session/delete`
//! - 追加フォルダは `additionalDirectories` でセッションの作成・再開時に渡す。
//! - 作業中の送信は `_session/steering` 拡張で次のステップに注入する。
//! - 承認の選択肢は `allow_once` / `allow_always` / `reject_once`。
//! - モデルと effort は、セッション応答の `configOptions` に ID が出たときだけ
//!   `session/set_config_option` で渡す（ドキュメント上の ID は `model` と `effort`）。
//!
//! `session/fork` は OpenCode のドキュメントに出てくるが、公式 ACP v1 スキーマに
//! メソッドが無いので実装しない。
//!
//! 認証は `opencode auth login` を利用者が先に済ませる。認証ファイルは読まない。

use super::acp::{AcpAdapter, AcpProfile, AcpSteer};
use super::{Adapter, AgentError, Availability, Capabilities, Live, ProviderId, StartParams};
use std::sync::mpsc::Sender;

fn cli_args(_: &StartParams) -> Vec<String> {
    vec!["acp".into()]
}

pub fn profile() -> AcpProfile {
    AcpProfile {
        native_instructions: false,
        id: "opencode",
        program: "opencode",
        steer: AcpSteer::Extension("_session/steering"),
        resume_method: Some("session/resume"),
        images: true,
        fork: false,
        rate_limits: false,
        fixed_args: Vec::new(),
        args: cli_args,
    }
}

pub struct OpenCodeAdapter {
    inner: AcpAdapter,
}

impl Default for OpenCodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenCodeAdapter {
    pub fn new() -> Self {
        Self {
            inner: AcpAdapter::new(profile()),
        }
    }
}

impl Adapter for OpenCodeAdapter {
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
    use super::OpenCodeAdapter;
    use crate::agent::Adapter;

    #[test]
    fn capabilities_match_official_docs() {
        let caps = OpenCodeAdapter::new().capabilities();
        assert!(caps.resume);
        assert!(caps.interrupt);
        assert!(caps.approvals);
        assert!(caps.models);
        assert!(caps.steer);
        assert!(!caps.fork);
        assert!(!caps.rate_limits);
        assert_eq!(OpenCodeAdapter::new().id().as_str(), "opencode");
    }
}
