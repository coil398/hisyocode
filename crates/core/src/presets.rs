//! 新規スレッドのプリセットと、最近使ったフォルダ。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
    /// Codex の速度（normal / priority / ultrafast）。空は既定。
    #[serde(default)]
    pub speed: String,
    #[serde(default)]
    pub permission: String,
    /// 適用したとき入力欄に入る追加の指示。
    #[serde(default)]
    pub instructions: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    presets: Vec<Preset>,
    #[serde(default)]
    recent_folders: Vec<String>,
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("presets.json")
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
    fs::write(dest, serde_json::to_string_pretty(store).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

pub fn list(home: &Path) -> Vec<Preset> {
    load(home).presets
}

pub fn upsert(home: &Path, preset: Preset) -> Result<Vec<Preset>, String> {
    let name = preset.name.trim();
    if name.is_empty() {
        return Err("名前がありません".into());
    }
    let mut store = load(home);
    let preset = Preset { name: name.to_string(), ..preset };
    match store.presets.iter_mut().find(|row| row.name == preset.name) {
        Some(existing) => *existing = preset,
        None => store.presets.push(preset),
    }
    save(home, &store)?;
    Ok(store.presets)
}

pub fn remove(home: &Path, name: &str) -> Result<Vec<Preset>, String> {
    let mut store = load(home);
    store.presets.retain(|row| row.name != name);
    save(home, &store)?;
    Ok(store.presets)
}

pub fn recent_folders(home: &Path) -> Vec<String> {
    load(home).recent_folders
}

pub fn touch_folder(home: &Path, cwd: &str) -> Result<Vec<String>, String> {
    let cwd = cwd.trim();
    if cwd.is_empty() {
        return Err("フォルダがありません".into());
    }
    let mut store = load(home);
    store.recent_folders.retain(|row| row != cwd);
    store.recent_folders.insert(0, cwd.to_string());
    store.recent_folders.truncate(12);
    save(home, &store)?;
    Ok(store.recent_folders)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-presets-{}-{}",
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
    fn upserts_presets_and_remembers_folders() {
        let home = tmp();
        upsert(
            &home,
            Preset {
                name: "docs".into(),
                cwd: "/tmp/docs".into(),
                model: "opus".into(),
                permission: "supervised".into(),
                ..Preset::default()
            },
        )
        .unwrap();
        upsert(
            &home,
            Preset {
                name: "docs".into(),
                cwd: "/tmp/docs2".into(),
                model: "sonnet".into(),
                permission: "auto".into(),
                effort: "high".into(),
                instructions: "短く".into(),
                ..Preset::default()
            },
        )
        .unwrap();
        let listed = list(&home);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].cwd, "/tmp/docs2");
        assert_eq!((listed[0].effort.as_str(), listed[0].instructions.as_str()), ("high", "短く"));
        touch_folder(&home, "/tmp/a").unwrap();
        touch_folder(&home, "/tmp/b").unwrap();
        touch_folder(&home, "/tmp/a").unwrap();
        assert_eq!(recent_folders(&home), vec!["/tmp/a".to_string(), "/tmp/b".to_string()]);
        remove(&home, "docs").unwrap();
        assert!(list(&home).is_empty());
        let _ = fs::remove_dir_all(&home);
    }
}
