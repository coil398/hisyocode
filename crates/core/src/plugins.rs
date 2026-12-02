use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const CURSOR_DESKTOP_DB: &str = "Cursor/User/globalStorage/state.vscdb";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plugin {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub roots: Vec<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PluginSettings {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub disabled: Vec<String>,
    #[serde(default)]
    pub plugins: BTreeMap<String, PluginSettings>,
    #[serde(default)]
    pub feedback_repo: Option<String>,
    #[serde(default)]
    pub clone_path: Option<String>,
    #[serde(default)]
    pub secretary_runtime: Option<String>,
    #[serde(default)]
    pub secretary_model: Option<String>,
    #[serde(default)]
    pub poll_ms: u64,
    #[serde(default)]
    pub update_ms: u64,
    #[serde(default)]
    pub whip_on: bool,
    #[serde(default)]
    pub whip_keywords: Vec<String>,
    #[serde(default)]
    pub whip_message: String,
    #[serde(default)]
    pub whip_stall_ms: u64,
    #[serde(default)]
    pub whip_check_ms: u64,
    #[serde(default)]
    pub loop_saved: bool,
    // 手編集や旧名で残ったキーも拾う(書き込みは agent_max_age_ms に統一)
    #[serde(default, alias = "agentMaxAgeMs", alias = "seat_max_age_ms")]
    pub agent_max_age_ms: Option<u64>,
    #[serde(default)]
    pub features: crate::extra::Features,
    #[serde(default)]
    pub cursor_api_key: Option<String>,
}

pub fn builtins() -> Vec<Plugin> {
    vec![
        Plugin {
            id: "claude".into(),
            name: "Claude Code".into(),
            kind: "jsonl".into(),
            roots: vec!["~/.claude/projects".into()],
            glob: Some("**/*.jsonl".into()),
            enabled: true,
            model: None,
            effort: None,
            mode: None,
        },
        Plugin {
            id: "codex".into(),
            name: "Codex".into(),
            kind: "jsonl".into(),
            roots: vec!["~/.codex/sessions".into()],
            glob: Some("**/*.jsonl".into()),
            enabled: true,
            model: None,
            effort: None,
            mode: None,
        },
        Plugin {
            id: "opencode".into(),
            name: "OpenCode".into(),
            kind: "opencode-db".into(),
            roots: vec![
                "~/.local/share/opencode".into(),
                "~/.opencode".into(),
            ],
            glob: None,
            enabled: true,
            model: None,
            effort: None,
            mode: None,
        },
        Plugin {
            id: "cursor".into(),
            name: "Cursor".into(),
            kind: "mixed".into(),
            roots: vec![
                "~/.cursor/projects".into(),
                "~/.cursor/chats".into(),
                CURSOR_DESKTOP_DB.into(),
            ],
            glob: None,
            enabled: true,
            model: None,
            effort: None,
            mode: None,
        },
        Plugin {
            id: "grok".into(),
            name: "Grok".into(),
            kind: "jsonl".into(),
            roots: vec!["~/.grok/sessions".into()],
            glob: Some("**/updates.jsonl".into()),
            enabled: true,
            model: None,
            effort: None,
            mode: None,
        },
        Plugin {
            id: "devin".into(),
            name: "Devin".into(),
            kind: "devin-db".into(),
            roots: vec!["~/.local/share/devin/cli".into()],
            glob: None,
            enabled: true,
            model: None,
            effort: None,
            mode: None,
        },
        Plugin {
            id: "agy".into(),
            name: "Antigravity".into(),
            kind: "agy-db".into(),
            roots: vec!["~/.gemini/antigravity-cli".into()],
            glob: None,
            enabled: true,
            model: None,
            effort: None,
            mode: None,
        },
        // SuperAIAgent(sai)はプロジェクトローカル(<repo>/.sai/runs/<id>/run.json)。
        // よく使う root を浅く歩いて .sai/runs を拾う。~/.sai は cwd=~ で実行した場合
        Plugin {
            id: "sai".into(),
            name: "SuperAIAgent".into(),
            kind: "sai-runs".into(),
            roots: vec!["~/ghq".into(), "~/.sai".into()],
            glob: None,
            enabled: true,
            model: None,
            effort: None,
            mode: None,
        },
        Plugin {
            id: "amp".into(),
            name: "Amp".into(),
            kind: "json-dir".into(),
            roots: vec!["~/.local/share/amp/threads".into()],
            glob: Some("*.json".into()),
            enabled: true,
            model: None,
            effort: None,
            mode: None,
        },
        Plugin {
            id: "agents".into(),
            name: "Hisyocode".into(),
            kind: "hisyocode-agents".into(),
            roots: vec!["~/.hisyocode/agents".into()],
            glob: Some("*.json".into()),
            enabled: true,
            model: None,
            effort: None,
            mode: None,
        },
    ]
}

pub fn load(home: &Path) -> Vec<Plugin> {
    let cfg = load_config(home);
    let mut map: std::collections::BTreeMap<String, Plugin> = builtins()
        .into_iter()
        .map(|p| (p.id.clone(), p))
        .collect();
    let extra_dir = home.join(".hisyocode/plugins");
    if let Ok(rd) = fs::read_dir(&extra_dir) {
        for ent in rd.flatten() {
            let path = ent.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(p) = serde_json::from_str::<Plugin>(&raw) {
                    map.insert(p.id.clone(), p);
                }
            }
        }
    }
    map
        .into_values()
        .map(|mut p| {
            if cfg.disabled.iter().any(|d| d == &p.id) {
                p.enabled = false;
            }
            if let Some(s) = cfg.plugins.get(&p.id) {
                if s.model.is_some() {
                    p.model = s.model.clone();
                }
                if s.effort.is_some() {
                    p.effort = s.effort.clone();
                }
                if s.mode.is_some() {
                    p.mode = s.mode.clone();
                }
            }
            p
        })
        .collect()
}

