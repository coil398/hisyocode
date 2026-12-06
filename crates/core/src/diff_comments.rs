//! 差分へのローカルコメント。レビューガイドは持たない。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CommentSide {
    Old,
    New,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffComment {
    pub id: String,
    pub file: String,
    pub line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<CommentSide>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    pub body: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Store {
    #[serde(default)]
    pub comments: std::collections::BTreeMap<String, Vec<DiffComment>>,
}

fn store_path(home: &Path) -> PathBuf {
    home.join(".hisyocode/diff-comments.json")
}

fn load_store(home: &Path) -> Store {
    let Ok(raw) = fs::read_to_string(store_path(home)) else {
        return Store::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_store(home: &Path, store: &Store) -> Result<(), String> {
    let path = store_path(home);
    let dir = home.join(".hisyocode");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(store).map_err(|e| e.to_string())?;
    crate::events::save_atomic(&dir, &path, &bytes).map_err(str::to_owned)
}

pub fn project_key(cwd: &Path) -> String {
    cwd.canonicalize()
        .unwrap_or_else(|_| cwd.to_path_buf())
        .to_string_lossy()
        .to_string()
}

fn next_id(existing: &[DiffComment]) -> String {
    let max = existing
        .iter()
        .filter_map(|item| item.id.strip_prefix('c').and_then(|s| s.parse::<u32>().ok()))
        .max()
        .unwrap_or(0);
    format!("c{}", max + 1)
}

pub fn list(home: &Path, cwd: &Path) -> Vec<DiffComment> {
    load_store(home)
        .comments
        .get(&project_key(cwd))
        .cloned()
        .unwrap_or_default()
}

pub fn add(home: &Path, cwd: &Path, file: &str, line: u32, body: &str) -> Result<DiffComment, String> {
    add_range(home, cwd, file, line, None, None, None, body)
}

fn normalize_range(start: u32, end: Option<u32>) -> Result<(u32, Option<u32>), String> {
    let end = end.unwrap_or(start);
    if start == 0 || end == 0 {
        return Err("行が不正".into());
    }
    Ok((start.min(end), (start != end).then_some(start.max(end))))
}

pub fn parse_line_range(spec: &str) -> Result<(u32, Option<u32>), String> {
    let parse = |line: &str| {
        if !line.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("行が不正".to_owned());
        }
        line.parse::<u32>().map_err(|_| "行が不正".to_owned())
    };
    match spec.split_once('-') {
        Some((start, end)) => normalize_range(parse(start)?, Some(parse(end)?)),
        None => normalize_range(parse(spec)?, None),
    }
}

pub fn add_range(
    home: &Path, cwd: &Path, file: &str, start_line: u32, end_line: Option<u32>,
    side: Option<CommentSide>, excerpt: Option<&str>, body: &str,
) -> Result<DiffComment, String> {
    let file = file.trim();
    let body = body.trim();
    if file.is_empty() {
        return Err("ファイルを入力してください".into());
    }
    if body.is_empty() {
        return Err("本文を入力してください".into());
    }
    let (line, end_line) = normalize_range(start_line, end_line)?;
    let excerpt = excerpt.filter(|text| !text.trim().is_empty()).map(|text| {
        let text = &text[..text.floor_char_boundary(400)];
        text.lines().take(6).collect::<Vec<_>>().join("\n")
    }).filter(|text| !text.trim().is_empty());
    let key = project_key(cwd);
    let mut store = load_store(home);
    let comments = store.comments.entry(key).or_default();
    let comment = DiffComment {
        id: next_id(comments),
        file: file.to_string(),
        line,
        end_line,
        side,
        excerpt,
        body: body.to_string(),
    };
    comments.push(comment.clone());
    save_store(home, &store)?;
    Ok(comment)
}

pub fn remove(home: &Path, cwd: &Path, id: &str) -> Result<(), String> {
    let key = project_key(cwd);
    let mut store = load_store(home);
    let Some(comments) = store.comments.get_mut(&key) else {
        return Err("コメントがありません".into());
    };
    let before = comments.len();
    comments.retain(|item| item.id != id);
    if comments.len() == before {
        return Err("コメントがありません".into());
    }
    save_store(home, &store)
}

pub fn clear(home: &Path, cwd: &Path) -> Result<usize, String> {
    let mut store = load_store(home);
    let Some(comments) = store.comments.remove(&project_key(cwd)) else { return Ok(0) };
    save_store(home, &store)?;
    Ok(comments.len())
}

/// Remove the comments included in a completed send, preserving later additions.
pub fn remove_sent(home: &Path, cwd: &Path, sent: &[DiffComment]) -> Result<(), String> {
    let mut store = load_store(home);
    let Some(comments) = store.comments.get_mut(&project_key(cwd)) else { return Ok(()) };
    let before = comments.len();
    comments.retain(|comment| !sent.contains(comment));
    if comments.len() != before {
        save_store(home, &store)?;
    }
    Ok(())
}

pub fn location_label(comment: &DiffComment) -> String {
    let mut label = format!("{}:{}", comment.file, comment.line);
    if let Some(end) = comment.end_line {
        label.push_str(&format!("-{end}"));
    }
    if comment.side == Some(CommentSide::Old) {
        label.push_str(" (変更前)");
    }
    label
}

pub fn format_batch_prompt(comments: &[DiffComment]) -> Option<String> {
    if comments.is_empty() {
        return None;
    }
    let mut sorted: Vec<_> = comments.iter().collect();
    sorted.sort_by_key(|item| (&item.file, item.line, item.end_line, &item.id));
    let mut prompt = "次のコメントを確認して、対応してください。".to_owned();
    for comment in sorted {
        prompt.push_str(&format!("\n\n### {}\n{}", location_label(comment), comment.body));
        if let Some(excerpt) = &comment.excerpt {
            prompt.push_str("\n\nコード抜粋");
            for line in excerpt.lines() {
                prompt.push_str("\n    ");
                prompt.push_str(line);
            }
        }
    }
    Some(prompt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-dcomm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn parse_line_range_normalizes_and_rejects_invalid_specs() {
        for (spec, result) in [("12", (12, None)), ("12-15", (12, Some(15))),
            ("15-12", (12, Some(15))), ("12-12", (12, None))]
        {
            assert_eq!(parse_line_range(spec), Ok(result));
        }
        for spec in ["0", "0-12", "12-0", "", "xyz", "1-2-3", "-2", "+2", "1-", "4294967296"] {
            assert!(parse_line_range(spec).is_err(), "{spec}");
        }
    }

    #[test]
    fn ranges_format_in_order_and_clear_only_the_selected_project() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        let other = home.path().join("other");
        let late = add(home.path(), &cwd, "z.rs", 1, "最後").unwrap();
        let excerpt = format!("古い行\n{}", "字".repeat(200));
        let old = add_range(home.path(), &cwd, "a.rs", 15, Some(12), Some(CommentSide::Old), Some(&excerpt), "前").unwrap();
        let early = add_range(home.path(), &cwd, "a.rs", 9, Some(9), Some(CommentSide::New), Some("  \n "), "先").unwrap();
        let same_line = add(home.path(), &cwd, "a.rs", 12, "単一行").unwrap();
        let same_range = add_range(home.path(), &cwd, "a.rs", 12, Some(15), None, Some("1\n2\n3\n4\n5\n6\n7"), "同じ範囲").unwrap();
        add(home.path(), &other, "b.rs", 2, "別フォルダ").unwrap();

        assert_eq!((old.line, old.end_line), (12, Some(15)));
        assert!((398..=400).contains(&old.excerpt.as_ref().unwrap().len()));
        assert_eq!(early.end_line, None);
        assert_eq!(early.excerpt, None);
        assert_eq!(same_range.excerpt.as_deref(), Some("1\n2\n3\n4\n5\n6"));
        assert_eq!(location_label(&old), "a.rs:12-15 (変更前)");
        assert_eq!(location_label(&early), "a.rs:9");
        let rows = list(home.path(), &cwd);
        assert_eq!(rows, [late.clone(), old.clone(), early.clone(), same_line.clone(), same_range.clone()]);
        let prompt = format_batch_prompt(&rows).unwrap();
        let headings = prompt.lines().filter(|line| line.starts_with("###")).collect::<Vec<_>>();
        assert_eq!(headings, ["### a.rs:9", "### a.rs:12", "### a.rs:12-15 (変更前)", "### a.rs:12-15", "### z.rs:1"]);
        assert!(prompt.contains("コード抜粋\n    古い行"));
        assert_eq!(format_batch_prompt(&[]), None);

        remove(home.path(), &cwd, &late.id).unwrap();
        remove_sent(home.path(), &cwd, &[old, late]).unwrap();
        assert_eq!(list(home.path(), &cwd), [early, same_line, same_range]);
        assert_eq!(clear(home.path(), &cwd), Ok(3));
        assert_eq!(clear(home.path(), &cwd), Ok(0));
        assert_eq!(list(home.path(), &other).len(), 1);
    }

    #[test]
    fn loads_legacy_comments_without_range_side_or_excerpt() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        let path = store_path(home.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let json = serde_json::json!({"comments": { (project_key(&cwd)): [
            {"id": "c1", "file": "a.rs", "line": 3, "body": "既存"}
        ]}});
        fs::write(&path, json.to_string()).unwrap();
        let rows = list(home.path(), &cwd);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].end_line, rows[0].side, rows[0].excerpt.as_deref()), (None, None, None));
        assert_eq!(serde_json::to_value(&rows[0]).unwrap(), json["comments"][project_key(&cwd)][0]);
    }

    #[test]
    fn add_list_remove() {
        let home = temp();
        let cwd = home.join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let added = add(&home, &cwd, "src/lib.rs", 12, "ここを確認").unwrap();
        assert_eq!(added.id, "c1");
        assert_eq!(list(&home, &cwd).len(), 1);
        remove(&home, &cwd, "c1").unwrap();
        assert!(list(&home, &cwd).is_empty());
        assert_eq!(add(&home, &cwd, "a.rs", 0, "x").unwrap_err(), "行が不正");
        let _ = fs::remove_dir_all(&home);
    }
}
