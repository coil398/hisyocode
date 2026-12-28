//! ユーザーが書いたモデル価格と、表示から外すモデル。既定の価格は持たない。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::sys;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPrice {
    /// 入力 100 万トークンあたり。ユーザー入力の数字だけを持つ。
    pub input: String,
    /// 出力 100 万トークンあたり。
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FavoriteModel {
    pub remote: Option<String>,
    pub location: crate::agent::location::Location,
    pub provider: crate::agent::ProviderId,
    pub model: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPrefs {
    #[serde(default)]
    pub prices: BTreeMap<String, ModelPrice>,
    #[serde(default)]
    pub hidden: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub favorites: Vec<FavoriteModel>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<FavoriteModel>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    visibility: Vec<(FavoriteModel, bool)>,
}

pub const RECENT_MODEL_LIMIT: usize = 8;

pub fn record_recent(home: &Path, target: FavoriteModel) -> Result<(), String> {
    let mut prefs = load_from(home);
    prefs.recent.retain(|item| item != &target);
    prefs.recent.insert(0, target);
    prefs.recent.truncate(RECENT_MODEL_LIMIT);
    save_to(home, &prefs)
}

impl ModelPrefs {
    pub fn is_hidden(&self, model: &str) -> bool {
        self.hidden.iter().any(|name| name == model)
    }

    pub fn is_scoped_hidden(&self, target: &FavoriteModel, resolved: Option<&str>) -> bool {
        self.visibility.iter().find(|(model, _)| model == target).map_or_else(
            || self.is_hidden(&target.model) || resolved.is_some_and(|id| self.is_hidden(id)),
            |(_, visible)| !visible,
        )
    }

    pub fn is_catalog_model_hidden(
        &self, model: &crate::providers::model_catalog::Model, target: impl Fn(&str) -> FavoriteModel,
    ) -> bool {
        self.is_scoped_hidden(&target(&model.id), model.resolved_id.as_deref())
    }
}

pub fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode/model-prefs.json")
}

pub fn load() -> ModelPrefs {
    load_from(&sys::home_dir())
}

pub fn load_from(home: &Path) -> ModelPrefs {
    let Ok(raw) = fs::read_to_string(path(home)) else {
        return ModelPrefs::default();
    };
    let mut prefs: ModelPrefs = serde_json::from_str(&raw).unwrap_or_default();
    // 項目つきの ID で保存したモデルを、一覧の素の ID に合わせる。
    let plain = |id: &mut String| {
        let len = crate::providers::model_catalog::split_model_options(id).0.len();
        id.truncate(len);
    };
    prefs.hidden.iter_mut().for_each(plain);
    prefs.favorites.iter_mut().chain(&mut prefs.recent)
        .chain(prefs.visibility.iter_mut().map(|(target, _)| target))
        .for_each(|target| plain(&mut target.model));
    prefs
}

pub fn save_to(home: &Path, prefs: &ModelPrefs) -> Result<(), String> {
    let dest = path(home);
    let dir = dest.parent().ok_or_else(|| "保存先がありません".to_string())?;
    crate::events::ensure_dir(dir).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(prefs).map_err(|e| e.to_string())?;
    crate::events::save_atomic(dir, &dest, &bytes).map_err(|e| e.to_string())
}

pub fn toggle_favorite(home: &Path, target: FavoriteModel) -> Result<(), String> {
    let mut prefs = load_from(home);
    if let Some(index) = prefs.favorites.iter().position(|favorite| *favorite == target) {
        prefs.favorites.remove(index);
    } else {
        prefs.favorites.push(target);
    }
    save_to(home, &prefs)
}

fn parse_amount(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("金額を入力してください".into());
    }
    let value: f64 = trimmed.parse().map_err(|_| "金額が数字ではありません".to_string())?;
    if !value.is_finite() || value < 0.0 {
        return Err("金額が数字ではありません".into());
    }
    Ok(trimmed.to_string())
}

fn model_id(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("モデル名を入力してください".into());
    }
    if name.chars().any(|c| c.is_control() || c == '\\') {
        return Err("モデル名が不正".into());
    }
    Ok(name.to_string())
}

pub fn set_price(
    home: &Path,
    model: &str,
    input: &str,
    output: &str,
    cache_read: Option<&str>,
    cache_write: Option<&str>,
) -> Result<ModelPrefs, String> {
    let model = model.trim();
    if model.is_empty() || model.chars().any(char::is_control) {
        return Err("モデル名が不正".into());
    }
    let mut prefs = load_from(home);
    prefs.prices.insert(
        model.to_string(),
        ModelPrice {
            input: parse_amount(input)?,
            output: parse_amount(output)?,
            cache_read: cache_read.map(parse_amount).transpose()?,
            cache_write: cache_write.map(parse_amount).transpose()?,
        },
    );
    save_to(home, &prefs)?;
    Ok(prefs)
}

pub fn clear_price(home: &Path, model: &str) -> Result<ModelPrefs, String> {
    let mut prefs = load_from(home);
    prefs.prices.remove(model.trim());
    save_to(home, &prefs)?;
    Ok(prefs)
}

