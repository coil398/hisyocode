//! 箱で足す UI の小さな既定。Features の構造体リテラルは増やさない。

use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fs};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderChoice {
    pub cwd: String,
    pub location: crate::agent::location::Location,
    pub remote: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewThreadChoice {
    pub location: crate::agent::location::Location,
    pub remote: Option<String>,
    pub provider: Option<crate::agent::ProviderId>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission: crate::session::PermissionMode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelTab {
    #[default]
    Files,
    Diff,
    Browser,
    Artifacts,
    Subagents,
    Hooks,
    Prompts,
    Issue,
    Pull,
    Actions,
    Hermes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RightPanel {
    pub open: bool,
    pub tab: PanelTab,
    pub width: u32,
}

impl Default for RightPanel {
    fn default() -> Self {
        Self {
            open: false,
            tab: PanelTab::Files,
            width: 360,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextSize {
    Small,
    #[default]
    Standard,
    Large,
}

impl TextSize {
    pub const ALL: [Self; 3] = [Self::Small, Self::Standard, Self::Large];

    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "小さめ",
            Self::Standard => "標準",
            Self::Large => "大きめ",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Small => Self::Standard,
            Self::Standard => Self::Large,
            Self::Large => Self::Small,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadInfoItem {
    Identity,
    Folder,
    Branch,
    Changes,
    Editor,
    Model,
    Cost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThreadInfoCard {
    pub visible: bool,
    pub hidden: BTreeSet<ThreadInfoItem>,
}

impl Default for ThreadInfoCard {
    fn default() -> Self {
        Self { visible: true, hidden: BTreeSet::from([ThreadInfoItem::Cost]) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiPrefs {
    #[serde(default)]
    pub text_size: TextSize,
    /// 実行中の見出しを出す。
    #[serde(default = "show_working_by_default")]
    pub show_working: bool,
    /// Steer を既定にする。cap が無いときは使わない。
    #[serde(default)]
    pub prefer_steer: bool,
    /// 入力欄で Shift+Enter を送信、Enter を改行にする。既定は Enter で送信。
    #[serde(default)]
    pub shift_enter_sends: bool,
    /// 最後に開いた設定のカテゴリ。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub settings_page: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_folder: Option<FolderChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_thread: Option<NewThreadChoice>,
    #[serde(default)]
    pub right_panel: RightPanel,
    #[serde(default)]
    pub thread_info: ThreadInfoCard,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            text_size: TextSize::default(),
            show_working: show_working_by_default(),
            prefer_steer: false,
            shift_enter_sends: false,
            settings_page: String::new(),
            last_folder: None,
            new_thread: None,
            right_panel: RightPanel::default(),
            thread_info: ThreadInfoCard::default(),
        }
    }
}

fn show_working_by_default() -> bool { true }

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("ui-prefs.json")
}

pub fn load(home: &Path) -> UiPrefs {
    let Ok(raw) = fs::read_to_string(path(home)) else {
        return UiPrefs::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save(home: &Path, prefs: &UiPrefs) -> Result<(), String> {
    let _timer = crate::dlog::slow("preferences.write");
    let dest = path(home);
    let dir = dest.parent().ok_or_else(|| "保存先がない".to_string())?;
    crate::events::ensure_dir(dir).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(prefs).map_err(|e| e.to_string())?;
    crate::events::save_atomic(dir, &dest, &bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-uiprefs-{}-{}",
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
    fn text_size_defaults_to_standard_and_round_trips() {
        let home = tmp();
        save(&home, &UiPrefs::default()).unwrap();
        fs::write(path(&home), r#"{"show_working":false}"#).unwrap();
        let mut prefs = load(&home);
        assert_eq!(prefs.text_size, TextSize::Standard);
        assert!(!prefs.show_working);
        for text_size in TextSize::ALL {
            prefs.text_size = text_size;
            save(&home, &prefs).unwrap();
            assert_eq!(load(&home), prefs);
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn running_heading_defaults_on_and_round_trips() {
        let home = tmp();
        assert!(load(&home).show_working);
        let mut prefs = UiPrefs::default();
        prefs.show_working = false;
        save(&home, &prefs).unwrap();
        assert!(!load(&home).show_working);
        let _ = fs::remove_dir_all(&home);
    }
}
