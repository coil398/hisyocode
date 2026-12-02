//! フォルダ（プロジェクト）ごとのプロバイダ ON/OFF。既定はすべてオン。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE: &str = "project-providers.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectProviders {
    /// プロジェクト名（cwd 末尾）→ プロバイダ id → 有効。
    #[serde(default)]
    pub projects: BTreeMap<String, BTreeMap<String, bool>>,
}

impl ProjectProviders {
    pub fn load(base: &Path) -> Self {
        let path = path(base);
        let Ok(text) = fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self, base: &Path) -> Result<(), String> {
        let dir = base.join(".hisyocode");
        crate::events::ensure_dir(&dir).map_err(|error| error.to_string())?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        crate::events::save_atomic(&dir, &path(base), &bytes).map_err(|error| error.to_string())
    }

    pub fn is_enabled(&self, project: &str, provider: &str) -> bool {
        self.projects
            .get(project)
            .and_then(|row| row.get(provider))
            .copied()
            .unwrap_or(true)
    }

    pub fn set(&mut self, project: &str, provider: &str, on: bool) {
        self.projects
            .entry(project.to_string())
            .or_default()
            .insert(provider.to_string(), on);
    }

    pub fn enabled<'a>(&self, project: &str, ids: &'a [String]) -> Vec<&'a str> {
        ids.iter()
            .filter(|id| self.is_enabled(project, id))
            .map(|id| id.as_str())
            .collect()
    }
}

fn path(base: &Path) -> PathBuf {
    base.join(".hisyocode").join(FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-pp-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn default_is_enabled_and_persists() {
        let dir = tmp("store");
        let mut store = ProjectProviders::default();
        assert!(store.is_enabled("docs", "claude"));
        store.set("docs", "claude", false);
        assert!(!store.is_enabled("docs", "claude"));
        assert!(store.is_enabled("docs", "codex"));
        store.save(&dir).unwrap();
        let loaded = ProjectProviders::load(&dir);
        assert!(!loaded.is_enabled("docs", "claude"));
        assert!(loaded.is_enabled("docs", "codex"));
        assert!(loaded.is_enabled("other", "claude"));
        let ids = vec!["claude".into(), "codex".into(), "agy".into()];
        assert_eq!(loaded.enabled("docs", &ids), vec!["codex", "agy"]);
        let _ = fs::remove_dir_all(&dir);
    }
}
