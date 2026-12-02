//! 環境（hisyocode-server 側）が持つ設定の集約。秘密は置かない。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvSettings {
    pub env_name: String,
    #[serde(default)]
    pub values: BTreeMap<String, String>,
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("env-settings.json")
}

pub fn load(home: &Path) -> EnvSettings {
    let Ok(raw) = fs::read_to_string(path(home)) else {
        return EnvSettings::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save(home: &Path, settings: &EnvSettings) -> Result<(), String> {
    if looks_secret_key(&settings.env_name) {
        return Err("機密情報の変数名は保存できません".into());
    }
    for key in settings.values.keys() {
        if looks_secret_key(key) {
            return Err("機密情報の変数名は保存できません".into());
        }
    }
    let dest = path(home);
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(
        dest,
        serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

pub fn set(home: &Path, key: &str, value: &str) -> Result<EnvSettings, String> {
    if looks_secret_key(key) {
        return Err("機密情報の変数名は保存できません".into());
    }
    let mut settings = load(home);
    if value.trim().is_empty() {
        settings.values.remove(key);
    } else {
        settings.values.insert(key.to_string(), value.to_string());
    }
    save(home, &settings)?;
    Ok(settings)
}

pub fn format(settings: &EnvSettings) -> String {
    let name = if settings.env_name.trim().is_empty() {
        "（名前なし）"
    } else {
        settings.env_name.as_str()
    };
    if settings.values.is_empty() {
        return format!("環境設定 {name}: （空）");
    }
    let mut lines = vec![format!("環境設定 {name}")];
    for (key, value) in &settings.values {
        lines.push(format!("- {key}: {value}"));
    }
    lines.join("\n")
}

fn looks_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("token")
        || key.contains("secret")
        || key.contains("password")
        || key.contains("passwd")
        || key.contains("api_key")
        || key.contains("apikey")
        || key.contains("auth")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-envset-{}-{}",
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
    fn stores_plain_keys_and_rejects_secrets() {
        let home = tmp();
        set(&home, "region", "tokyo").unwrap();
        assert!(set(&home, "api_key", "x").is_err());
        let text = format(&load(&home));
        assert!(text.contains("region: tokyo"));
        let _ = fs::remove_dir_all(&home);
    }
}
