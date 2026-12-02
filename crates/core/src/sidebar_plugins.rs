//! 左サイドバーに表示するプラグイン（組み込み・カスタム Web ページ）の定義と状態保存。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::events::{ensure_dir, save_atomic};
use crate::thread_details::browser_url;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarPosition {
    #[default]
    Top,
    Bottom,
}

impl SidebarPosition {
    pub fn toggle(self) -> Self {
        match self {
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Top => "上",
            Self::Bottom => "下",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarBlock {
    Plugins,
    Hermes,
    Workspaces,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Native,
    WebPage,
}

pub const DOT_ID: &str = "dot";
pub const DOT_URL: &str = "https://chatgpt.com/dots";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginBookmark {
    pub title: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginDescriptor {
    pub id: String,
    pub name: String,
    pub description: String,
    pub kind: PluginKind,
    pub default_url: Option<String>,
    pub icon: Option<String>,
    pub mcp_client: Option<String>,
    pub builtin: bool,
}

pub const BUILTIN_PLUGIN_ORDER: [&str; 8] = [
    "chatgpt", "claude", "gemini", "grok-bot", DOT_ID, "muse", "hermes", "notion",
];

pub fn builtin_plugin_order(id: &str) -> usize {
    BUILTIN_PLUGIN_ORDER
        .iter()
        .position(|builtin| *builtin == id)
        .unwrap_or(BUILTIN_PLUGIN_ORDER.len())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginState {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub collapsed: bool,
    pub hidden: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bookmarks: Vec<PluginBookmark>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarPluginsConfig {
    pub position: SidebarPosition,
    pub collapsed: bool,
    pub hidden: bool,
    pub plugins: BTreeMap<String, PluginState>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub block_order: Vec<SidebarBlock>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugin_order: Vec<String>,
}

impl SidebarPluginsConfig {
    pub fn blocks(&self) -> Vec<SidebarBlock> {
        use SidebarBlock::*;
        let defaults = match self.position {
            SidebarPosition::Top => [Plugins, Hermes, Workspaces],
            SidebarPosition::Bottom => [Workspaces, Plugins, Hermes],
        };
        let mut order = Vec::with_capacity(defaults.len());
        for block in self.block_order.iter().copied().chain(defaults) {
            if !order.contains(&block) {
                order.push(block);
            }
        }
        order
    }

    pub fn place_plugins(&mut self, position: SidebarPosition) {
        if !self.block_order.is_empty() {
            let mut order = self.blocks();
            order.retain(|block| *block != SidebarBlock::Plugins);
            let to = if position == SidebarPosition::Top { 0 } else { order.len() };
            order.insert(to, SidebarBlock::Plugins);
            self.block_order = order;
        }
        self.position = position;
    }

    pub fn ordered_plugins<'a>(&self, descriptors: &'a [PluginDescriptor]) -> Vec<&'a PluginDescriptor> {
        let mut ordered: Vec<_> = descriptors.iter().collect();
        ordered.sort_by_key(|desc| self.plugin_order.iter().position(|id| id == &desc.id)
            .unwrap_or(usize::MAX));
        ordered
    }

    pub fn state(&self, id: &str) -> Option<&PluginState> {
        self.plugins.get(id)
    }

    pub fn state_mut(&mut self, id: &str) -> &mut PluginState {
        self.plugins.entry(id.to_owned()).or_default()
    }
}

pub fn builtins() -> Vec<PluginDescriptor> {
    let mut descriptors = vec![
        PluginDescriptor {
            id: "chatgpt".into(),
            name: "ChatGPT".into(),
            description: "ChatGPT のブラウザページへ接続".into(),
            kind: PluginKind::WebPage,
            default_url: Some("https://chatgpt.com".into()),
            icon: Some("openai".into()),
            mcp_client: None,
            builtin: true,
        },
        PluginDescriptor {
            id: DOT_ID.into(),
            name: "Dot".into(),
            description: "OpenAI Dot のブラウザページへ接続".into(),
            kind: PluginKind::WebPage,
            default_url: Some(DOT_URL.into()),
            icon: Some("openai".into()),
            mcp_client: None,
            builtin: true,
        },
        PluginDescriptor {
            id: "muse".into(),
            name: "Muse".into(),
            description: "Muse のブラウザページへ接続".into(),
            kind: PluginKind::WebPage,
            default_url: Some("https://muse.ai".into()),
            icon: Some("muse".into()),
            mcp_client: Some("muse".into()),
            builtin: true,
        },
        PluginDescriptor {
            id: "grok-bot".into(),
            name: "Grok Bot".into(),
            description: "Grok Bot のブラウザページへ接続".into(),
            kind: PluginKind::WebPage,
            default_url: Some("https://grok.com".into()),
            icon: Some("grok".into()),
            mcp_client: Some("grok".into()),
            builtin: true,
        },
        PluginDescriptor {
            id: "claude".into(),
            name: "Claude".into(),
            description: "Claude のブラウザページへ接続".into(),
            kind: PluginKind::WebPage,
            default_url: Some("https://claude.ai".into()),
            icon: Some("claude".into()),
            mcp_client: None,
            builtin: true,
        },
        PluginDescriptor {
            id: "gemini".into(),
            name: "Gemini".into(),
            description: "Gemini のブラウザページへ接続".into(),
            kind: PluginKind::WebPage,
            default_url: Some("https://gemini.google.com".into()),
            icon: Some("gemini".into()),
            mcp_client: None,
            builtin: true,
        },
    ];
    descriptors.sort_by_key(|desc| builtin_plugin_order(&desc.id));
    descriptors
}

pub fn validate_plugin_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 64
        || id.starts_with('-')
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("プラグイン ID が不正".into());
    }
    Ok(())
}

pub fn validate_web_url(raw: &str) -> Result<String, String> {
    browser_url(raw).ok_or_else(|| "http または https の URL を入力".into())
}

pub fn config_path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("sidebar-plugins.json")
}

pub fn custom_dir(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("sidebar-plugins")
}

pub fn load_config(home: &Path) -> SidebarPluginsConfig {
    let Ok(raw) = fs::read_to_string(config_path(home)) else {
        return SidebarPluginsConfig::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_config(home: &Path, cfg: &SidebarPluginsConfig) -> Result<(), String> {
    let dest = config_path(home);
    let dir = dest.parent().ok_or_else(|| "保存先がありません".to_string())?;
    ensure_dir(dir).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(cfg).map_err(|e| e.to_string())?;
    save_atomic(dir, &dest, &bytes).map_err(|e| e.to_string())
}

// Only apply this desktop edit to the latest copy, which may include a phone edit.
pub fn save_changes(home: &Path, previous: &SidebarPluginsConfig, next: SidebarPluginsConfig) -> Result<(), String> {
    let mut current = load_config(home);
    if previous.position != next.position { current.position = next.position; }
    if previous.block_order != next.block_order { current.block_order = next.block_order; }
    if previous.plugin_order != next.plugin_order { current.plugin_order = next.plugin_order; }
    if previous.collapsed != next.collapsed { current.collapsed = next.collapsed; }
    if previous.hidden != next.hidden { current.hidden = next.hidden; }
    current.plugins.retain(|id, _| !previous.plugins.contains_key(id) || next.plugins.contains_key(id));
    let empty = PluginState::default();
    for (id, state) in next.plugins {
        let before = previous.state(&id).unwrap_or(&empty);
        if before == &state { continue; }
        let after = current.state_mut(&id);
        if before.enabled != state.enabled { after.enabled = state.enabled; }
        if before.url != state.url { after.url = state.url; }
        if before.collapsed != state.collapsed { after.collapsed = state.collapsed; }
        if before.hidden != state.hidden { after.hidden = state.hidden; }
        if before.bookmarks != state.bookmarks { after.bookmarks = state.bookmarks; }
    }
    save_config(home, &current)
}

pub fn load_descriptors(home: &Path, builtins: &[PluginDescriptor]) -> Vec<PluginDescriptor> {
    let mut out = builtins.to_vec();
    let mut seen: BTreeSet<String> = out.iter().map(|d| d.id.clone()).collect();
    let dir = custom_dir(home);
    let Ok(entries) = fs::read_dir(&dir) else {
        return out;
    };
    let mut files: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    files.sort();
    let mut custom = Vec::new();
    for path in files {
        if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<PluginManifest>(&raw) else {
            continue;
        };
        if validate_plugin_id(&manifest.id).is_err() || seen.contains(&manifest.id) {
            continue;
        }
        let name = manifest.name.trim();
        if name.is_empty() {
            continue;
        }
        let Ok(url) = validate_web_url(&manifest.url) else {
            continue;
        };
        seen.insert(manifest.id.clone());
        let description = if manifest.description.trim().is_empty() {
            format!("{name} のブラウザページへ接続")
        } else {
            manifest.description.trim().to_owned()
        };
        custom.push(PluginDescriptor {
            id: manifest.id,
            name: name.to_owned(),
            description,
            kind: PluginKind::WebPage,
            default_url: Some(url),
            icon: None,
            mcp_client: None,
            builtin: false,
        });
    }
    custom.sort_by(|a, b| a.id.cmp(&b.id));
    out.extend(custom);
    out
}

fn slug_id(name: &str, existing: &BTreeSet<String>) -> String {
    let mut base = String::new();
    let mut last_dash = true;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !base.is_empty() {
            base.push('-');
            last_dash = true;
        }
    }
    while base.ends_with('-') {
        base.pop();
    }
    if base.is_empty() {
        base = "plugin".into();
    }
    if base.len() > 48 {
        base.truncate(48);
        while base.ends_with('-') {
            base.pop();
        }
        if base.is_empty() {
            base = "plugin".into();
        }
    }
    if !existing.contains(&base) {
        return base;
    }
    for n in 2.. {
        let candidate = format!("{base}-{n}");
        if !existing.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

pub fn save_custom_manifest(
    home: &Path,
    name: &str,
    raw_url: &str,
    builtins: &[PluginDescriptor],
) -> Result<PluginDescriptor, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("プラグイン名を入力".into());
    }
    let url = validate_web_url(raw_url)?;
    let existing: BTreeSet<String> = load_descriptors(home, builtins).into_iter().map(|d| d.id).collect();
    let id = slug_id(name, &existing);
    let description = format!("{name} のブラウザページへ接続");
    let manifest = PluginManifest {
        id: id.clone(),
        name: name.to_owned(),
        description: description.clone(),
        url: url.clone(),
    };
    let dir = custom_dir(home);
    ensure_dir(&dir).map_err(|e| e.to_string())?;
    let dest = dir.join(format!("{id}.json"));
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    save_atomic(&dir, &dest, &bytes).map_err(|e| e.to_string())?;
    Ok(PluginDescriptor {
        id,
        name: name.to_owned(),
        description,
        kind: PluginKind::WebPage,
        default_url: Some(url),
        icon: None,
        mcp_client: None,
        builtin: false,
    })
}

pub fn remove_custom_manifest(
    home: &Path,
    id: &str,
    builtins: &[PluginDescriptor],
) -> Result<(), String> {
    validate_plugin_id(id)?;
    if builtins.iter().any(|d| d.id == id) {
        return Err("組み込みプラグインは削除できません".into());
    }
    let dir = custom_dir(home);
    let direct = dir.join(format!("{id}.json"));
    if direct.is_file() {
        fs::remove_file(&direct).map_err(|e| e.to_string())?;
    }
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(manifest) = serde_json::from_str::<PluginManifest>(&raw) {
                    if manifest.id == id {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn resolved_url(desc: &PluginDescriptor, state: Option<&PluginState>) -> Option<String> {
    if desc.kind != PluginKind::WebPage {
        return None;
    }
    state
        .and_then(|s| s.url.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| desc.default_url.clone())
}

pub fn host_label(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.to_owned();
    };
    let Some(host) = parsed.host_str() else {
        return url.to_owned();
    };
    let path = parsed.path().trim_end_matches('/');
    if path.is_empty() {
        host.to_owned()
    } else {
        let combined = format!("{host}{path}");
        if combined.len() <= 32 {
            combined
        } else {
            host.to_owned()
        }
    }
}

pub fn probe_url(url: &str) -> Result<u16, String> {
    let valid = validate_web_url(url)?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "接続を確認できません".to_string())?;
    let resp = match client.head(&valid).send() {
        Ok(resp) if matches!(resp.status().as_u16(), 405 | 501) => {
            client.get(&valid).send().map_err(|e| format!("接続できません: {e}"))?
        }
        Ok(resp) => resp,
        Err(_) => client.get(&valid).send().map_err(|e| format!("接続できません: {e}"))?,
    };
    Ok(resp.status().as_u16())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "hisyocode-sidebar-plugins-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn builtins_include_web_pages() {
        let list = builtins();
        let ids: Vec<&str> = list.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["chatgpt", "claude", "gemini", "grok-bot", "dot", "muse"]);
        assert!(list.iter().all(|desc| desc.kind == PluginKind::WebPage));
        assert_eq!(list[0].default_url.as_deref(), Some("https://chatgpt.com"));
        assert_eq!(list[1].default_url.as_deref(), Some("https://claude.ai"));
        assert_eq!(list[2].default_url.as_deref(), Some("https://gemini.google.com"));
        assert_eq!(list[3].default_url.as_deref(), Some("https://grok.com"));
        assert_eq!(list[4].default_url.as_deref(), Some(DOT_URL));
        assert_eq!(list[5].default_url.as_deref(), Some("https://muse.ai"));
        assert!(list
            .iter()
            .filter(|desc| !["grok-bot", "muse"].contains(&desc.id.as_str()))
            .all(|desc| desc.mcp_client.is_none()));
    }

    #[test]
    fn sidebar_order_round_trips_and_unrelated_settings_keep_it() {
        use SidebarBlock::*;

        let home = Tmp::new("order");
        fs::create_dir_all(config_path(&home.0).parent().unwrap()).unwrap();
        fs::write(config_path(&home.0), r#"{"position":"bottom"}"#).unwrap();
        let starting_config = load_config(&home.0);
        assert_eq!(starting_config.blocks(), [Workspaces, Plugins, Hermes]);
        let mut config = starting_config.clone();
        config.block_order = vec![Hermes, Workspaces, Plugins];
        config.plugin_order = vec!["muse".into(), "gemini".into()];
        save_config(&home.0, &config).unwrap();

        let mut unrelated_edit = starting_config.clone();
        unrelated_edit.collapsed = true;
        save_changes(&home.0, &starting_config, unrelated_edit).unwrap();
        let mut restored = load_config(&home.0);
        assert!(restored.collapsed);
        assert_eq!(restored.blocks(), config.block_order);
        let descriptors = builtins();
        let ids = restored.ordered_plugins(&descriptors).into_iter()
            .map(|desc| desc.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, ["muse", "gemini", "chatgpt", "claude", "grok-bot", "dot"]);
        restored.place_plugins(SidebarPosition::Top);
        assert_eq!(restored.blocks(), [Plugins, Hermes, Workspaces]);
    }

    #[test]
    fn config_round_trips_position_collapsed_hidden_and_bookmarks() {
        let home = Tmp::new("cfg");
        assert_eq!(load_config(&home.0), SidebarPluginsConfig::default());

        let mut cfg = SidebarPluginsConfig {
            position: SidebarPosition::Bottom,
            collapsed: true,
            hidden: true,
            ..SidebarPluginsConfig::default()
        };
        cfg.plugins.insert(
            "muse".into(),
            PluginState {
                enabled: true,
                url: Some("https://muse.ai/workspace".into()),
                collapsed: true,
                hidden: false,
                bookmarks: vec![PluginBookmark {
                    title: "ノート".into(),
                    url: "https://muse.ai/notes".into(),
                }],
            },
        );
        save_config(&home.0, &cfg).unwrap();
        let loaded = load_config(&home.0);
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn validates_web_urls_and_normalizes_missing_scheme() {
        assert_eq!(validate_web_url("muse.ai").unwrap(), "https://muse.ai");
        assert_eq!(
            validate_web_url("https://grok.com/bot").unwrap(),
            "https://grok.com/bot"
        );
        assert!(validate_web_url("javascript:alert(1)").is_err());
        assert!(validate_web_url("file:///etc/passwd").is_err());
        assert!(validate_web_url("https://user:pass@muse.ai").is_err());
        assert!(validate_web_url("not a url").is_err());
        assert!(validate_web_url("   ").is_err());
    }

    #[test]
    fn custom_manifests_save_load_skip_invalid_or_builtin_collisions_and_remove() {
        let home = Tmp::new("custom");
        let mut builtins = builtins();
        builtins.insert(0, PluginDescriptor {
            id: "native-demo".into(),
            name: "Native Demo".into(),
            description: String::new(),
            kind: PluginKind::Native,
            default_url: None,
            icon: None,
            mcp_client: None,
            builtin: true,
        });
        let created = save_custom_manifest(&home.0, "My Tool", "example.com/app", &builtins).unwrap();
        assert_eq!(created.id, "my-tool");
        assert_eq!(created.default_url.as_deref(), Some("https://example.com/app"));

        // 重複名は連番 ID になる
        let created2 = save_custom_manifest(&home.0, "My Tool", "https://example.com/v2", &builtins).unwrap();
        assert_eq!(created2.id, "my-tool-2");

        // 不正 JSON / 不正 URL / 組み込み衝突は無視される
        let dir = custom_dir(&home.0);
        fs::write(dir.join("broken.json"), "{").unwrap();
        fs::write(
            dir.join("bad-url.json"),
            r#"{"id":"bad","name":"Bad","url":"javascript:alert(1)"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("collision.json"),
            r#"{"id":"muse","name":"Fake Muse","url":"https://evil.example"}"#,
        )
        .unwrap();

        fs::write(
            dir.join("native-collision.json"),
            r#"{"id":"native-demo","name":"Fake Native","url":"https://evil.example"}"#,
        )
        .unwrap();

        let descs = load_descriptors(&home.0, &builtins);
        assert_eq!(descs[0].kind, PluginKind::Native);
        let ids: Vec<&str> = descs.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "native-demo",
                "chatgpt",
                "claude",
                "gemini",
                "grok-bot",
                "dot",
                "muse",
                "my-tool",
                "my-tool-2"
            ]
        );
        let muse = descs.iter().find(|d| d.id == "muse").unwrap();
        assert_eq!(muse.default_url.as_deref(), Some("https://muse.ai"));

        assert!(remove_custom_manifest(&home.0, "native-demo", &builtins).is_err());
        remove_custom_manifest(&home.0, "my-tool", &builtins).unwrap();
        let after: Vec<String> = load_descriptors(&home.0, &builtins).into_iter().map(|d| d.id).collect();
        assert_eq!(
            after,
            [
                "native-demo",
                "chatgpt",
                "claude",
                "gemini",
                "grok-bot",
                "dot",
                "muse",
                "my-tool-2"
            ]
        );
    }

    #[test]
    fn resolved_url_and_host_label_behave_as_expected() {
        let muse = builtins().into_iter().find(|d| d.id == "muse").unwrap();
        assert_eq!(resolved_url(&muse, None).as_deref(), Some("https://muse.ai"));
        let custom = PluginState {
            enabled: true,
            url: Some("https://muse.ai/custom".into()),
            ..Default::default()
        };
        assert_eq!(
            resolved_url(&muse, Some(&custom)).as_deref(),
            Some("https://muse.ai/custom")
        );
        assert_eq!(host_label("https://muse.ai"), "muse.ai");
        assert_eq!(host_label("https://grok.com/bot"), "grok.com/bot");
        assert_eq!(
            host_label("https://grok.com/bot/12345678-1234-1234-1234-1234567890ab"),
            "grok.com"
        );
    }
}

pub fn hermes_descriptor() -> PluginDescriptor {
        PluginDescriptor {
            id: "hermes".into(),
            name: "Hermes".into(),
            description: "SSH 経由で Hermes Gateway に接続し、会話・送信・承認を操作".into(),
            kind: PluginKind::Native,
            default_url: None,
            icon: Some("hermes".into()),
            mcp_client: Some("hermes".into()),
            builtin: true,
        }
}

pub fn notion_descriptor() -> PluginDescriptor {
        PluginDescriptor {
            id: "notion".into(),
            name: "Notion".into(),
            description: "Notion のページとタスクを表示".into(),
            kind: PluginKind::Native,
            default_url: None,
            icon: Some("notion".into()),
            mcp_client: None,
            builtin: true,
        }
}

pub fn all_builtins() -> Vec<PluginDescriptor> {
    let mut descriptors = builtins();
    descriptors.extend([hermes_descriptor(), notion_descriptor()]);
    descriptors.sort_by_key(|desc| builtin_plugin_order(&desc.id));
    descriptors
}
