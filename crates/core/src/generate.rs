//! コミットメッセージ・PR 説明・ブランチ名の候補。公式の専用プロトコルは使わず、本文抜粋だけ。
//! モデル呼び出しは差し込まない。

const COMMIT_MAX: usize = 72;
const BODY_MAX: usize = 500;
const BRANCH_MAX: usize = 40;

/// 空白を圧縮し、先頭 72 字をコミットの件名にする。
pub fn commit_message(input: &str) -> Option<String> {
    excerpt(input, COMMIT_MAX)
}

/// 空白を圧縮し、先頭 500 字を PR 説明の候補にする。
pub fn pr_body(input: &str) -> Option<String> {
    excerpt(input, BODY_MAX)
}

/// 英数字とハイフンだけのブランチ名。空なら None。
pub fn branch_name(input: &str) -> Option<String> {
    let excerpt = excerpt(input, 80)?;
    let mut out = String::new();
    let mut dash = false;
    for ch in excerpt.chars() {
        let mapped = if ch.is_ascii_alphanumeric() {
            Some(ch.to_ascii_lowercase())
        } else if !out.is_empty() {
            Some('-')
        } else {
            None
        };
        if let Some(ch) = mapped {
            if ch == '-' {
                if dash || out.is_empty() {
                    continue;
                }
                dash = true;
            } else {
                dash = false;
            }
            out.push(ch);
            if out.chars().count() >= BRANCH_MAX {
                break;
            }
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn excerpt(input: &str, max_chars: usize) -> Option<String> {
    let collapsed: String = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut out: String = collapsed.chars().take(max_chars).collect();
    out = out.trim().to_string();
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_commit_pr_and_slug() {
        assert_eq!(
            commit_message("  fix   typo\nin the recap  "),
            Some("fix typo in the recap".into())
        );
        assert!(commit_message(" \n ").is_none());
        let long = "a".repeat(80);
        assert_eq!(commit_message(&long).unwrap().chars().count(), 72);
        assert_eq!(
            pr_body("see this change"),
            Some("see this change".into())
        );
        assert_eq!(
            branch_name("Fix typo in the recap!"),
            Some("fix-typo-in-the-recap".into())
        );
        assert_eq!(branch_name("!!!"), None);
        assert_eq!(branch_name("  Hello___World  ").unwrap(), "hello-world");
        let long_name = branch_name(&"word ".repeat(30)).unwrap();
        assert!(long_name.chars().count() <= BRANCH_MAX);
        assert!(!long_name.ends_with('-'));
        assert!(!long_name.contains("--"));
    }
}
