//! 登録した任意の ACP 対応 AI。起動コマンドと引数だけを持つ。認証情報は持たない。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpAgent {
    pub id: String,
    pub label: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

/// 名前だけで登録できる、ACP に対応した公式の起動コマンド。
pub const CATALOG: [(&str, &str, &str, &[&str]); 4] = [
    ("copilot", "GitHub Copilot", "copilot", &["--acp"]),
    ("gemini", "Gemini CLI", "gemini", &["--experimental-acp"]),
    ("qwen", "Qwen Code", "qwen", &["--experimental-acp"]),
    ("pi", "Pi", "pi-acp", &[]),
];

pub fn from_catalog(id: &str) -> Option<AcpAgent> {
    CATALOG.iter().find(|(known, ..)| *known == id).map(|(id, label, command, args)| AcpAgent {
        id: (*id).into(),
        label: (*label).into(),
        command: (*command).into(),
        args: args.iter().map(|arg| (*arg).into()).collect(),
    })
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("acp-agents.json")
}

pub fn list(home: &Path) -> Vec<AcpAgent> {
    fs::read_to_string(path(home)).ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save(home: &Path, agents: &[AcpAgent]) -> Result<(), String> {
    let dest = path(home);
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    let raw = serde_json::to_string_pretty(agents).map_err(|error| error.to_string())?;
    fs::write(dest, raw).map_err(|error| error.to_string())
}

pub fn upsert(home: &Path, mut agent: AcpAgent) -> Result<Vec<AcpAgent>, String> {
    agent.id = agent.id.trim().to_owned();
    agent.command = agent.command.trim().to_owned();
    if agent.id.is_empty() || !agent.id.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-') {
        return Err("名前は半角の小文字・数字・ハイフンで入力してください".into());
    }
    if crate::providers::provider_login::from_name(&agent.id).is_some() {
        return Err("この名前はすでに使われています".into());
    }
    if agent.command.is_empty() {
        return Err("コマンドがありません".into());
    }
    if agent.label.trim().is_empty() {
        agent.label = agent.id.clone();
    }
    let mut agents = list(home);
    match agents.iter_mut().find(|row| row.id == agent.id) {
        Some(existing) => *existing = agent,
        None => agents.push(agent),
    }
    save(home, &agents)?;
    Ok(agents)
}

pub fn remove(home: &Path, id: &str) -> Result<Vec<AcpAgent>, String> {
    let mut agents = list(home);
    let before = agents.len();
    agents.retain(|row| row.id != id);
    if agents.len() == before {
        return Err("登録がありません".into());
    }
    save(home, &agents)?;
    Ok(agents)
}

static INTERNED: Mutex<BTreeMap<String, &'static str>> = Mutex::new(BTreeMap::new());

/// 起動中ずっと使う名前を一度だけ確保する。
pub fn interned(text: &str) -> &'static str {
    let mut map = INTERNED.lock().unwrap_or_else(|error| error.into_inner());
    map.entry(text.to_owned()).or_insert_with(|| Box::leak(text.to_owned().into_boxed_str()))
}

static LABELS: Mutex<BTreeMap<String, &'static str>> = Mutex::new(BTreeMap::new());

/// 登録済みの AI の表示名を覚えておく。
pub fn remember_labels(agents: &[AcpAgent]) {
    let mut map = LABELS.lock().unwrap_or_else(|error| error.into_inner());
    for agent in agents {
        map.insert(agent.id.clone(), interned(&agent.label));
    }
}

pub fn label(id: &str) -> Option<&'static str> {
    LABELS.lock().unwrap_or_else(|error| error.into_inner()).get(id).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_catalog_and_custom_agents() {
        let home = std::env::temp_dir().join(format!("hisyocode-acp-{}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        upsert(&home, from_catalog("copilot").unwrap()).unwrap();
        let agents = upsert(&home, AcpAgent { id: "mine".into(), label: String::new(), command: "my-agent".into(), args: vec!["serve".into()] }).unwrap();
        assert_eq!(agents.len(), 2);
        assert_eq!(list(&home)[1].label, "mine");
        assert!(upsert(&home, AcpAgent { id: "claude".into(), label: String::new(), command: "x".into(), args: vec![] }).is_err());
        assert!(upsert(&home, AcpAgent { id: "Bad Name".into(), label: String::new(), command: "x".into(), args: vec![] }).is_err());
        assert_eq!(remove(&home, "mine").unwrap().len(), 1);
        assert!(remove(&home, "mine").is_err());
        let _ = fs::remove_dir_all(&home);
    }
}
