//! サイドバー幅の保存。狭い幅では折りたたみ寄りにする。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const MIN_WIDTH: u32 = 160;
pub const MAX_WIDTH: u32 = 560;
pub const DEFAULT_WIDTH: u32 = 260;
pub const NARROW_WIDTH: u32 = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarLayout {
    pub width: u32,
    #[serde(default)]
    pub collapsed: bool,
}

impl Default for SidebarLayout {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            collapsed: false,
        }
    }
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("sidebar.json")
}

pub fn clamp_width(width: u32) -> u32 {
    width.clamp(MIN_WIDTH, MAX_WIDTH)
}

pub fn is_narrow(width: u32, collapsed: bool) -> bool {
    collapsed || width <= NARROW_WIDTH
}

pub fn load(home: &Path) -> SidebarLayout {
    let Ok(raw) = fs::read_to_string(path(home)) else {
        return SidebarLayout::default();
    };
    let mut layout: SidebarLayout = serde_json::from_str(&raw).unwrap_or_default();
    layout.width = clamp_width(layout.width);
    layout
}

pub fn save(home: &Path, layout: &SidebarLayout) -> Result<(), String> {
    let dest = path(home);
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut layout = layout.clone();
    layout.width = clamp_width(layout.width);
    fs::write(
        dest,
        serde_json::to_string_pretty(&layout).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-sidebar-{}-{}",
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
    fn clamps_and_detects_narrow() {
        assert_eq!(clamp_width(10), MIN_WIDTH);
        assert!(is_narrow(NARROW_WIDTH, false));
        assert!(!is_narrow(DEFAULT_WIDTH, false));
        let home = tmp();
        save(
            &home,
            &SidebarLayout {
                width: 9_000,
                collapsed: true,
            },
        )
        .unwrap();
        let loaded = load(&home);
        assert_eq!(loaded.width, MAX_WIDTH);
        assert!(loaded.collapsed);
        let _ = fs::remove_dir_all(&home);
    }
}
