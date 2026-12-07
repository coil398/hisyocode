//! プロジェクトの名前・ピン・アーカイブ・アイコン。作業フォルダ自体は動かさない。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMeta {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub pin: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_permission: Option<crate::session::PermissionMode>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Store {
    #[serde(default)]
    pub projects: Vec<ProjectMeta>,
}

pub fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode/projects.json")
}

pub fn load(home: &Path) -> Store {
    let Ok(raw) = fs::read_to_string(path(home)) else {
        return Store::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save(home: &Path, store: &Store) -> Result<(), String> {
    let dir = home.join(".hisyocode");
    crate::events::ensure_dir(&dir).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec_pretty(store).map_err(|error| error.to_string())?;
    crate::events::save_atomic(&dir, &path(home), &bytes).map_err(|error| error.to_string())
}

fn normalize(path: &Path) -> String {
    path.display().to_string()
}

pub fn get<'a>(store: &'a Store, project: &Path) -> Option<&'a ProjectMeta> {
    let key = normalize(project);
    store.projects.iter().find(|item| item.path == key)
}

fn upsert<'a>(store: &'a mut Store, project: &Path) -> &'a mut ProjectMeta {
    let key = normalize(project);
    if let Some(index) = store.projects.iter().position(|item| item.path == key) {
        return &mut store.projects[index];
    }
    store.projects.push(ProjectMeta {
        path: key,
        name: None,
        icon: None,
        pin: false,
        archived: false,
        default_permission: None,
    });
    store.projects.last_mut().unwrap()
}

pub fn set_name(home: &Path, project: &Path, name: &str) -> Result<ProjectMeta, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("名前を入力してください".into());
    }
    let mut store = load(home);
    upsert(&mut store, project).name = Some(name.to_string());
    let out = get(&store, project).cloned().unwrap();
    save(home, &store)?;
    Ok(out)
}

pub fn set_icon(home: &Path, project: &Path, icon: &str) -> Result<ProjectMeta, String> {
    let icon = icon.trim();
    if icon.is_empty() {
        return Err("アイコンを入力してください".into());
    }
    if icon.chars().count() > 8 {
        return Err("アイコンが長すぎます".into());
    }
    let mut store = load(home);
    upsert(&mut store, project).icon = Some(icon.to_string());
    let out = get(&store, project).cloned().unwrap();
    save(home, &store)?;
    Ok(out)
}

pub fn set_pin(home: &Path, project: &Path, pin: bool) -> Result<ProjectMeta, String> {
    let mut store = load(home);
    upsert(&mut store, project).pin = pin;
    let out = get(&store, project).cloned().unwrap();
    save(home, &store)?;
    Ok(out)
}

pub fn set_archived(home: &Path, project: &Path, archived: bool) -> Result<ProjectMeta, String> {
    let mut store = load(home);
    upsert(&mut store, project).archived = archived;
    let out = get(&store, project).cloned().unwrap();
    save(home, &store)?;
    Ok(out)
}

pub fn set_default_permission(
    home: &Path,
    project: &Path,
    mode: Option<crate::session::PermissionMode>,
) -> Result<ProjectMeta, String> {
    let mut store = load(home);
    let meta = upsert(&mut store, project);
    meta.default_permission = mode;
    let result = meta.clone();
    save(home, &store)?;
    Ok(result)
}

pub fn label(meta: Option<&ProjectMeta>, fallback: &str) -> String {
    match meta {
        Some(item) => {
            let name = item.name.as_deref().unwrap_or(fallback);
            let icon = item.icon.as_deref().unwrap_or("");
            let mut out = if icon.is_empty() {
                name.to_string()
            } else {
                format!("{icon} {name}")
            };
            if item.pin {
                out.push_str("（ピン）");
            }
            if item.archived {
                out.push_str("（アーカイブ）");
            }
            out
        }
        None => fallback.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hisyocode-pmeta-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn project_meta_default_permission_round_trips_and_clears() {
        use crate::session::PermissionMode;
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("proj");
        set_name(home.path(), &project, "仕事").unwrap();
        assert_eq!(get(&load(home.path()), &project).unwrap().default_permission, None);
        set_default_permission(home.path(), &project, Some(PermissionMode::AutoReview)).unwrap();
        let store = load(home.path());
        let meta = get(&store, &project).unwrap();
        assert_eq!(meta.default_permission, Some(PermissionMode::AutoReview));
        assert_eq!(meta.name.as_deref(), Some("仕事"));
        set_default_permission(home.path(), &project, None).unwrap();
        assert_eq!(get(&load(home.path()), &project).unwrap().default_permission, None);
        assert!(!fs::read_to_string(path(home.path())).unwrap().contains("defaultPermission"));
    }

    #[test]
    fn writes_name_pin_archive_icon() {
        let home = tmp();
        let project = home.join("proj");
        fs::create_dir_all(&project).unwrap();
        set_name(&home, &project, "仕事").unwrap();
        set_icon(&home, &project, "📁").unwrap();
        set_pin(&home, &project, true).unwrap();
        let meta = set_archived(&home, &project, true).unwrap();
        let text = label(Some(&meta), "proj");
        assert!(text.contains("仕事"));
        assert!(text.contains("ピン"));
        assert!(text.contains("アーカイブ"));
        assert!(text.contains("📁"));
        let _ = fs::remove_dir_all(&home);
    }
}
