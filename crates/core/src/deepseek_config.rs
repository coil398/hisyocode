//! 内蔵 DeepSeek ハーネスの接続先とモデル設定。

use std::collections::{BTreeMap, HashSet};
use std::{fmt, fs, io, path::Path};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::agent::location::Location;
use crate::model_catalog::Model;
use crate::provider_paths::ProviderPaths;

pub const BACKENDS: [(&str, &str); 5] = [
    ("deepseek", "DeepSeek 公式"),
    ("deepinfra", "DeepInfra"),
    ("opencode-go", "OpenCode Go"),
    ("commandcode", "Command Code"),
    ("custom", "カスタム"),
];

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DeepSeekBackendConfig {
    pub name: String,
    pub price: Option<ApiPrice>,
    pub base_url: String,
    pub api_key: String,
    pub api_key_env: String,
    pub default_model: String,
    pub models: Vec<String>,
}

/// USD per million tokens.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct ApiPrice {
    pub input: f64,
    pub output: f64,
}

impl ApiPrice {
    pub fn effective(self) -> Option<f64> {
        let total = self.input + self.output;
        (self.input >= 0.0 && self.output >= 0.0 && total.is_finite()).then_some(total)
    }
}

impl fmt::Debug for DeepSeekBackendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeepSeekBackendConfig")
            .field("api_key", &"***")
            .field("model_count", &self.models.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DeepSeekConfig {
    pub active_backend: String,
    pub backends: BTreeMap<String, DeepSeekBackendConfig>,
    pub priority: Vec<String>,
    pub routing_enabled: bool,
}

impl Default for DeepSeekConfig {
    fn default() -> Self {
        let preset = |base_url: &str, api_key_env: &str, default_model: &str, models: &[&str]| {
            DeepSeekBackendConfig {
                base_url: base_url.into(),
                api_key_env: api_key_env.into(),
                default_model: default_model.into(),
                models: models.iter().map(|model| (*model).into()).collect(),
                ..Default::default()
            }
        };
        Self {
            active_backend: "deepseek".into(),
            priority: Vec::new(),
            routing_enabled: true,
            backends: BTreeMap::from([
                (
                    "deepseek".into(),
                    preset(
                        "https://api.deepseek.com",
                        "DEEPSEEK_API_KEY",
                        "deepseek-chat",
                        &[
                            "deepseek-chat",
                            "deepseek-reasoner",
                            "deepseek-v4-pro",
                            "deepseek-flash",
                        ],
                    ),
                ),
                (
                    "deepinfra".into(),
                    preset(
                        "https://api.deepinfra.com/v1/openai",
                        "DEEPINFRA_API_KEY",
                        "deepseek-ai/DeepSeek-V3.2",
                        &[
                            "deepseek-ai/DeepSeek-V4.1-Flash",
                            "deepseek-ai/DeepSeek-V4-Pro",
                            "deepseek-ai/DeepSeek-V3.2",
                            "deepseek-ai/DeepSeek-R1-0528",
                        ],
                    ),
                ),
                (
                    "opencode-go".into(),
                    preset(
                        "https://opencode.ai/inference/go/openai/v1",
                        "OPENCODE_API_KEY",
                        "deepseek-v4-pro",
                        &["deepseek-v4-pro", "deepseek-v4.1-flash"],
                    ),
                ),
                (
                    "commandcode".into(),
                    preset(
                        "https://api.commandcode.ai/provider/v1",
                        "CMD_API_KEY",
                        "deepseek/deepseek-v4-pro",
                        &[
                            "deepseek/deepseek-v4-pro",
                            "deepseek/deepseek-v4.1-flash",
                            "deepseek/deepseek-v4.1-flash-fast",
                            "deepseek/deepseek-v4-flash",
                            "deepseek/deepseek-v4-flash-fast",
                        ],
                    ),
                ),
                (
                    "custom".into(),
                    preset("", "DEEPSEEK_CUSTOM_API_KEY", "", &[]),
                ),
            ]),
        }
    }
}

pub fn load(home: &Path) -> Result<DeepSeekConfig, String> {
    let raw = match fs::read(home.join(".hisyocode/deepseek.json")) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(DeepSeekConfig::default());
        }
        Err(_) => return Err("DeepSeek の設定を読み込めませんでした".into()),
    };
    let invalid = || "DeepSeek の設定の形式が正しくありません".to_string();
    let mut json: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| invalid())?;
    if let Some(backends) = json
        .get_mut("backends")
        .and_then(serde_json::Value::as_object_mut)
    {
        for (id, backend) in DeepSeekConfig::default().backends {
            let defaults = serde_json::to_value(backend).map_err(|_| invalid())?;
            let fields = backends
                .entry(id)
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                .ok_or_else(invalid)?;
            for (name, value) in defaults.as_object().expect("serialized backend fields") {
                fields.entry(name.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    serde_json::from_value(json).map_err(|_| invalid())
}

pub fn save(home: &Path, cfg: &DeepSeekConfig) -> Result<(), String> {
    let dir = home.join(".hisyocode");
    let bytes =
        serde_json::to_vec_pretty(cfg).map_err(|_| "DeepSeek の設定を変換できませんでした")?;
    crate::events::ensure_dir(&dir)?;
    // save_atomic は Unix で一時ファイルに 0600 を設定してから公開する。
    crate::events::save_atomic(&dir, &dir.join("deepseek.json"), &bytes)?;
    Ok(())
}

pub fn chat_completions_url(base_url: &str) -> Result<Url, String> {
    let base_url = base_url.trim().trim_end_matches('/');
    if base_url.is_empty() {
        return Err("DeepSeek の接続先 URL が設定されていません".into());
    }
    let invalid =
        || "DeepSeek の接続先に有効な HTTP または HTTPS URL を設定してください".to_string();
    let authority = base_url
        .strip_prefix("http://")
        .or_else(|| base_url.strip_prefix("https://"))
        .ok_or_else(invalid)?;
    if authority.is_empty() || authority.starts_with(['/', '\\', '?', '#']) {
        return Err(invalid());
    }
    let mut url = Url::parse(base_url).map_err(|_| invalid())?;
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    let path = url.path().trim_end_matches('/');
    if !path.ends_with("/chat/completions") {
        url.set_path(&format!("{path}/chat/completions"));
    } else if path != url.path() {
        url.set_path(&path.to_string());
    }
    Ok(url)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyStatus {
    Configured,
    Environment(String),
    OpenCodeAuth,
    Missing,
}

impl DeepSeekConfig {
    pub fn active_backend_config(&self) -> Option<&DeepSeekBackendConfig> {
        self.backends.get(&self.active_backend)
    }

    pub fn backend_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.backends.get(id).map(|backend| backend.name.as_str())
            .filter(|name| !name.is_empty())
            .or_else(|| BACKENDS.iter().find_map(|(key, label)| (*key == id).then_some(*label)))
            .unwrap_or(id)
    }

    pub fn ordered_backends(&self) -> Vec<&str> {
        let mut ids: Vec<_> = self.backends.keys().map(String::as_str).collect();
        ids.sort_by(|&a, &b| {
            let rank = |id: &str| self.priority.iter().position(|candidate| candidate == id).unwrap_or(usize::MAX);
            let price = |id: &str| self.backends[id].price.and_then(ApiPrice::effective).unwrap_or(f64::INFINITY);
            rank(a).cmp(&rank(b)).then_with(|| price(a).total_cmp(&price(b)))
        });
        ids
    }

    pub fn routes_through(&self, id: &str) -> bool {
        let backend = &self.backends[id];
        id == self.active_backend || !backend.name.is_empty()
            || backend.price.and_then(ApiPrice::effective).is_some()
    }

    pub fn model_on<'a>(&'a self, id: &str, model: &'a str) -> Option<&'a str> {
        let backend = &self.backends[id];
        if backend.models.is_empty() && backend.default_model.is_empty() {
            return Some(model);
        }
        let candidates = || std::iter::once(backend.default_model.as_str())
            .chain(backend.models.iter().map(String::as_str))
            .map(str::trim).filter(|name| !name.is_empty());
        fn model_name(id: &str) -> &str {
            id.rsplit('/').next().unwrap_or(id)
        }
        candidates().find(|&name| name == model).or_else(|| {
            candidates().find(|name| model_name(name).eq_ignore_ascii_case(model_name(model)))
        })
    }

    pub fn catalog_models(&self) -> Vec<Model> {
        let mut seen = HashSet::new();
        std::iter::once(self.active_backend.as_str())
            .chain(self.ordered_backends().into_iter().filter(|id| {
                self.routing_enabled && *id != self.active_backend && self.routes_through(id)
            }))
            .filter_map(|id| self.backends.get(id))
            .flat_map(|backend| std::iter::once(backend.default_model.as_str())
                .chain(backend.models.iter().map(String::as_str)))
            .map(str::trim)
            .filter(|id| !id.is_empty() && seen.insert(*id))
            .enumerate()
            .map(|(index, id)| Model {
                id: id.into(),
                name: id.into(),
                is_default: index == 0,
                ..Model::default()
            })
            .collect()
    }

    pub fn api_key_status(&self, home: &Path, location: &Location) -> ApiKeyStatus {
        self.key_and_source(home, location)
            .map_or(ApiKeyStatus::Missing, |(_, source)| source)
    }

    pub fn resolve_api_key(&self, home: &Path, location: &Location) -> Option<String> {
        self.key_and_source(home, location).map(|(key, _)| key)
    }

    fn key_and_source(&self, home: &Path, location: &Location) -> Option<(String, ApiKeyStatus)> {
        self.backend_key_and_source(&self.active_backend, home, location)
    }

    pub fn backend_key_and_source(
        &self, id: &str, home: &Path, location: &Location,
    ) -> Option<(String, ApiKeyStatus)> {
        resolve_api_key_with(id, self.backends.get(id)?, |key| std::env::var(key).ok(), || {
            let paths = ProviderPaths::resolve(home, location).ok()?;
            let raw = fs::read(paths.opencode_data().join("auth.json")).ok()?;
            let json: serde_json::Value = serde_json::from_slice(&raw).ok()?;
            Some(json.get(id)?.get("key")?.as_str()?.to_owned())
        })
    }

    pub fn backend_key_statuses(&self, home: &Path, location: &Location) -> BTreeMap<String, ApiKeyStatus> {
        self.backends.keys().map(|id| {
            let status = self.backend_key_and_source(id, home, location)
                .map_or(ApiKeyStatus::Missing, |(_, status)| status);
            (id.clone(), status)
        }).collect()
    }

}

pub fn resolve_api_key_with(
    backend_id: &str,
    backend: &DeepSeekBackendConfig,
    env: impl Fn(&str) -> Option<String>,
    opencode_key: impl FnOnce() -> Option<String>,
) -> Option<(String, ApiKeyStatus)> {
    let nonempty = |value: String| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    if let Some(key) = nonempty(backend.api_key.clone()) {
        return Some((key, ApiKeyStatus::Configured));
    }
    let names: &[&str] = if backend_id == "commandcode" && matches!(backend.api_key_env.trim(), "" | "CMD_API_KEY") {
        &["CMD_API_KEY", "COMMANDCODE_API_KEY", "COMMAND_CODE_API_KEY"]
    } else { match backend.api_key_env.trim() {
        "" if backend_id == "custom" => &["DEEPSEEK_CUSTOM_API_KEY", "DEEPSEEK_API_KEY"],
        "" => &[],
        name => &[name],
    }};
    if let Some((name, key)) = names.iter().find_map(|name| env(name).and_then(nonempty).map(|key| (*name, key))) {
        return Some((key, ApiKeyStatus::Environment(name.to_owned())));
    }
    if matches!(backend_id, "opencode-go" | "commandcode") {
        return opencode_key()
            .and_then(nonempty)
            .map(|key| (key, ApiKeyStatus::OpenCodeAuth));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn presets_and_chat_urls() {
        let home = tempfile::tempdir().unwrap();
        let cfg = load(home.path()).unwrap();
        assert_eq!(cfg.backends.len(), 5);
        for (id, url, env, model, count) in [
            (
                "deepseek",
                "https://api.deepseek.com",
                "DEEPSEEK_API_KEY",
                "deepseek-chat",
                4,
            ),
            (
                "deepinfra",
                "https://api.deepinfra.com/v1/openai",
                "DEEPINFRA_API_KEY",
                "deepseek-ai/DeepSeek-V3.2",
                4,
            ),
            (
                "opencode-go",
                "https://opencode.ai/inference/go/openai/v1",
                "OPENCODE_API_KEY",
                "deepseek-v4-pro",
                2,
            ),
            ("commandcode", "https://api.commandcode.ai/provider/v1", "CMD_API_KEY", "deepseek/deepseek-v4-pro", 5),
            ("custom", "", "DEEPSEEK_CUSTOM_API_KEY", "", 0),
        ] {
            let entry = &cfg.backends[id];
            assert_eq!(entry.base_url, url);
            assert_eq!(entry.api_key_env, env);
            assert_eq!(entry.default_model, model);
            assert_eq!(entry.models.len(), count);
        }
        for base in [
            "https://host.test/v1",
            "https://host.test/v1/",
            "https://host.test/v1/chat/completions",
            "https://host.test/v1/chat/completions///",
        ] {
            assert_eq!(
                chat_completions_url(base).unwrap().as_str(),
                "https://host.test/v1/chat/completions"
            );
        }
        assert_eq!(
            chat_completions_url("http://localhost:80").unwrap().path(),
            "/chat/completions"
        );
        assert_eq!(chat_completions_url(&cfg.backends["commandcode"].base_url).unwrap().as_str(), "https://api.commandcode.ai/provider/v1/chat/completions");
        for base in [
            "",
            "host.test",
            "https://",
            "https:///host.test",
            "ftp://host.test",
            "https://bad host",
        ] {
            assert!(chat_completions_url(base).is_err(), "{base}");
        }
    }

    #[test]
    fn config_round_trip_private_and_presets_are_merged() {
        let home = tempfile::tempdir().unwrap();
        let mut cfg = DeepSeekConfig::default();
        cfg.active_backend = "custom".into();
        let custom = cfg.backends.get_mut("custom").unwrap();
        custom.api_key = "fake-config-key".into();
        custom.default_model = "extra-model".into();
        custom.models = vec!["model".into()];
        save(home.path(), &cfg).unwrap();
        assert_eq!(load(home.path()).unwrap(), cfg);
        assert!(!format!("{cfg:?}").contains("fake-config-key"));
        let path = home.path().join(".hisyocode/deepseek.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::write(
            path,
            json!({
                "active_backend": "deepinfra",
                "backends": {
                    "deepinfra": {"models": ["one"], "api_key_env": ""},
                    "extra": {"base_url": "https://other.test", "models": ["other"]},
                }
            })
            .to_string(),
        )
        .unwrap();
        let merged = load(home.path()).unwrap();
        assert_eq!(merged.backends.len(), 6);
        assert_eq!(merged.backends["opencode-go"], cfg.backends["opencode-go"]);
        assert_eq!(merged.backends["deepinfra"].api_key_env, "");
        assert_eq!(merged.backends["deepinfra"].models, ["one"]);
        assert_eq!(
            merged.backends["deepinfra"].base_url,
            cfg.backends["deepinfra"].base_url
        );
        assert_eq!(
            merged
                .catalog_models()
                .into_iter()
                .map(|model| model.id)
                .collect::<Vec<_>>(),
            ["deepseek-ai/DeepSeek-V3.2", "one"]
        );
        assert_eq!(
            cfg.catalog_models()
                .into_iter()
                .map(|model| model.id)
                .collect::<Vec<_>>(),
            ["extra-model", "model"]
        );
    }

    #[test]
    fn api_key_precedence_and_opencode_file() {
        let home = tempfile::tempdir().unwrap();
        let mut cfg = DeepSeekConfig::default();
        cfg.active_backend = "opencode-go".into();
        let auth = ProviderPaths::resolve(home.path(), &Location::Native)
            .unwrap()
            .opencode_data()
            .join("auth.json");
        fs::create_dir_all(auth.parent().unwrap()).unwrap();
        fs::write(&auth, br#"{"opencode-go":{"key":" fake-opencode-key "}}"#).unwrap();
        let backend = cfg.backends.get_mut("opencode-go").unwrap();
        // テストプロセスの環境変数に依存しない設定で実ファイルを読む。
        backend.api_key_env.clear();
        assert_eq!(
            cfg.api_key_status(home.path(), &Location::Native),
            ApiKeyStatus::OpenCodeAuth
        );
        assert_eq!(
            cfg.resolve_api_key(home.path(), &Location::Native)
                .as_deref(),
            Some("fake-opencode-key")
        );

        let backend = cfg.backends.get_mut("opencode-go").unwrap();
        backend.api_key_env = "TEST_KEY".into();
        backend.api_key = "  fake-config-key ".into();
        let env = |name: &str| (name == "TEST_KEY").then(|| " fake-env-key ".into());
        assert_eq!(
            resolve_api_key_with("opencode-go", backend, env, || panic!("file not needed")),
            Some(("fake-config-key".into(), ApiKeyStatus::Configured))
        );
        backend.api_key.clear();
        assert_eq!(
            resolve_api_key_with("opencode-go", backend, env, || panic!("file not needed")),
            Some(("fake-env-key".into(), ApiKeyStatus::Environment("TEST_KEY".into())))
        );
        let custom = DeepSeekBackendConfig::default();
        assert_eq!(
            resolve_api_key_with(
                "custom",
                &custom,
                |name| { (name == "DEEPSEEK_API_KEY").then(|| "fake-custom-fallback".into()) },
                || panic!("only OpenCode uses the auth file")
            ),
            Some(("fake-custom-fallback".into(), ApiKeyStatus::Environment("DEEPSEEK_API_KEY".into())))
        );
    }

    #[test]
    fn commandcode_env_precedence_and_models() {
        let mut cfg = DeepSeekConfig::default();
        cfg.active_backend = "commandcode".into();
        let backend = &cfg.backends["commandcode"];
        let keys = [("CMD_API_KEY", "primary"), ("COMMANDCODE_API_KEY", "compat"), ("COMMAND_CODE_API_KEY", "legacy")];
        for (index, expected) in keys.iter().enumerate() {
            let resolved = resolve_api_key_with("commandcode", backend, |name| {
                keys.iter().skip(index).find(|(candidate, _)| *candidate == name).map(|(_, key)| (*key).to_owned())
            }, || panic!("environment key should take precedence"));
            assert_eq!(resolved, Some((expected.1.into(), ApiKeyStatus::Environment(expected.0.into()))));
        }
        assert_eq!(cfg.catalog_models().len(), 5);
        let models = cfg.backends["commandcode"].models.clone();
        assert_eq!(models.len(), 5);
        assert_eq!(cfg.backends["commandcode"].default_model, "deepseek/deepseek-v4-pro");
        cfg.active_backend = "commandcode".into();
        assert_eq!(cfg.catalog_models().len(), 5);
        assert!(cfg.catalog_models()[0].is_default);
    }

    #[test]
    fn commandcode_reads_its_own_opencode_auth_key() {
        let home = tempfile::tempdir().unwrap();
        let auth = ProviderPaths::resolve(home.path(), &Location::Native).unwrap()
            .opencode_data().join("auth.json");
        fs::create_dir_all(auth.parent().unwrap()).unwrap();
        fs::write(&auth, br#"{"opencode-go":{"key":"other-key"},"commandcode":{"key":"commandcode-key"}}"#).unwrap();
        let backend = DeepSeekConfig::default().backends.remove("commandcode").unwrap();
        let result = resolve_api_key_with("commandcode", &backend, |_| None, || {
            let raw = fs::read(&auth).ok()?;
            let json: serde_json::Value = serde_json::from_slice(&raw).ok()?;
            Some(json.pointer("/commandcode/key")?.as_str()?.to_owned())
        });
        assert_eq!(result, Some(("commandcode-key".into(), ApiKeyStatus::OpenCodeAuth)));
    }
}
