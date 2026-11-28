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
//! - `PermissionMode::FullAccess` のときだけ、ドキュメントにある
//!   `--dangerously-skip-permissions` を `acp` の後に付ける。他モード用の
//!   フラグは公式ページに無いので付けない。
//! - モデルと thinking level は、セッション応答の `configOptions` に項目が
//!   出てきたときだけ `session/set_config_option` で渡す。ID はドキュメントに
//!   無いので、応答の category / 名前からだけ取る。
//!
//! fork は公式ページに無いので未対応。利用上限イベントも公式に無いので
//! `rate_limits` は false。
//!
//! 認証は利用者が `agy` または `agy acp --login` で済ませる。認証ファイルは読まない。
//! 箱に `agy` は無い。モックで試験し、実 CLI は未検証。

use super::acp::{AcpAdapter, AcpProfile};
use super::{Adapter, AgentError, Availability, Capabilities, Live, ProviderId, StartParams};
use crate::session::PermissionMode;
use std::sync::mpsc::Sender;

fn extra_args(params: &StartParams) -> Vec<String> {
    match params.permission_mode {
        PermissionMode::FullAccess => vec!["--dangerously-skip-permissions".into()],
        PermissionMode::Supervised | PermissionMode::AutoEdits | PermissionMode::Auto => {
            Vec::new()
        }
    }
}

pub fn profile() -> AcpProfile {
    AcpProfile {
        id: "agy",
        program: "agy",
        steer: true,
        resume_method: Some("session/resume"),
        images: true,
        fork: false,
        rate_limits: false,
        args: cli_args,
    }
}

pub fn cli_args(params: &StartParams) -> Vec<String> {
    let mut args = vec!["acp".into()];
    args.extend(extra_args(params));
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
            cwd: PathBuf::from("/tmp/example"),
            additional_folders: Vec::new(),
            model: None,
            permission_mode: mode,
            initial_prompt: None,
            resume_native_id: None,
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
    fn full_access_adds_documented_skip_flag_only() {
        assert_eq!(cli_args(&params(PermissionMode::Supervised)), ["acp"]);
        assert_eq!(cli_args(&params(PermissionMode::AutoEdits)), ["acp"]);
        assert_eq!(cli_args(&params(PermissionMode::Auto)), ["acp"]);
        assert_eq!(
            cli_args(&params(PermissionMode::FullAccess)),
            ["acp", "--dangerously-skip-permissions"]
        );
    }
}
