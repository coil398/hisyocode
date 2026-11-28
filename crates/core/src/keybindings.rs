//! ユーザーのキー割り当て。既定の対応表は UI 側。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserBinding {
    pub keys: String,
    pub command: String,
    /// `list` / `composer` / `palette` / `settings` / `find` / `terminal`。空なら常に。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserKeys {
    #[serde(default)]
    pub unassign: Vec<String>,
    #[serde(default)]
    pub bindings: Vec<UserBinding>,
}

pub fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode/keybindings.json")
}

pub fn load(home: &Path) -> UserKeys {
    let Ok(raw) = fs::read_to_string(path(home)) else {
        return UserKeys::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save(home: &Path, keys: &UserKeys) -> Result<(), String> {
    if let Some(dir) = path(home).parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    if keys.unassign.is_empty() && keys.bindings.is_empty() {
        let _ = fs::remove_file(path(home));
        return Ok(());
    }
    fs::write(
        path(home),
        serde_json::to_string_pretty(keys).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}


/// `when` が空、またはフォーカス名と一致するときだけ有効。未知の値は無効。
pub fn when_matches(when: Option<&str>, focus: &str) -> bool {
    let Some(when) = when.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    matches!(
        when,
        "list" | "composer" | "palette" | "settings" | "find" | "terminal"
    ) && when == focus
}

pub fn reset(home: &Path) -> Result<(), String> {
    let _ = fs::remove_file(path(home));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_and_reset() {
        let home = std::env::temp_dir().join(format!(
            "hisyocode-kbind-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let mut keys = UserKeys::default();
        keys.unassign.push("ctrl-k".into());
        save(&home, &keys).unwrap();
        assert_eq!(load(&home).unassign, vec!["ctrl-k".to_string()]);
        reset(&home).unwrap();
        assert!(load(&home).unassign.is_empty());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn when_matches_known_focus_only() {
        assert!(when_matches(None, "composer"));
        assert!(when_matches(Some("composer"), "composer"));
        assert!(!when_matches(Some("composer"), "list"));
        assert!(!when_matches(Some("window"), "window"));
    }
}