pub fn load_config(home: &Path) -> Config {
    let path = home.join(".hisyocode/config.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Config::default();
    };
    let mut cfg: Config = serde_json::from_str(&raw).unwrap_or_default();
    if let Some(runtime) = cfg.secretary_runtime.take() {
        cfg.secretary_runtime = Some(crate::providers::normalize_runtime_id(&runtime).to_string());
    }
    cfg
}

pub fn save_config(home: &Path, cfg: &Config) -> Result<(), String> {
    let dir = home.join(".hisyocode");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("config.json");
    let bytes = serde_json::to_vec_pretty(cfg).map_err(|e| e.to_string())?;
    crate::events::save_atomic(&dir, &path, &bytes).map_err(|e| e.to_string())
}

pub fn save_plugin_settings(
    id: &str,
    model: Option<String>,
    effort: Option<String>,
    enabled: bool,
    mode: Option<String>,
) -> Result<Vec<Plugin>, String> {
    save_plugin_settings_at(id, model, effort, enabled, mode, &crate::agent::location::Location::Native)
}

pub fn save_plugin_settings_at(
    id: &str,
    model: Option<String>,
    effort: Option<String>,
    enabled: bool,
    mode: Option<String>,
    location: &crate::agent::location::Location,
) -> Result<Vec<Plugin>, String> {
    let home = crate::sys::home_dir();
    let mut cfg = load_config(&home);
    cfg.plugins.insert(
        id.to_string(),
        PluginSettings {
            model: model.as_ref().filter(|s| !s.is_empty()).cloned(),
            effort: effort.as_ref().filter(|s| !s.is_empty()).cloned(),
            mode: mode.as_ref().filter(|s| !s.is_empty()).cloned(),
        },
    );
    cfg.disabled.retain(|d| d != id);
    if !enabled {
        cfg.disabled.push(id.to_string());
    }
    if let Some(m) = mode.as_deref() {
        crate::permit::apply_mode_at(id, m, location)?;
    }
    save_config(&home, &cfg)?;
    Ok(load(&home))
}

