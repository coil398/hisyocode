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

/// PR の件名と本文を書かせる指示。1 行目が件名、空行のあとが本文。
pub fn pr_draft_prompt(context: &crate::pr_open::DraftContext) -> String {
    let mut prompt = format!(
        "次の変更から Pull Request の件名と本文を日本語で書いてください。\n\
         1 行目に件名だけ（60 字以内、句点なし）、2 行目は空行、3 行目以降に本文を書く。前置きや説明は書かない。\n\
         ブランチ: {} → {}\n",
        context.branch, context.base
    );
    if let Some(template) = &context.template {
        prompt.push_str("本文は次のテンプレートの見出しに合わせて埋める。\n--- テンプレート ---\n");
        prompt.push_str(template.trim());
        prompt.push('\n');
    }
    prompt.push_str("--- コミット ---\n");
    prompt.push_str(context.log.trim());
    prompt.push_str("\n--- 差分 ---\n");
    prompt.push_str(&context.diff);
    prompt
}

/// `pr_draft_prompt` の返答を件名と本文に分ける。
pub fn parse_pr_draft(output: &str) -> Option<(String, String)> {
    let output = output.trim();
    let output = output
        .strip_prefix("```")
        .and_then(|rest| rest.split_once('\n'))
        .map_or(output, |(_, rest)| rest.trim_end_matches("```").trim());
    let (title, body) = output.split_once('\n').unwrap_or((output, ""));
    let title = title.trim().trim_start_matches('#').trim().trim_matches(|c| c == '"' || c == '「' || c == '」');
    if title.is_empty() {
        return None;
    }
    Some((title.to_owned(), body.trim().to_owned()))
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

    #[test]
    fn splits_generated_pr_text_into_title_and_body() {
        let (title, body) = parse_pr_draft("# 差分を左右に並べる\n\n## 概要\n中身").unwrap();
        assert_eq!(title, "差分を左右に並べる");
        assert_eq!(body, "## 概要\n中身");
        assert!(parse_pr_draft("  \n").is_none());
    }
}
