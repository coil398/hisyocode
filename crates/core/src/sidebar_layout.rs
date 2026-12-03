//! サイドバーの幅とプロジェクトの表示順を保存する。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::events::{ensure_dir, save_atomic};

pub const MIN_WIDTH: u32 = 160;
pub const MAX_WIDTH: u32 = 560;
pub const DEFAULT_WIDTH: u32 = 260;
pub const NARROW_WIDTH: u32 = 200;

/// 一覧の並び順。手動は並べ替えた位置を先にし、残りを最後の発言順に置く。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThreadSort {
    #[default]
    Manual,
    Recent,
    Created,
}

impl ThreadSort {
    pub const ALL: [Self; 3] = [Self::Recent, Self::Created, Self::Manual];

    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "手動",
            Self::Recent => "最後の発言順",
            Self::Created => "作成順",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarLayout {
    pub width: u32,
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub project_order: Vec<String>,
    #[serde(default, skip_serializing_if = "is_manual")]
    pub sort: ThreadSort,
}

fn is_manual(sort: &ThreadSort) -> bool {
    *sort == ThreadSort::Manual
}

impl Default for SidebarLayout {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            collapsed: false,
            project_order: Vec::new(),
            sort: ThreadSort::Manual,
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
    let dir = home.join(".hisyocode");
    ensure_dir(&dir).map_err(|e| e.to_string())?;
    let mut layout = layout.clone();
    layout.width = clamp_width(layout.width);
    let bytes = serde_json::to_vec_pretty(&layout).map_err(|e| e.to_string())?;
    save_atomic(&dir, &dest, &bytes).map_err(|e| e.to_string())
}

pub fn save_dimensions(home: &Path, width: u32, collapsed: bool) -> Result<(), String> {
    let mut layout = load(home);
    layout.width = width;
    layout.collapsed = collapsed;
    save(home, &layout)
}

pub fn save_project_order(home: &Path, order: Vec<String>) -> Result<(), String> {
    let mut layout = load(home);
    layout.project_order = order;
    save(home, &layout)
}

pub fn save_sort(home: &Path, sort: ThreadSort) -> Result<(), String> {
    let mut layout = load(home);
    layout.sort = sort;
    save(home, &layout)
}

pub fn move_relative<T: Eq>(order: &mut Vec<T>, source: &T, target: &T, after: bool) -> bool {
    if source == target {
        return false;
    }
    let Some(from) = order.iter().position(|id| id == source) else {
        return false;
    };
    let Some(target) = order.iter().position(|id| id == target) else {
        return false;
    };
    let to = target + usize::from(after) - usize::from(from < target);
    if from == to {
        return false;
    }
    let item = order.remove(from);
    order.insert(to, item);
    true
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
                ..SidebarLayout::default()
            },
        )
        .unwrap();
        let loaded = load(&home);
        assert_eq!(loaded.width, MAX_WIDTH);
        assert!(loaded.collapsed);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn project_order_and_dimensions_preserve_each_other() {
        let home = tmp();
        ensure_dir(&home.join(".hisyocode")).unwrap();
        fs::write(path(&home), r#"{"width":320,"collapsed":true}"#).unwrap();
        let original = load(&home);
        assert!(original.project_order.is_empty());
        let mut order = vec!["workspace:1".to_owned(), "workspace:2".to_owned()];
        assert!(move_relative(
            &mut order,
            &"workspace:1".into(),
            &"workspace:2".into(),
            true
        ));
        save_project_order(&home, order.clone()).unwrap();
        assert_eq!(
            load(&home),
            SidebarLayout {
                project_order: order.clone(),
                ..original
            }
        );
        save_dimensions(&home, 240, false).unwrap();
        assert_eq!(
            load(&home),
            SidebarLayout {
                width: 240,
                collapsed: false,
                project_order: order,
                sort: ThreadSort::Manual,
            }
        );
        let _ = fs::remove_dir_all(&home);
    }
}
