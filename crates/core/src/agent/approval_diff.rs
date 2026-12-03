//! 承認カードに出す変更内容。`@@` の見出しと `+` `-` ` ` で始まる行にそろえる。

use serde_json::Value;

use super::{bound, ITEM_TEXT_MAX_BYTES};

fn side(out: &mut String, mark: char, text: &str) {
    for line in text.lines() {
        out.push(mark);
        out.push_str(line);
        out.push('\n');
    }
}

/// 一つの置き換え。前後で同じ行は文脈として一度だけ出す。
fn replacement(out: &mut String, path: &str, old: &str, new: &str) {
    let before: Vec<&str> = old.lines().collect();
    let after: Vec<&str> = new.lines().collect();
    let head = before.iter().zip(&after).take_while(|(a, b)| a == b).count();
    let tail = before[head..].iter().rev().zip(after[head..].iter().rev())
        .take_while(|(a, b)| a == b).count();
    out.push_str("@@ ");
    out.push_str(path);
    out.push('\n');
    for line in &before[head.saturating_sub(2)..head] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
    for line in &before[head..before.len() - tail] {
        out.push('-');
        out.push_str(line);
        out.push('\n');
    }
    for line in &after[head..after.len() - tail] {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    for line in &before[before.len() - tail..][..tail.min(2)] {
        out.push(' ');
        out.push_str(line);
        out.push('\n');
    }
}

fn finish(out: String) -> Option<String> {
    let out = out.trim_end().to_owned();
    (!out.is_empty()).then(|| bound(&out, ITEM_TEXT_MAX_BYTES))
}

/// Claude の `Edit` `MultiEdit` `Write` の入力から作る。
pub(super) fn from_tool_input(tool: &str, input: &Value) -> Option<String> {
    let path = input.get("file_path").or_else(|| input.get("path")).and_then(Value::as_str)?;
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let mut out = String::new();
    match tool {
        "Edit" | "StrReplace" => {
            replacement(&mut out, path, &text(input, "old_string")?, &text(input, "new_string")?);
        }
        "MultiEdit" => {
            for edit in input.get("edits")?.as_array()? {
                replacement(&mut out, path, &text(edit, "old_string")?, &text(edit, "new_string")?);
            }
        }
        "Write" => {
            out.push_str("@@ ");
            out.push_str(path);
            out.push('\n');
            side(&mut out, '+', &text(input, "content")?);
        }
        _ => return None,
    }
    finish(out)
}

/// Codex の `applyPatchApproval` の `fileChanges`（パスから変更への対応）から作る。
pub(super) fn from_file_changes(changes: &Value) -> Option<String> {
    let mut out = String::new();
    for (path, change) in changes.as_object()? {
        let content = || change.get("content").and_then(Value::as_str).unwrap_or("");
        match change.get("type").and_then(Value::as_str) {
            Some("add") => {
                out.push_str(&format!("@@ {path}\n"));
                side(&mut out, '+', content());
            }
            Some("delete") => {
                out.push_str(&format!("@@ {path}\n"));
                side(&mut out, '-', content());
            }
            _ => {
                out.push_str(&format!("@@ {path}\n"));
                let patch = change.get("unified_diff").and_then(Value::as_str).unwrap_or("");
                // 先頭の `@@ -a,b +c,d @@` は省き、本文は元の印を使う。
                for line in patch.lines() {
                    if line.starts_with("@@") {
                        continue;
                    }
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }
    finish(out)
}

/// Codex の fileChange 項目の `changes`（`{path, diff, kind}` の配列）から作る。
pub(super) fn from_item_changes(changes: &Value) -> Option<String> {
    let mut out = String::new();
    for change in changes.as_array()? {
        let path = change.get("path").and_then(Value::as_str)?;
        let body = change.get("diff").and_then(Value::as_str).unwrap_or("");
        let kind = change.get("kind");
        let kind = kind.and_then(|kind| kind.as_str().or_else(|| kind.get("type").and_then(Value::as_str)));
        out.push_str(&format!("@@ {path}\n"));
        match kind {
            Some("add") => side(&mut out, '+', body),
            Some("delete") => side(&mut out, '-', body),
            _ => {
                for line in body.lines().filter(|line| !line.starts_with("@@")) {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }
    finish(out)
}

/// ACP の `toolCall.content` にある `{type: "diff", path, oldText, newText}` から作る。
pub(super) fn from_acp_content(content: &Value) -> Option<String> {
    let mut out = String::new();
    for item in content.as_array()? {
        if item.get("type").and_then(Value::as_str) != Some("diff") {
            continue;
        }
        let path = item.get("path").and_then(Value::as_str)?;
        let old = item.get("oldText").and_then(Value::as_str).unwrap_or("");
        let new = item.get("newText").and_then(Value::as_str).unwrap_or("");
        replacement(&mut out, path, old, new);
    }
    finish(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn edit_shows_only_the_changed_lines_with_context() {
        let input = json!({
            "file_path": "src/a.rs",
            "old_string": "a\nb\nc\nd\ne",
            "new_string": "a\nb\nX\nd\ne",
        });
        assert_eq!(
            from_tool_input("Edit", &input).unwrap(),
            "@@ src/a.rs\n a\n b\n-c\n+X\n d\n e"
        );
    }

    #[test]
    fn write_shows_the_new_file_as_added_lines() {
        let input = json!({ "file_path": "n.txt", "content": "one\ntwo\n" });
        assert_eq!(from_tool_input("Write", &input).unwrap(), "@@ n.txt\n+one\n+two");
    }

    #[test]
    fn multi_edit_lists_each_replacement() {
        let input = json!({
            "file_path": "f",
            "edits": [
                { "old_string": "a", "new_string": "b" },
                { "old_string": "c", "new_string": "d" },
            ],
        });
        assert_eq!(from_tool_input("MultiEdit", &input).unwrap(), "@@ f\n-a\n+b\n@@ f\n-c\n+d");
    }

    #[test]
    fn other_tools_and_missing_fields_have_no_diff() {
        assert!(from_tool_input("Bash", &json!({ "command": "ls" })).is_none());
        assert!(from_tool_input("Edit", &json!({ "file_path": "f" })).is_none());
    }

    #[test]
    fn codex_changes_keep_each_kind() {
        let changes = json!({
            "a.txt": { "type": "add", "content": "hi\n" },
            "b.txt": { "type": "update", "unified_diff": "@@ -1 +1 @@\n-x\n+y\n" },
            "c.txt": { "type": "delete", "content": "gone\n" },
        });
        assert_eq!(
            from_file_changes(&changes).unwrap(),
            "@@ a.txt\n+hi\n@@ b.txt\n-x\n+y\n@@ c.txt\n-gone"
        );
    }

    #[test]
    fn acp_diff_content_is_converted() {
        let content = json!([
            { "type": "content", "content": { "type": "text", "text": "x" } },
            { "type": "diff", "path": "p", "oldText": "a", "newText": "b" },
        ]);
        assert_eq!(from_acp_content(&content).unwrap(), "@@ p\n-a\n+b");
    }
}
