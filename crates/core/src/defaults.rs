//! 新規スレッドの既定モデル・effort・service tier・権限。トークンは持たない。

use crate::session::PermissionMode;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs};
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, ProviderDefaults>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl Defaults {
    pub fn provider(&self, id: &str, models: &crate::model_catalog::ModelCatalog) -> ProviderDefaults {
        if let Some(choice) = self.providers.get(id) {
            return choice.clone();
        }
        let provider = crate::provider_login::from_name(id);
        let found = !self.model.is_empty() && provider.is_some_and(|provider| models.entries.iter().any(|entry| {
            crate::provider_login::from_name(&entry.provider) == Some(provider)
                && entry.models.iter().any(|model| model.matches_id(&self.model))
        }));
        if found {
            ProviderDefaults { model: Some(self.model.clone()), effort: Some(self.effort.clone()), account: None }
        } else {
            ProviderDefaults::default()
        }
    }

    pub fn permission_mode(&self) -> PermissionMode {
        match self.permission.as_str() {
            "auto_edits" => PermissionMode::AutoEdits,
            "auto_review" => PermissionMode::AutoReview,
            "auto" => PermissionMode::Auto,
            "full_access" => PermissionMode::FullAccess,
            _ => PermissionMode::Supervised,
        }
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.permission = match mode {
            PermissionMode::Supervised => "supervised",
            PermissionMode::AutoEdits => "auto_edits",
            PermissionMode::AutoReview => "auto_review",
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
    let dir = home.join(".hisyocode");
    crate::events::ensure_dir(&dir).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec_pretty(defaults).map_err(|error| error.to_string())?;
    crate::events::save_atomic(&dir, &path(home), &bytes).map_err(|error| error.to_string())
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
                ..Defaults::default()
            },
        )
        .unwrap();
        let loaded = load(&home);
        assert_eq!(loaded.model, "opus");
        assert_eq!(loaded.service_tier, "flex");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn provider_defaults_match_antigravity_alias() {
        let defaults = Defaults {
            model: "gemini-4-carbon".into(),
            ..Defaults::default()
        };
        let catalog = crate::model_catalog::ModelCatalog {
            entries: vec![crate::model_catalog::ModelList {
                provider: "Antigravity".into(),
                location: crate::agent::location::Location::Native,
                state: crate::model_catalog::ModelState::Ready,
                failure: None,
                fetched_at_ms: Some(1),
                models: vec![crate::model_catalog::Model {
                    id: "gemini-4-carbon".into(),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        assert_eq!(defaults.provider("agy", &catalog).model.as_deref(), Some("gemini-4-carbon"));
    }
}
