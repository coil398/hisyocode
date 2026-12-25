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
    pub features: crate::secretary::extra::Features,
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
        cfg.secretary_runtime = Some(crate::secretary::providers::normalize_runtime_id(&runtime).to_string());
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

pub fn expand_root(home: &Path, spec: &str) -> PathBuf {
    if let Some(rest) = spec.strip_prefix("~/") {
        return home.join(rest);
    }
    if spec == "~" {
        return home.to_path_buf();
    }
    PathBuf::from(spec)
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

