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
    if !context.conversation.is_empty() {
        prompt.push_str("--- 会話の抜粋（変更の意図の参考） ---\n");
        prompt.push_str(&context.conversation);
        prompt.push('\n');
    }
    prompt.push_str("--- コミット ---\n");
    prompt.push_str(context.log.trim());
    prompt.push_str("\n--- 差分 ---\n");
    prompt.push_str(&context.diff);
    prompt
}

pub fn commit_draft_prompt(stat: &str, diff: &str, conversation: &str) -> String {
    let mut prompt = String::from(
        "次のステージした変更から短い日本語のコミットメッセージを 1 件書いてください。\n\
         1 行目に件名（50〜72 字程度、句点なし）。必要なら 2 行目を空行にして 3 行目以降に簡潔な箇条書きの本文を書く。前置きやコードブロックは書かない。\n",
    );
    if !conversation.is_empty() {
        prompt.push_str("--- 会話の抜粋（変更の意図の参考） ---\n");
        prompt.push_str(conversation);
        prompt.push('\n');
    }
    prompt.push_str("--- 変更の概要 ---\n");
    prompt.push_str(stat);
    prompt.push_str("\n--- 差分 ---\n");
    prompt.push_str(diff);
    prompt
}

pub fn parse_commit_draft(output: &str) -> Option<String> {
    let output = output.trim();
    let output = output.strip_prefix("```")
        .and_then(|rest| rest.split_once('\n'))
        .map_or(output, |(_, rest)| rest.trim_end_matches("```").trim());
    let output = output.trim();
    let wrappers = [("\"", "\""), ("'", "'"), ("`", "`"), ("「", "」"), ("『", "』"), ("“", "”")];
    let output = wrappers.iter().find_map(|(open, close)| {
        output.strip_prefix(open).and_then(|inner| inner.strip_suffix(close)).map(str::trim)
    }).unwrap_or(output);
    (!output.is_empty()).then(|| output.to_owned())
}

#[cfg(test)]
#[test]
fn parse_commit_draft_keeps_body_and_strips_wrapping() {
    let message = "差分を保存\n\n- ファイルを追加";
    assert_eq!(parse_commit_draft(&format!("  ```text\n「{message}」\n```\n")).as_deref(), Some(message));
    assert_eq!(parse_commit_draft("『差分を保存』").as_deref(), Some("差分を保存"));
    assert_eq!(parse_commit_draft("「「応答済み」の見出しを追加」").as_deref(), Some("「応答済み」の見出しを追加"));
    assert_eq!(parse_commit_draft("「引用符で終わる『見出し』" ).as_deref(), Some("「引用符で終わる『見出し』"));
    assert_eq!(parse_commit_draft(" ```\n  \"\"\n``` "), None);
    assert_eq!(parse_commit_draft(" \n "), None);
}

/// 会話の末尾から、ユーザーと返答の発言を新しい順に集めて古い順に並べる。
pub fn conversation_excerpt(session: &crate::session::Session) -> String {
    use crate::session::TurnItem;
    const MESSAGES: usize = 6;
    const EACH: usize = 600;
    let mut lines = Vec::new();
    'turns: for turn in session.turns.iter().rev() {
        for item in turn.items.iter().rev() {
            let (who, text) = match item {
                TurnItem::UserMessage { text } if crate::scan::injected_user_turn(text).is_none() => ("ユーザー", text),
                TurnItem::AssistantMessage { text } => ("エージェント", text),
                _ => continue,
            };
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            lines.push(format!("{who}: {}", text.chars().take(EACH).collect::<String>()));
            if lines.len() == MESSAGES {
                break 'turns;
            }
        }
    }
    lines.reverse();
    lines.join("\n")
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

/// 読む順番の案内の一件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuideItem {
    pub path: String,
    pub note: String,
}

const GUIDE_DIFF_MAX: usize = 20 * 1024;

/// 差分の変更ファイルを、読む順に並べて注意点を添えさせる指示。
pub fn guide_prompt(title: &str, body: &str, files: &[crate::pr_diff::DiffFile]) -> String {
    let mut prompt = format!(
        "次の Pull Request を理解する順にレビューしたい。変更ファイルを読む順に並べ、各ファイルで見るべき点や注意点を日本語で一言（40 字以内）添えてください。\n\
         出力は 1 行 1 ファイルで `パス | 一言` の形だけ。最大 12 行。前置き、番号、説明は書かない。パスは下の一覧にあるものだけを使う。\n\
         件名: {title}\n本文: {}\n--- 変更ファイル ---\n",
        body.trim().chars().take(600).collect::<String>()
    );
    for file in files {
        prompt.push_str(&format!("{} (+{} -{})\n", file.path, file.added, file.removed));
    }
    prompt.push_str("--- 差分 ---\n");
    let mut used = 0;
    for file in files.iter().filter(|file| !file.binary) {
        for line in &file.lines {
            let text = format!("{}\n", line.text);
            if used + text.len() > GUIDE_DIFF_MAX {
                return prompt;
            }
            used += text.len();
            prompt.push_str(&text);
        }
    }
    prompt
}

/// `guide_prompt` の返答から、差分にあるファイルだけを順番どおりに取り出す。
pub fn parse_guide(output: &str, files: &[crate::pr_diff::DiffFile]) -> Vec<GuideItem> {
    let mut items: Vec<GuideItem> = Vec::new();
    for line in output.lines() {
        let Some((path, note)) = line.split_once('|') else { continue };
        let plain = path.trim().trim_matches('`');
        let numbered = plain
            .trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | ')' | '-' | '*' | ' '))
            .trim_matches('`')
            .trim();
        let Some(file) = files.iter().find(|file| file.path == plain || file.path == numbered) else { continue };
        if items.iter().any(|item| item.path == file.path) {
            continue;
        }
        items.push(GuideItem { path: file.path.clone(), note: note.trim().to_owned() });
    }
    items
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

    #[test]
    fn splits_generated_pr_text_into_title_and_body() {
        let (title, body) = parse_pr_draft("# 差分を左右に並べる\n\n## 概要\n中身").unwrap();
        assert_eq!(title, "差分を左右に並べる");
        assert_eq!(body, "## 概要\n中身");
        assert!(parse_pr_draft("  \n").is_none());
    }

    #[test]
    fn guide_keeps_only_files_in_the_diff_in_answer_order() {
        use crate::pr_diff::{DiffFile, DiffLine, LineKind};
        let file = |path: &str| DiffFile {
            path: path.into(),
            added: 1,
            removed: 0,
            binary: false,
            lines: vec![DiffLine { kind: LineKind::Add, old: None, new: Some(1), text: "x".into() }],
        };
        let files = [file("src/a.rs"), file("src/b.rs")];
        let items = parse_guide("1. `src/b.rs` | 入口\nsrc/none.rs | 無い\nsrc/a.rs | 本体\nsrc/b.rs | 重複", &files);
        assert_eq!(
            items,
            [
                GuideItem { path: "src/b.rs".into(), note: "入口".into() },
                GuideItem { path: "src/a.rs".into(), note: "本体".into() },
            ]
        );
        assert!(guide_prompt("件名", "本文", &files).contains("src/a.rs (+1 -0)"));
    }
}
