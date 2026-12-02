//! リポジトリ内ファイルの既読マーク。ローカルにだけ保存する。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Store {
    /// repo -> 相対パス一覧
    #[serde(default)]
    seen: BTreeMap<String, Vec<String>>,
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("file-seen.json")
}

fn load(home: &Path) -> Store {
    let Ok(raw) = fs::read_to_string(path(home)) else {
        return Store::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save(home: &Path, store: &Store) -> Result<(), String> {
    let dest = path(home);
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(
        dest,
        serde_json::to_string_pretty(store).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

pub fn list(home: &Path, repo: &str) -> Vec<String> {
    load(home)
        .seen
        .get(repo)
        .cloned()
        .unwrap_or_default()
}

pub fn mark(home: &Path, repo: &str, rel: &str) -> Result<Vec<String>, String> {
    if repo.trim().is_empty() || rel.trim().is_empty() {
        return Err("パスがありません".into());
    }
    let mut store = load(home);
    let entry = store.seen.entry(repo.to_string()).or_default();
    if !entry.iter().any(|row| row == rel) {
        entry.push(rel.to_string());
    }
    let listed = entry.clone();
    save(home, &store)?;
    Ok(listed)
}

pub fn unmark(home: &Path, repo: &str, rel: &str) -> Result<Vec<String>, String> {
    let mut store = load(home);
    if let Some(entry) = store.seen.get_mut(repo) {
        entry.retain(|row| row != rel);
    }
    let listed = store.seen.get(repo).cloned().unwrap_or_default();
    save(home, &store)?;
    Ok(listed)
}

pub fn is_seen(home: &Path, repo: &str, rel: &str) -> bool {
    list(home, repo).iter().any(|row| row == rel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-seen-{}-{}",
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
    fn marks_and_unmarks_per_repo() {
        let home = tmp();
        mark(&home, "/tmp/repo", "src/a.rs").unwrap();
        mark(&home, "/tmp/repo", "src/a.rs").unwrap();
        mark(&home, "/tmp/other", "src/a.rs").unwrap();
        assert!(is_seen(&home, "/tmp/repo", "src/a.rs"));
        assert_eq!(list(&home, "/tmp/repo"), vec!["src/a.rs".to_string()]);
        unmark(&home, "/tmp/repo", "src/a.rs").unwrap();
        assert!(!is_seen(&home, "/tmp/repo", "src/a.rs"));
        assert!(is_seen(&home, "/tmp/other", "src/a.rs"));
        let _ = fs::remove_dir_all(&home);
    }
}
