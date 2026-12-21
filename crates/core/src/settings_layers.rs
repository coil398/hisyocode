//! 設定の階層: 既定 → ユーザー → 環境 → フォルダ。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::extra::Features;
use crate::plugins;
use crate::sys;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    Default,
    User,
    Environment,
    Project,
}

impl Layer {
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "既定",
            Self::User => "ユーザー",
            Self::Environment => "環境",
            Self::Project => "フォルダ",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayerPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_worktree: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_title: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_pr_link: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggest_prompts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predict_next_sentence: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_settle: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_archive: Option<bool>,
}

impl From<&Features> for LayerPatch {
    fn from(features: &Features) -> Self {
        Self {
            auto_worktree: Some(features.auto_worktree),
            auto_title: Some(features.auto_title),
            auto_pr_link: Some(features.auto_pr_link),
            suggest_prompts: Some(features.suggest_prompts),
            predict_next_sentence: Some(features.predict_next_sentence),
            auto_settle: Some(features.auto_settle),
            auto_compact: Some(features.auto_compact),
            auto_archive: Some(features.auto_archive),
        }
    }
}

impl LayerPatch {
    pub fn get(&self, key: &str) -> Option<bool> {
        match key {
            "worktree" | "auto_worktree" => self.auto_worktree,
            "title" | "auto_title" => self.auto_title,
            "pr" | "auto_pr_link" => self.auto_pr_link,
            "suggest" | "suggest_prompts" => self.suggest_prompts,
            "prediction" | "predict_next_sentence" => self.predict_next_sentence,
            "settle" | "auto_settle" => self.auto_settle,
            "compact" | "auto_compact" => self.auto_compact,
            "archive" | "auto_archive" => self.auto_archive,
            _ => None,
        }
    }

