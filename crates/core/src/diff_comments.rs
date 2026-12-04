//! 差分へのローカルコメント。レビューガイドは持たない。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};


#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffComment {
    pub id: String,
    pub file: String,
    pub line: u32,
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
    if let Some(dir) = store_path(home).parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(
        store_path(home),
        serde_json::to_string_pretty(store).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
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
    let file = file.trim();
    let body = body.trim();
    if file.is_empty() {
        return Err("ファイルを入力してください".into());
    }
    if body.is_empty() {
        return Err("本文を入力してください".into());
    }
    if line == 0 {
        return Err("行が不正".into());
    }
    let key = project_key(cwd);
    let mut store = load_store(home);
    let comments = store.comments.entry(key).or_default();
    let comment = DiffComment {
        id: next_id(comments),
        file: file.to_string(),
        line,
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
