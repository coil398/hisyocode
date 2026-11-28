//! MCP の Write 付与は確認が要る。既定は Read。公式に無い第三スコープは作らない。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Read,
    Write,
}

impl Scope {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "full" | "fullaccess" | "full-access" => None,
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Read => "読み取り",
            Self::Write => "書き込み",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub id: String,
    pub label: String,
    pub scope: Scope,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    pending: Vec<Pending>,
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("mcp-confirm.json")
}

fn load(home: &Path) -> Store {
    let Ok(raw) = fs::read_to_string(path(home)) else {
        return Store::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save(home: &Path, store: &Store) -> Result<(), String> {
    let dest = path(home);
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(
        dest,
        serde_json::to_string_pretty(store).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

pub fn request(home: &Path, id: &str, label: &str, scope: Scope) -> Result<Vec<Pending>, String> {
    if id.trim().is_empty() {
        return Err("番号が無い".into());
    }
    if scope == Scope::Write && label.trim().is_empty() {
        return Err("確認の説明が無い".into());
    }
    let mut store = load(home);
    store.pending.retain(|row| row.id != id);
    store.pending.push(Pending {
        id: id.to_string(),
        label: label.to_string(),
        scope,
    });
    save(home, &store)?;
    Ok(store.pending)
}

pub fn pending(home: &Path) -> Vec<Pending> {
    load(home).pending
}

/// Write は確認済みのときだけ通す。
pub fn decide(home: &Path, id: &str, approve: bool) -> Result<Option<Scope>, String> {
    let mut store = load(home);
    let Some(index) = store.pending.iter().position(|row| row.id == id) else {
        return Err("承認待ちが無い".into());
    };
    let item = store.pending.remove(index);
    save(home, &store)?;
    if approve {
        Ok(Some(item.scope))
    } else {
        Ok(None)
    }
}

pub fn confirm_text(item: &Pending) -> String {
    format!(
        "MCP の権限を {} にします。対象: {}。書き込みは確認後のみ。",
        item.scope.label(),
        item.label
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-mcp-{}-{}",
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
    fn write_needs_confirm_and_full_is_rejected() {
        assert_eq!(Scope::parse("write"), Some(Scope::Write));
        assert_eq!(Scope::parse("full"), None);
        let home = tmp();
        let pending_list = request(&home, "p1", "stdio", Scope::Write).unwrap();
        assert_eq!(pending_list.len(), 1);
        assert!(confirm_text(&pending_list[0]).contains("書き込み"));
        assert_eq!(decide(&home, "p1", true).unwrap(), Some(Scope::Write));
        assert!(pending(&home).is_empty());
        let _ = fs::remove_dir_all(&home);
    }
}
