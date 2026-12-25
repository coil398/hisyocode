//! 上限に達した会話を、予備のアカウントやモデルで続けるための設定と選び方。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// プロバイダーごとの予備。空文字のアカウントは既定のアカウント。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub provider: String,
    #[serde(default)]
    pub accounts: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    rules: Vec<Rule>,
}

/// 切り替え先。アカウントとモデルのどちらか一方。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Account(Option<String>),
    Model(String),
}

impl Step {
    /// 同じ会話で二度試さないための印。
    pub fn key(&self) -> String {
        match self {
            Self::Account(name) => format!("account:{}", name.as_deref().unwrap_or("")),
            Self::Model(id) => format!("model:{id}"),
        }
    }
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("fallbacks.json")
}

pub fn list(home: &Path) -> Vec<Rule> {
    fs::read_to_string(path(home))
        .ok()
        .and_then(|raw| serde_json::from_str::<Store>(&raw).ok())
        .map(|store| store.rules)
        .unwrap_or_default()
}

/// 空の予備は設定を消す。
pub fn set(home: &Path, rule: Rule) -> Result<(), String> {
    let mut rules = list(home);
    rules.retain(|row| row.provider != rule.provider);
    if !rule.accounts.is_empty() || !rule.models.is_empty() {
        rules.push(rule);
    }
    let dest = path(home);
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    let raw = serde_json::to_string_pretty(&Store { rules }).map_err(|error| error.to_string())?;
    fs::write(dest, raw).map_err(|error| error.to_string())
}

/// 次に試す切り替え先。アカウントを先に、続けてモデルを順に見る。
pub fn next_step(
    rule: &Rule, account: Option<&str>, model: Option<&str>, tried: &[String],
) -> Option<Step> {
    let accounts = rule.accounts.iter().map(|name| {
        Step::Account(Some(name.clone()).filter(|name| !name.is_empty()))
    });
    let models = rule.models.iter().map(|id| Step::Model(id.clone()));
    accounts.chain(models).find(|step| {
        let current = match step {
            Step::Account(name) => name.as_deref() == account,
            Step::Model(id) => Some(id.as_str()) == model,
        };
        !current && !tried.contains(&step.key())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule() -> Rule {
        Rule { provider: "claude".into(), accounts: vec!["sub".into(), "".into()], models: vec!["sonnet".into()] }
    }

    #[test]
    fn picks_untried_accounts_then_models() {
        let rule = rule();
        let first = next_step(&rule, None, Some("opus"), &[]).unwrap();
        assert_eq!(first, Step::Account(Some("sub".into())));
        let tried = vec![first.key()];
        // 既定のアカウントが現在なら、予備の既定は選ばない。
        let second = next_step(&rule, None, Some("opus"), &tried);
        assert_eq!(second, Some(Step::Model("sonnet".into())));
        let tried = vec!["account:sub".into(), "model:sonnet".into()];
        assert_eq!(next_step(&rule, None, Some("opus"), &tried), None);
        assert_eq!(next_step(&rule, Some("sub"), Some("sonnet"), &[]), Some(Step::Account(None)));
        assert_eq!(next_step(&rule, Some("sub"), Some("sonnet"), &["account:".into()]), None);
    }

    #[test]
    fn saves_and_clears_rules() {
        let home = std::env::temp_dir().join(format!("hisyocode-fallback-{}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        set(&home, rule()).unwrap();
        assert_eq!(list(&home), vec![rule()]);
        set(&home, Rule { provider: "claude".into(), ..Rule::default() }).unwrap();
        assert!(list(&home).is_empty());
        let _ = fs::remove_dir_all(&home);
    }
}
