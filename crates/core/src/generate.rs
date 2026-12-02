//! コミットメッセージ・PR 説明・ブランチ名の候補。公式の専用プロトコルは使わず、本文抜粋だけ。
//! モデル呼び出しは差し込まない。

const COMMIT_MAX: usize = 72;
const BODY_MAX: usize = 500;
const BRANCH_MAX: usize = 40;
const DEFAULT_PREFIX: &str = "hisyocode/";
const PREFIX_FILE: &str = "branch-prefix.txt";
const INSTRUCTIONS_FILE: &str = "branch-instructions.txt";

fn settings_path(home: &std::path::Path, file: &str) -> std::path::PathBuf {
    home.join(".hisyocode").join(file)
}

/// ブランチ名の接頭辞。未設定は `hisyocode/`。設定で空にもできる。
pub fn branch_prefix(home: &std::path::Path) -> String {
    std::fs::read_to_string(settings_path(home, PREFIX_FILE))
        .map_or_else(|_| DEFAULT_PREFIX.to_owned(), |text| text.trim().to_owned())
}

pub fn save_branch_prefix(home: &std::path::Path, prefix: &str) -> Result<(), String> {
    let prefix = prefix.trim();
    if prefix.chars().any(|ch| ch.is_whitespace() || ch.is_control() || "~^:?*[\\".contains(ch)) || prefix.contains("..") {
        return Err("接頭辞に使えない文字があります".into());
    }
    let path = settings_path(home, PREFIX_FILE);
    std::fs::create_dir_all(path.parent().ok_or("保存先がありません")?).map_err(|e| e.to_string())?;
    std::fs::write(path, prefix).map_err(|e| e.to_string())
}

pub fn branch_instructions(home: &std::path::Path) -> String {
    std::fs::read_to_string(settings_path(home, INSTRUCTIONS_FILE)).unwrap_or_default()
}

pub fn save_branch_instructions(home: &std::path::Path, text: &str) -> Result<(), String> {
    let path = settings_path(home, INSTRUCTIONS_FILE);
    let text = text.trim();
    if text.is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    std::fs::create_dir_all(path.parent().ok_or("保存先がありません")?).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| e.to_string())
}

/// 最初の依頼から付けた仮の名前（接頭辞 + 依頼の先頭、重複時は連番）か。
pub fn is_provisional_branch(home: &std::path::Path, branch: &str, task: &str) -> bool {
    let base = format!("{}{}", branch_prefix(home), branch_name(task).unwrap_or_else(|| "task".into()));
    branch == base
        || branch.strip_prefix(&format!("{base}-")).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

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
    fn branch_settings_round_trip_and_provisional_check() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(branch_prefix(home.path()), "hisyocode/");
        assert!(is_provisional_branch(home.path(), "hisyocode/fix-the-parser", "Fix the parser"));
        assert!(is_provisional_branch(home.path(), "hisyocode/fix-the-parser-2", "Fix the parser"));
        assert!(!is_provisional_branch(home.path(), "hisyocode/parser-fix", "Fix the parser"));
        save_branch_prefix(home.path(), "feat/").unwrap();
        assert_eq!(branch_prefix(home.path()), "feat/");
        assert!(is_provisional_branch(home.path(), "feat/fix-the-parser", "Fix the parser"));
        save_branch_prefix(home.path(), "").unwrap();
        assert_eq!(branch_prefix(home.path()), "");
        assert!(save_branch_prefix(home.path(), "a b").is_err());
        save_branch_instructions(home.path(), " 短く ").unwrap();
        assert_eq!(branch_instructions(home.path()), "短く");
        save_branch_instructions(home.path(), "").unwrap();
        assert!(branch_instructions(home.path()).is_empty());
    }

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
