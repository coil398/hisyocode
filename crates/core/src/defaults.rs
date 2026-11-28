//! 新規スレッドの既定モデル・effort・service tier・権限。トークンは持たない。

use crate::session::PermissionMode;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Defaults {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
    #[serde(default)]
    pub service_tier: String,
    #[serde(default)]
    pub permission: String,
}

impl Defaults {
    pub fn permission_mode(&self) -> PermissionMode {
        match self.permission.as_str() {
            "auto_edits" => PermissionMode::AutoEdits,
            "auto" => PermissionMode::Auto,
            "full_access" => PermissionMode::FullAccess,
            _ => PermissionMode::Supervised,
        }
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.permission = match mode {
            PermissionMode::Supervised => "supervised",
            PermissionMode::AutoEdits => "auto_edits",
            PermissionMode::Auto => "auto",
            PermissionMode::FullAccess => "full_access",
        }.into();
    }
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("defaults.json")
}

pub fn load(home: &Path) -> Defaults {
    let Ok(raw) = fs::read_to_string(path(home)) else {
        return Defaults::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save(home: &Path, defaults: &Defaults) -> Result<(), String> {
    let dest = path(home);
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(
        dest,
        serde_json::to_string_pretty(defaults).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-defaults-{}-{}",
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
    fn default_permission_round_trips_all_choices() {
        let home = tmp();
        let mut defaults = Defaults::default();
        assert_eq!(defaults.permission_mode(), PermissionMode::Supervised);
        for mode in crate::mode_filter::ALL {
            defaults.set_permission_mode(mode.clone());
            save(&home, &defaults).unwrap();
            assert_eq!(load(&home).permission_mode(), mode);
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn save_and_load_defaults() {
        let home = tmp();
        save(
            &home,
            &Defaults {
                model: "opus".into(),
                effort: "high".into(),
                service_tier: "flex".into(),
                permission: "supervised".into(),
            },
        )
        .unwrap();
        let loaded = load(&home);
        assert_eq!(loaded.model, "opus");
        assert_eq!(loaded.service_tier, "flex");
        let _ = fs::remove_dir_all(&home);
    }
}