pub fn save_secretary_settings(runtime: Option<String>, model: Option<String>) -> Result<(), String> {
    let home = crate::sys::home_dir();
    let mut cfg = load_config(&home);
    if let Some(runtime) = runtime {
        cfg.secretary_runtime = if runtime.is_empty() || runtime == "auto" {
            Some("auto".into())
        } else {
            Some(crate::providers::normalize_runtime_id(&runtime).to_string())
        };
    }
    if let Some(model) = model {
        cfg.secretary_model = if model.trim().is_empty() {
            None
        } else {
            Some(model.trim().to_string())
        };
    }
    save_config(&home, &cfg)
}

pub fn expand_root(home: &Path, spec: &str) -> PathBuf {
    if let Some(rest) = spec.strip_prefix("~/") {
        return home.join(rest);
    }
    if spec == "~" {
        return home.to_path_buf();
    }
    PathBuf::from(spec)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopSettings {
    pub poll_ms: u64,
    pub update_ms: u64,
    pub whip_on: bool,
    pub whip_keywords: Vec<String>,
    pub whip_message: String,
    pub whip_stall_ms: u64,
    pub whip_check_ms: u64,
    pub agent_max_age_ms: u64,
}

pub fn get_loop() -> LoopSettings {
    let home = crate::sys::home_dir();
    loop_settings(load_config(&home))
}

fn loop_settings(c: Config) -> LoopSettings {
    let saved = c.loop_saved;
    LoopSettings {
        poll_ms: if !saved && c.poll_ms == 0 { 60_000 } else { c.poll_ms },
        update_ms: if !saved && c.update_ms == 0 { 300_000 } else { c.update_ms },
        whip_on: c.whip_on,
        whip_keywords: c.whip_keywords,
        whip_message: c.whip_message,
        whip_stall_ms: if c.whip_stall_ms == 0 { 120_000 } else { c.whip_stall_ms },
        whip_check_ms: if c.whip_check_ms == 0 { 30_000 } else { c.whip_check_ms },
        agent_max_age_ms: c.agent_max_age_ms.unwrap_or_default(),
    }
}

pub fn save_loop(s: LoopSettings) -> Result<LoopSettings, String> {
    let home = crate::sys::home_dir();
    let mut cfg = load_config(&home);
    cfg.poll_ms = s.poll_ms;
    cfg.update_ms = s.update_ms;
    cfg.whip_on = s.whip_on;
    cfg.whip_keywords = s.whip_keywords.clone();
    cfg.whip_message = s.whip_message.clone();
    cfg.whip_stall_ms = s.whip_stall_ms;
    cfg.whip_check_ms = s.whip_check_ms;
    cfg.agent_max_age_ms = Some(s.agent_max_age_ms);
    cfg.loop_saved = true;
    save_config(&home, &cfg)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_oauth_runtimes_load_as_cli_routes() {
        let dir = std::env::temp_dir().join(format!(
            "hisyocode-oauth-mig-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let hisyocode = dir.join(".hisyocode");
        fs::create_dir_all(&hisyocode).unwrap();
        let write = |body: &str| fs::write(hisyocode.join("config.json"), body).unwrap();
        write(r#"{"secretary_runtime":"codex-oauth"}"#);
        assert_eq!(load_config(&dir).secretary_runtime.as_deref(), Some("codex"));
        write(r#"{"secretary_runtime":"xai-oauth"}"#);
        assert_eq!(load_config(&dir).secretary_runtime.as_deref(), Some("grok"));
        write(r#"{"secretary_runtime":"  xai-oauth"}"#);
        assert_eq!(load_config(&dir).secretary_runtime.as_deref(), Some("grok"));
        write(r#"{"secretary_runtime":"codex"}"#);
        assert_eq!(load_config(&dir).secretary_runtime.as_deref(), Some("codex"));
        write(r#"{"secretary_runtime":"claude"}"#);
        assert_eq!(load_config(&dir).secretary_runtime.as_deref(), Some("claude"));
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod loop_settings_tests {
    use super::*;

    #[test]
    fn missing_agent_age_is_unlimited_and_explicit_age_is_preserved() {
        let read = |json| loop_settings(serde_json::from_str(json).unwrap()).agent_max_age_ms;
        assert_eq!(read("{}"), 0);
        assert_eq!(read(r#"{"agent_max_age_ms":0}"#), 0);
        assert_eq!(read(r#"{"agent_max_age_ms":10800000}"#), 10_800_000);
    }
}
