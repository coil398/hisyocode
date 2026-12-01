//! 同一ドライバーの複数設定。認証ファイルは読まない。実行ファイルのパスと引数だけを持つ。

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const CORRUPT: &str = "corrupt instances file";
const IO: &str = "instances file";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInstance {
    pub id: String,
    pub provider: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    /// 起動時に渡す環境変数。秘密の置き場にはしない。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_env: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceStore {
    pub version: u32,
    #[serde(default)]
    pub items: Vec<ProviderInstance>,
}

impl Default for InstanceStore {
    fn default() -> Self {
        Self {
            version: 1,
            items: Vec::new(),
        }
    }
}

pub fn path(base: &Path) -> PathBuf {
    base.join(".hisyocode").join("instances.json")
}

impl InstanceStore {
    pub fn load(base: &Path) -> Result<Self, &'static str> {
        let raw = match fs::read_to_string(path(base)) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err(IO),
        };
        let store: Self = serde_json::from_str(&raw).map_err(|_| CORRUPT)?;
        if store.version != 1 {
            return Err(CORRUPT);
        }
        Ok(store)
    }

    pub fn save(&self, base: &Path) -> Result<(), &'static str> {
        let dest = path(base);
        let dir = dest.parent().ok_or(IO)?;
        fs::create_dir_all(dir).map_err(|_| IO)?;
        let mut body = serde_json::to_vec_pretty(self).map_err(|_| IO)?;
        body.push(b'\n');
        let tmp = dir.join("instances.json.tmp");
        let result = (|| {
            let mut file = File::create(&tmp).map_err(|_| IO)?;
            file.write_all(&body).map_err(|_| IO)?;
            file.sync_all().map_err(|_| IO)?;
            fs::rename(&tmp, &dest).map_err(|_| IO)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    pub fn upsert(&mut self, item: ProviderInstance) -> Result<(), &'static str> {
        if item.id.trim().is_empty() || item.provider.trim().is_empty() {
            return Err("invalid request");
        }
        for (key, _) in &item.extra_env {
            let key = key.to_ascii_lowercase();
            if key.contains("token")
                || key.contains("secret")
                || key.contains("password")
                || key.contains("api_key")
                || key.contains("apikey")
                || key.contains("auth")
            {
                return Err("機密情報の変数名は保存できません");
            }
        }
        if let Some(existing) = self.items.iter_mut().find(|row| row.id == item.id) {
            *existing = item;
        } else {
            self.items.push(item);
        }
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|row| row.id != id);
        self.items.len() < before
    }

    pub fn for_provider(&self, provider: &str) -> Vec<&ProviderInstance> {
        self.items
            .iter()
            .filter(|row| row.provider == provider)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "hisyocode-inst-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn upsert_list_remove_and_reload() {
        let tmp = Tmp::new();
        let mut store = InstanceStore::default();
        store
            .upsert(ProviderInstance {
                id: "codex-work".into(),
                provider: "codex".into(),
                label: "work".into(),
                bin: Some("/usr/bin/codex".into()),
                extra_args: vec!["app-server".into()],
                extra_env: Vec::new(),
            })
            .unwrap();
        store
            .upsert(ProviderInstance {
                id: "claude-a".into(),
                provider: "claude".into(),
                label: "a".into(),
                bin: None,
                extra_args: Vec::new(),
                extra_env: Vec::new(),
            })
            .unwrap();
        assert_eq!(store.for_provider("codex").len(), 1);
        store.save(&tmp.0).unwrap();
        let loaded = InstanceStore::load(&tmp.0).unwrap();
        assert_eq!(loaded.items.len(), 2);
        let mut loaded = loaded;
        assert!(loaded.remove("codex-work"));
        assert!(!loaded.remove("missing"));
        assert!(loaded.for_provider("codex").is_empty());
        assert_eq!(InstanceStore::default().items.len(), 0);
    }
}
