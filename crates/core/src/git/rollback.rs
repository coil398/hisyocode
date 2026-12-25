//! 会話の巻き戻しはプロバイダー依存。未対応なら先に拒否する。
//! ファイル復元は `checkpoint::restore_previewed_repos`（worktree スレッドのみ）。

use crate::agent::Capabilities;

/// 公式手順があるプロバイダーだけ `Some`。無いものは配線しない。
pub fn official_method(provider: &str) -> Option<&'static str> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "codex" => Some("thread/revert"),
        "claude" => Some("--resume-session-at"),
        _ => None,
    }
}

/// プロバイダーが rollback を宣言していない、または公式手順が未配線なら Err。
/// 実際の巻き戻しは行わない。実行は `Live::revert`。
pub fn conversation(caps: Capabilities, provider: &str) -> Result<(), String> {
    if official_method(provider) == Some("thread/revert")
        || (caps.rollback && official_method(provider).is_some())
    {
        return Ok(());
    }
    if !caps.rollback {
        return Err(format!(
            "{provider} は会話の巻き戻しに対応していません"
        ));
    }
    Err(format!(
        "{provider} に公式の巻き戻し手順がありません"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_when_the_provider_does_not_declare_rollback() {
        let err = conversation(Capabilities::none(), "opencode").unwrap_err();
        assert_eq!(err, "opencode は会話の巻き戻しに対応していません");
    }

    #[test]
    fn refuses_when_declared_but_no_protocol_is_wired() {
        let err = conversation(Capabilities::all(), "fake").unwrap_err();
        assert_eq!(err, "fake に公式の巻き戻し手順がありません");
    }

    #[test]
    fn accepts_codex_when_declared() {
        conversation(Capabilities::none(), "codex").unwrap();
        assert_eq!(official_method("codex"), Some("thread/revert"));
        assert_eq!(official_method("claude"), Some("--resume-session-at"));
    }
}
