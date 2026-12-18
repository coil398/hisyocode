//! プロバイダーが宣言した権限だけを出す。未宣言なら監督のみ。

use crate::session::PermissionMode;

pub const ALL: [PermissionMode; 4] = [
    PermissionMode::Supervised,
    PermissionMode::AutoEdits,
    PermissionMode::Auto,
    PermissionMode::FullAccess,
];

/// ACP の承認方法はセッション設定（auto / accept-edits 等）と承認要求への応答で適用する。
pub fn declared_for(provider: &str) -> Option<Vec<PermissionMode>> {
    match provider {
        "codex" => Some(vec![
            PermissionMode::Supervised, PermissionMode::AutoEdits, PermissionMode::AutoReview,
            PermissionMode::Auto, PermissionMode::FullAccess,
        ]),
        "claude" | "agy" | "deepseek" => Some(ALL.to_vec()),
        "grok" | "cursor" | "devin" | "opencode" | "sakana" => Some(vec![
            PermissionMode::Supervised, PermissionMode::AutoEdits, PermissionMode::FullAccess,
        ]),
        _ => None,
    }
}

pub fn allowed(declared: Option<&[PermissionMode]>) -> Vec<PermissionMode> {
    let modes = match declared {
        Some(list) if !list.is_empty() => list,
        _ => return vec![PermissionMode::Supervised],
    };
    let mut out = Vec::new();
    for mode in modes {
        if !out.contains(mode) {
            out.push(mode.clone());
        }
    }
    out
}

pub fn cycle(current: PermissionMode, allowed: &[PermissionMode]) -> PermissionMode {
    if allowed.is_empty() {
        return PermissionMode::Supervised;
    }
    let Some(index) = allowed.iter().position(|mode| *mode == current) else {
        return allowed[0].clone();
    };
    allowed[(index + 1) % allowed.len()].clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_is_available_for_each_provider_that_supports_it() {
        assert!(declared_for("codex").unwrap().contains(&PermissionMode::AutoReview));
        for provider in ["claude", "agy", "deepseek"] {
            assert_eq!(allowed(declared_for(provider).as_deref()), ALL);
        }
        for provider in ["grok", "cursor", "devin", "opencode", "sakana"] {
            assert_eq!(
                allowed(declared_for(provider).as_deref()),
                [PermissionMode::Supervised, PermissionMode::AutoEdits, PermissionMode::FullAccess]
            );
        }
    }

    #[test]
    fn cycle_visits_all_four_modes() {
        let mut mode = PermissionMode::Supervised;
        for next in ALL.into_iter().cycle().skip(1).take(4) {
            mode = cycle(mode, &ALL);
            assert_eq!(mode, next);
        }
    }
}
