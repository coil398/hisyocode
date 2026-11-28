//! プロバイダーが宣言した権限だけを出す。未宣言なら監督のみ。

use crate::session::PermissionMode;

pub const ALL: [PermissionMode; 4] = [
    PermissionMode::Supervised,
    PermissionMode::AutoEdits,
    PermissionMode::Auto,
    PermissionMode::FullAccess,
];

/// 各アダプタが実際に起動引数へ落とす権限だけを宣言とみなす（アダプタの実装に合わせる）。
/// Codex と Claude は 4 種すべて。Agy は全権の引数だけが公式にあるので 監督 / 全権。
/// Grok は `--always-approve` だけが全権の引数なので 監督 / 全権。
/// それ以外は宣言なし（監督のみ）。
pub fn declared_for(provider: &str) -> Option<Vec<PermissionMode>> {
    match provider {
        "codex" | "claude" => Some(ALL.to_vec()),
        "agy" | "grok" => Some(vec![PermissionMode::Supervised, PermissionMode::FullAccess]),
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
        for provider in ["codex", "claude"] {
            assert_eq!(allowed(declared_for(provider).as_deref()), ALL);
        }
        for provider in ["agy", "grok"] {
            assert_eq!(
                allowed(declared_for(provider).as_deref()),
                [PermissionMode::Supervised, PermissionMode::FullAccess]
            );
        }
        assert_eq!(allowed(declared_for("opencode").as_deref()), [PermissionMode::Supervised]);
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