    pub fn set(&mut self, key: &str, value: Option<bool>) -> Result<(), String> {
        match key {
            "worktree" | "auto_worktree" => self.auto_worktree = value,
            "title" | "auto_title" => self.auto_title = value,
            "pr" | "auto_pr_link" => self.auto_pr_link = value,
            "suggest" | "suggest_prompts" => self.suggest_prompts = value,
            "prediction" | "predict_next_sentence" => self.predict_next_sentence = value,
            "settle" | "auto_settle" => self.auto_settle = value,
            "compact" | "auto_compact" => self.auto_compact = value,
            "archive" | "auto_archive" => self.auto_archive = value,
            _ => return Err("機能がありません".into()),
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.auto_worktree.is_none()
            && self.auto_title.is_none()
            && self.auto_pr_link.is_none()
            && self.suggest_prompts.is_none()
            && self.predict_next_sentence.is_none()
            && self.auto_settle.is_none()
            && self.auto_compact.is_none()
            && self.auto_archive.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFlag {
    pub value: bool,
    pub source: Layer,
    pub mixed: bool,
}

impl ResolvedFlag {
    pub fn label(&self, name: &str) -> String {
        if self.mixed {
            format!(
                "{name}: 競合（{}: {}）",
                self.source.label(),
                if self.value { "オン" } else { "オフ" }
            )
        } else if self.source == Layer::Default {
            format!("{name}: {}", if self.value { "オン" } else { "オフ" })
        } else {
            format!(
                "{name}: {}（{}）",
                if self.value { "オン" } else { "オフ" },
                self.source.label()
            )
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub auto_worktree: ResolvedFlag,
    pub auto_title: ResolvedFlag,
    pub auto_pr_link: ResolvedFlag,
    pub suggest_prompts: ResolvedFlag,
    pub predict_next_sentence: ResolvedFlag,
    pub auto_settle: ResolvedFlag,
    pub auto_compact: ResolvedFlag,
    pub auto_archive: ResolvedFlag,
}

impl Resolved {
    pub fn apply_to(&self, features: &mut Features) {
        features.auto_worktree = self.auto_worktree.value;
        features.auto_title = self.auto_title.value;
        features.auto_pr_link = self.auto_pr_link.value;
        features.suggest_prompts = self.suggest_prompts.value;
        features.predict_next_sentence = self.predict_next_sentence.value;
        features.auto_settle = self.auto_settle.value;
        features.auto_compact = self.auto_compact.value;
        features.auto_archive = self.auto_archive.value;
    }

    pub fn get(&self, key: &str) -> Option<&ResolvedFlag> {
        match key {
            "worktree" | "auto_worktree" => Some(&self.auto_worktree),
            "title" | "auto_title" => Some(&self.auto_title),
            "pr" | "auto_pr_link" => Some(&self.auto_pr_link),
            "suggest" | "suggest_prompts" => Some(&self.suggest_prompts),
            "prediction" | "predict_next_sentence" => Some(&self.predict_next_sentence),
            "settle" | "auto_settle" => Some(&self.auto_settle),
            "compact" | "auto_compact" => Some(&self.auto_compact),
            "archive" | "auto_archive" => Some(&self.auto_archive),
            _ => None,
        }
    }
}

pub fn env_path(home: &Path) -> PathBuf {
    home.join(".hisyocode/env-settings.json")
}

pub fn project_path(cwd: &Path) -> PathBuf {
    cwd.join(".hisyocode/settings.json")
}

pub fn load_patch(path: &Path) -> LayerPatch {
    let Ok(raw) = fs::read_to_string(path) else {
        return LayerPatch::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_patch(path: &Path, patch: &LayerPatch) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| "設定の保存先がありません".to_string())?;
    crate::events::ensure_dir(dir).map_err(|e| e.to_string())?;
    if patch.is_empty() {
        let _ = fs::remove_file(path);
        return Ok(());
    }
    let bytes = serde_json::to_vec_pretty(patch).map_err(|e| e.to_string())?;
    crate::events::save_atomic(dir, path, &bytes).map_err(|e| e.to_string())
}

fn user_patch(home: &Path) -> LayerPatch {
    let path = home.join(".hisyocode/config.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return LayerPatch::default();
    };
    let value: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    if let Some(feat) = value.get("features") {
        LayerPatch {
            auto_worktree: feat.get("autoWorktree").and_then(|item| item.as_bool()),
            auto_title: feat.get("autoTitle").and_then(|item| item.as_bool()),
            auto_pr_link: feat.get("autoPrLink").and_then(|item| item.as_bool()),
            suggest_prompts: feat.get("suggestPrompts").and_then(|item| item.as_bool()),
            predict_next_sentence: feat.get("predictNextSentence").and_then(|item| item.as_bool()),
            auto_settle: feat.get("autoSettle").and_then(|item| item.as_bool()),
            auto_compact: feat.get("autoCompact").and_then(|item| item.as_bool()),
            auto_archive: feat.get("autoArchive").and_then(|item| item.as_bool()),
        }
    } else {
        LayerPatch::default()
    }
}

pub fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

fn env_var_patch() -> LayerPatch {
    LayerPatch {
        auto_worktree: std::env::var("HISYOCODE_AUTO_WORKTREE")
            .ok()
            .as_deref()
            .and_then(parse_bool),
        auto_title: std::env::var("HISYOCODE_AUTO_TITLE")
            .ok()
            .as_deref()
            .and_then(parse_bool),
        auto_pr_link: std::env::var("HISYOCODE_AUTO_PR_LINK")
            .ok()
            .as_deref()
            .and_then(parse_bool),
        suggest_prompts: std::env::var("HISYOCODE_SUGGEST_PROMPTS")
            .ok()
            .as_deref()
            .and_then(parse_bool),
        predict_next_sentence: std::env::var("HISYOCODE_PREDICT_NEXT_SENTENCE")
            .ok()
            .as_deref()
            .and_then(parse_bool),
        auto_compact: std::env::var("HISYOCODE_AUTO_COMPACT")
            .ok()
            .as_deref()
            .and_then(parse_bool),
        auto_settle: std::env::var("HISYOCODE_AUTO_SETTLE")
            .ok()
            .as_deref()
            .and_then(parse_bool),
        auto_archive: std::env::var("HISYOCODE_AUTO_ARCHIVE")
            .ok()
            .as_deref()
            .and_then(parse_bool),
    }
}

fn merge_env(file: LayerPatch, vars: LayerPatch) -> LayerPatch {
    LayerPatch {
        auto_worktree: vars.auto_worktree.or(file.auto_worktree),
        auto_title: vars.auto_title.or(file.auto_title),
        auto_pr_link: vars.auto_pr_link.or(file.auto_pr_link),
        suggest_prompts: vars.suggest_prompts.or(file.suggest_prompts),
        predict_next_sentence: vars.predict_next_sentence.or(file.predict_next_sentence),
        auto_settle: vars.auto_settle.or(file.auto_settle),
        auto_compact: vars.auto_compact.or(file.auto_compact),
        auto_archive: vars.auto_archive.or(file.auto_archive),
    }
}

fn resolve_key(defaults: bool, user: Option<bool>, env: Option<bool>, project: Option<bool>) -> ResolvedFlag {
    let explicit = [user, env, project]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let mixed = explicit.windows(2).any(|pair| pair[0] != pair[1]);
    if let Some(value) = project {
        ResolvedFlag { value, source: Layer::Project, mixed }
    } else if let Some(value) = env {
        ResolvedFlag { value, source: Layer::Environment, mixed }
    } else if let Some(value) = user {
        ResolvedFlag { value, source: Layer::User, mixed }
    } else {
        ResolvedFlag { value: defaults, source: Layer::Default, mixed: false }
    }
}

pub fn resolve(cwd: Option<&Path>) -> Resolved {
    resolve_in(&sys::home_dir(), cwd)
}

pub fn resolve_in(home: &Path, cwd: Option<&Path>) -> Resolved {
    let defaults = Features::default();
    let user = user_patch(home);
    let env = merge_env(load_patch(&env_path(home)), env_var_patch());
    let project = cwd
        .map(project_path)
        .map(|path| load_patch(&path))
        .unwrap_or_default();
    Resolved {
        auto_worktree: resolve_key(
            defaults.auto_worktree,
            user.auto_worktree,
            env.auto_worktree,
            project.auto_worktree,
        ),
        auto_title: resolve_key(
            defaults.auto_title,
            user.auto_title,
            env.auto_title,
            project.auto_title,
        ),
        auto_pr_link: resolve_key(
            defaults.auto_pr_link,
            user.auto_pr_link,
            env.auto_pr_link,
            project.auto_pr_link,
        ),
        suggest_prompts: resolve_key(
            defaults.suggest_prompts,
            user.suggest_prompts,
            env.suggest_prompts,
            project.suggest_prompts,
        ),
        predict_next_sentence: resolve_key(
            defaults.predict_next_sentence,
            user.predict_next_sentence,
            env.predict_next_sentence,
            project.predict_next_sentence,
        ),
        auto_settle: resolve_key(
            defaults.auto_settle,
            user.auto_settle,
            env.auto_settle,
            project.auto_settle,
        ),
        auto_compact: resolve_key(
            defaults.auto_compact,
            user.auto_compact,
            env.auto_compact,
            project.auto_compact,
        ),
        auto_archive: resolve_key(
            defaults.auto_archive,
            user.auto_archive,
            env.auto_archive,
            project.auto_archive,
        ),
    }
}

pub fn write_layer(
    home: &Path,
    cwd: Option<&Path>,
    layer: Layer,
    key: &str,
    value: Option<bool>,
) -> Result<(), String> {
    match layer {
        Layer::Default => Err("既定は書き換えません".into()),
        Layer::User => {
            let mut features = plugins::load_config(home).features;
            match key {
                "worktree" | "auto_worktree" => {
                    features.auto_worktree = value.unwrap_or(false);
                }
                "title" | "auto_title" => features.auto_title = value.unwrap_or(true),
                "pr" | "auto_pr_link" => features.auto_pr_link = value.unwrap_or(false),
                "suggest" | "suggest_prompts" => features.suggest_prompts = value.unwrap_or(false),
                "prediction" | "predict_next_sentence" => features.predict_next_sentence = value.unwrap_or(true),
                "settle" | "auto_settle" => features.auto_settle = value.unwrap_or(true),
                "compact" | "auto_compact" => features.auto_compact = value.unwrap_or(false),
                "archive" | "auto_archive" => features.auto_archive = value.unwrap_or(false),
                _ => return Err("機能がありません".into()),
            }
            crate::extra::save_in(home, features)?;
            Ok(())
        }
        Layer::Environment => {
            let path = env_path(home);
            let mut patch = load_patch(&path);
            patch.set(key, value)?;
            save_patch(&path, &patch)
        }
        Layer::Project => {
            let cwd = cwd.ok_or_else(|| "フォルダがありません".to_string())?;
            if !cwd.is_dir() {
                return Err("フォルダがありません".into());
            }
            let path = project_path(cwd);
            let mut patch = load_patch(&path);
            patch.set(key, value)?;
            save_patch(&path, &patch)
        }
    }
}

/// 開いているフォルダがあればフォルダ層、なければユーザー層へ書き込む。
pub fn toggle(home: &Path, cwd: Option<&Path>, key: &str) -> Result<Resolved, String> {
    let resolved = resolve_in(home, cwd);
    let current = resolved.get(key).ok_or_else(|| "機能がありません".to_string())?;
    let next = !current.value;
    let layer = if cwd.map(Path::is_dir).unwrap_or(false) {
        Layer::Project
    } else {
        Layer::User
    };
    write_layer(home, cwd, layer, key, Some(next))?;
    Ok(resolve_in(home, cwd))
}

pub fn reset_layer(home: &Path, cwd: Option<&Path>, layer: Layer) -> Result<(), String> {
    match layer {
        Layer::Default | Layer::User => Err("この層の一括消去はしません".into()),
        Layer::Environment => {
            let _ = fs::remove_file(env_path(home));
            Ok(())
        }
        Layer::Project => {
            let cwd = cwd.ok_or_else(|| "フォルダがありません".to_string())?;
            let _ = fs::remove_file(project_path(cwd));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    fn lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    struct TempHome {
        path: PathBuf,
    }

    impl TempHome {
        fn new() -> Self {
            let path = tempfile::Builder::new().prefix("hisyocode-layers-").tempdir().unwrap().keep();
            fs::create_dir_all(path.join(".hisyocode")).unwrap();
            Self { path }
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn clear_env() {
        for key in [
            "HISYOCODE_AUTO_TITLE",
            "HISYOCODE_AUTO_WORKTREE",
            "HISYOCODE_AUTO_PR_LINK",
            "HISYOCODE_SUGGEST_PROMPTS",
            "HISYOCODE_PREDICT_NEXT_SENTENCE",
            "HISYOCODE_AUTO_SETTLE",
            "HISYOCODE_AUTO_COMPACT",
        ] {
            unsafe { std::env::remove_var(key) };
        }
    }

    #[test]
    fn resolve_prefers_project_over_env_and_user() {
        let _g = lock();
        let home = TempHome::new();
        clear_env();
        let mut features = Features::default();
        features.auto_title = false;
        crate::extra::save_in(&home.path, features).unwrap();
        unsafe { std::env::set_var("HISYOCODE_AUTO_TITLE", "on") };
        let cwd = home.path.join("proj");
        fs::create_dir_all(cwd.join(".hisyocode")).unwrap();
        save_patch(
            &project_path(&cwd),
            &LayerPatch { auto_title: Some(false), ..LayerPatch::default() },
        )
        .unwrap();
        let resolved = resolve_in(&home.path, Some(&cwd));
        assert!(!resolved.auto_title.value);
        assert_eq!(resolved.auto_title.source, Layer::Project);
        assert!(resolved.auto_title.mixed);
        assert!(resolved.auto_title.label("自動タイトル").contains("競合"));
        clear_env();
    }

    #[test]
    fn toggle_writes_project_when_cwd_exists() {
        let _g = lock();
        let home = TempHome::new();
        clear_env();
        let cwd = home.path.join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let resolved = toggle(&home.path, Some(&cwd), "title").unwrap();
        assert!(!resolved.auto_title.value);
        assert_eq!(resolved.auto_title.source, Layer::Project);
        assert_eq!(load_patch(&project_path(&cwd)).auto_title, Some(false));
        // ユーザー層は既定のまま
        assert!(plugins::load_config(&home.path).features.auto_title);
        clear_env();
    }

    #[test]
    fn toggle_writes_user_without_cwd() {
        let _g = lock();
        let home = TempHome::new();
        clear_env();
        let resolved = toggle(&home.path, None, "title").unwrap();
        assert!(!resolved.auto_title.value);
        assert_eq!(resolved.auto_title.source, Layer::User);
        assert!(!plugins::load_config(&home.path).features.auto_title);
        clear_env();
    }

    #[test]
    fn parse_bool_reads_common_tokens() {
        assert_eq!(parse_bool("ON"), Some(true));
        assert_eq!(parse_bool("0"), Some(false));
        assert_eq!(parse_bool("maybe"), None);
    }
}