pub fn set_group_visibility(home: &Path, targets: &[FavoriteModel], visible: bool) -> Result<ModelPrefs, String> {
    let mut prefs = load_from(home);
    prefs.visibility.retain(|(model, _)| !targets.contains(model));
    prefs.visibility.extend(targets.iter().cloned().map(|model| (model, visible)));
    save_to(home, &prefs)?;
    Ok(prefs)
}

pub fn hide(home: &Path, model: &str) -> Result<ModelPrefs, String> {
    let model = model_id(model)?;
    let mut prefs = load_from(home);
    prefs.visibility.retain(|(target, _)| target.model != model);
    if !prefs.hidden.iter().any(|name| name == &model) {
        prefs.hidden.push(model);
    }
    save_to(home, &prefs)?;
    Ok(prefs)
}

pub fn show(home: &Path, model: &str) -> Result<ModelPrefs, String> {
    let mut prefs = load_from(home);
    prefs.hidden.retain(|name| name != model.trim());
    prefs.visibility.retain(|(target, _)| target.model != model.trim());
    save_to(home, &prefs)?;
    Ok(prefs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let path = tempfile::Builder::new().prefix("hisyocode-mprefs-").tempdir().unwrap().keep();
        fs::create_dir_all(path.join(".hisyocode")).unwrap();
        path
    }

    #[test]
    fn group_visibility_does_not_change_the_same_model_in_another_location() {
        use crate::agent::{location::Location, ProviderId};
        let home = temp();
        let local = FavoriteModel {
            remote: None,
            location: Location::Native,
            provider: ProviderId("codex".into()),
            model: "shared-model".into(),
        };
        let wsl = FavoriteModel { location: Location::Wsl { distro: "Ubuntu".into() }, ..local.clone() };
        set_group_visibility(&home, std::slice::from_ref(&local), false).unwrap();
        let prefs = load_from(&home);
        assert!(prefs.is_scoped_hidden(&local, None));
        assert!(!prefs.is_scoped_hidden(&wsl, None));
        hide(&home, "shared-model").unwrap();
        let prefs = set_group_visibility(&home, std::slice::from_ref(&local), true).unwrap();
        assert!(!prefs.is_scoped_hidden(&local, None));
        assert!(prefs.is_scoped_hidden(&wsl, None));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn set_price_stores_user_numbers_only() {
        let home = temp();
        let prefs = set_price(&home, "demo", "1.25", "5", None, None).unwrap();
        assert_eq!(prefs.prices["demo"].input, "1.25");
        assert_eq!(prefs.prices["demo"].output, "5");
        assert!(set_price(&home, "demo", "x", "1", None, None).is_err());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn record_recent_moves_deduplicates_caps_and_round_trips_json() {
        use crate::agent::{location::Location, ProviderId};
        let home = temp();
        let target = |n: usize| FavoriteModel { remote: None, location: Location::Native, provider: ProviderId("codex".into()), model: format!("m{n}") };
        for n in 0..RECENT_MODEL_LIMIT { record_recent(&home, target(n)).unwrap(); }
        record_recent(&home, target(3)).unwrap();
        let prefs = load_from(&home);
        assert_eq!(prefs.recent.len(), RECENT_MODEL_LIMIT);
        assert_eq!(prefs.recent[0], target(3));
        assert_eq!(prefs.recent.iter().filter(|item| **item == target(3)).count(), 1);
        let decoded: ModelPrefs = serde_json::from_slice(&serde_json::to_vec(&prefs).unwrap()).unwrap();
        assert_eq!(decoded.recent, prefs.recent);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn usage_reprices_after_adding_editing_and_clearing_model_prices() {
        let home = temp();
        let usage = crate::session::TokenUsage {
            input: 10, cached_input: 0, cache_write: 0, output: 5, reasoning: 0,
        };
        let model = "vendor/example-model";
        let price = || crate::usage::price_usage(None, model, &usage, None, &load_from(&home), None);
        assert_eq!(price(), None);
        set_price(&home, " vendor/example-model ", "2", "8", None, None).unwrap();
        assert!((price().unwrap() - 0.00006).abs() < 1e-12);
        set_price(&home, model, "4", "16", None, None).unwrap();
        assert!((price().unwrap() - 0.00012).abs() < 1e-12);
        clear_price(&home, model).unwrap();
        assert_eq!(price(), None);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn hide_and_show_change_visibility() {
        let home = temp();
        hide(&home, "hidden-model").unwrap();
        show(&home, "kept").unwrap();
        let prefs = load_from(&home);
        assert!(prefs.is_hidden("hidden-model"));
        assert!(!prefs.is_hidden("kept"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn saved_ids_with_options_match_the_plain_catalog_id() {
        let home = temp();
        let target = |model: &str| FavoriteModel {
            remote: None, location: Default::default(), provider: crate::agent::ProviderId("cursor".into()), model: model.into(),
        };
        let prefs = ModelPrefs {
            hidden: vec!["composer-2.5[fast=true]".into()],
            favorites: vec![target("grok-4.7[context=256k,fast=true]"), target("opus[1m]")],
            ..ModelPrefs::default()
        };
        save_to(&home, &prefs).unwrap();
        let loaded = load_from(&home);
        assert_eq!(loaded.hidden, ["composer-2.5"]);
        assert_eq!(loaded.favorites, [target("grok-4.7"), target("opus[1m]")]);
        let _ = fs::remove_dir_all(home);
    }
}
