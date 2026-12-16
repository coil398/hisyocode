//! ワークスペースと、そこから開始したスレッドの所属。
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    agent::location::{to_location_path, HostOs, Location, WslPathCfg},
    threads::ThreadKey,
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: u64,
    pub name: String,
    pub folder: String,
    pub location: Location,
    pub remote: Option<String>,
    pub additional_folders: Vec<String>,
}

impl Workspace {
    pub fn folders(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.folder.as_str()).chain(self.additional_folders.iter().map(String::as_str))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workspaces {
    pub workspaces: Vec<Workspace>,
    pub grouped: Option<bool>,
    pub threads: BTreeMap<ThreadKey, u64>,
    pub collapsed: BTreeSet<u64>,
    pub all_collapsed: bool,
    pub collapsed_sections: BTreeSet<String>,
    pub archive_expanded: bool,
    /// 通知を止めたワークスペース。未読の点は残る。
    pub muted: BTreeSet<u64>,
    /// 通知を止めたスレッド。未読の点は残る。
    pub muted_threads: BTreeSet<ThreadKey>,
    /// 通知を止めたフォルダ（`folder:…`）とプロジェクト（`project-…`）。未読の点は残る。
    pub muted_groups: BTreeSet<String>,
}

impl Workspaces {
    pub fn load(home: &Path) -> Result<Self, String> {
        load_json(&path(home))
    }

    pub fn save(&self, home: &Path) -> Result<(), String> {
        save_json(&path(home), self)
    }

    pub fn grouped(&self) -> bool {
        self.grouped.unwrap_or(!self.workspaces.is_empty())
    }

    pub fn get(&self, id: u64) -> Option<&Workspace> {
        self.workspaces.iter().find(|workspace| workspace.id == id)
    }

    pub fn put(&mut self, mut workspace: Workspace) {
        if let Some(existing) = self
            .workspaces
            .iter_mut()
            .find(|item| item.id == workspace.id)
        {
            *existing = workspace;
        } else {
            workspace.id = self
                .workspaces
                .iter()
                .map(|item| item.id)
                .max()
                .unwrap_or(0)
                + 1;
            self.workspaces.push(workspace);
        }
    }

    pub fn remove(&mut self, id: u64) {
        self.workspaces.retain(|workspace| workspace.id != id);
        self.threads.retain(|_, workspace| *workspace != id);
        self.collapsed.remove(&id);
        self.muted.remove(&id);
        let prefix = format!("workspace:{id}/");
        self.collapsed_sections.retain(|section| !section.starts_with(&prefix));
    }

    pub fn membership(
        &self,
        thread: &ThreadKey,
        cwd: Option<&Path>,
        location: &Location,
        remote: Option<&str>,
    ) -> Option<&Workspace> {
        if let Some(workspace) = self.threads.get(thread).and_then(|id| self.get(*id)) {
            return Some(workspace);
        }
        let cwd = cwd?.to_str()?;
        let cwd = path_parts(cwd, location)?;
        self.workspaces
            .iter()
            .filter(|workspace| {
                workspace.location == *location && workspace.remote.as_deref() == remote
            })
            .filter_map(|workspace| {
                let folder = path_parts(&workspace.folder, location)?;
                cwd.starts_with(&folder)
                    .then_some((folder.len(), workspace))
            })
            .max_by_key(|(depth, workspace)| (*depth, std::cmp::Reverse(workspace.id)))
            .map(|(_, workspace)| workspace)
    }
}

const RECENT_LIMIT: usize = 10;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct RecentFolders(Vec<RecentLocation>);

#[derive(Clone, Deserialize, Serialize)]
struct RecentLocation {
    location: Location,
    remote: Option<String>,
    folders: Vec<String>,
}

impl RecentFolders {
    pub fn load(home: &Path) -> Result<Self, String> {
        load_json(&home.join(".hisyocode/recent-folders.json"))
    }

    pub fn save(&self, home: &Path) -> Result<(), String> {
        save_json(&home.join(".hisyocode/recent-folders.json"), self)
    }

    pub fn folders(&self, location: &Location, remote: Option<&str>) -> &[String] {
        self.0.iter()
            .find(|bucket| &bucket.location == location && bucket.remote.as_deref() == remote)
            .map_or(&[], |bucket| bucket.folders.as_slice())
    }

    pub fn record(&mut self, location: &Location, remote: Option<&str>, path: &str) {
        let index = self.0.iter()
            .position(|bucket| &bucket.location == location && bucket.remote.as_deref() == remote)
            .unwrap_or_else(|| {
                self.0.push(RecentLocation {
                    location: location.clone(),
                    remote: remote.map(str::to_owned),
                    folders: Vec::new(),
                });
                self.0.len() - 1
            });
        let folders = &mut self.0[index].folders;
        folders.retain(|folder| !same_folder(folder, path, location));
        folders.insert(0, path.to_owned());
        folders.truncate(RECENT_LIMIT);
    }
}

pub fn same_folder(left: &str, right: &str, location: &Location) -> bool {
    left == right || path_parts(left, location).zip(path_parts(right, location))
        .is_some_and(|(left, right)| left == right)
}

pub fn folder_contains(folder: &str, cwd: &str, location: &Location) -> bool {
    path_parts(cwd, location).zip(path_parts(folder, location))
        .is_some_and(|(cwd, folder)| cwd.starts_with(&folder))
}

fn load_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.to_string()),
    }
}

fn save_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|error| error.to_string())?;
    serde_json::to_writer_pretty(&mut temp, value).map_err(|error| error.to_string())?;
    temp.flush().map_err(|error| error.to_string())?;
    temp.persist(path).map_err(|error| error.to_string())?;
    Ok(())
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode/workspaces.json")
}

fn path_parts(path: &str, location: &Location) -> Option<Vec<String>> {
    let windows = path.as_bytes().get(1) == Some(&b':') || path.starts_with(r"\\");
    let host = if windows {
        HostOs::Windows
    } else {
        HostOs::Unix
    };
    let path = to_location_path(path, location, host, &WslPathCfg::default()).ok()?;
    // WSL のパスは Windows から選んでも Linux のパスとして比較する。
    let path = if windows && matches!(location, Location::Native) {
        path.replace('\\', "/").to_lowercase()
    } else {
        path
    };
    Some(
        path.split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

pub fn supports_additional_folders(provider: &str) -> bool {
    matches!(provider, "claude" | "codex" | "cursor" | "agy" | "opencode" | "devin" | "deepseek")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_folders_round_trip_with_a_separate_ten_item_history_per_location() {
        let home = tempfile::tempdir().unwrap();
        let mut recent = RecentFolders::load(home.path()).unwrap();
        let native = Location::Native;
        let ubuntu = Location::Wsl { distro: "Ubuntu".into() };
        for index in 0..12 {
            recent.record(&native, None, &format!("/project-{index}"));
        }
        recent.record(&native, None, "/project-5/");
        recent.record(&ubuntu, None, "/project-4");
        recent.record(&ubuntu, Some("peer"), "/work-server");
        recent.save(home.path()).unwrap();
        let recent = RecentFolders::load(home.path()).unwrap();
        let folders = recent.folders(&native, None);
        assert_eq!(folders.len(), 10);
        assert_eq!(&folders[..2], ["/project-5/", "/project-11"]);
        assert!(!folders.iter().any(|path| path == "/project-5"));
        assert_eq!(recent.folders(&ubuntu, None), ["/project-4"]);
        assert_eq!(recent.folders(&ubuntu, Some("peer")), ["/work-server"]);
        assert!(recent.folders(&native, Some("peer")).is_empty());
    }

    #[test]
    fn workspaces_round_trip_with_explicit_thread_membership() {
        let home = tempfile::tempdir().unwrap();
        let mut workspaces = Workspaces::load(home.path()).unwrap();
        assert!(!workspaces.grouped());
        workspaces.put(Workspace {
            name: "Main".into(),
            folder: "/src/main".into(),
            additional_folders: vec!["/src/shared".into()],
            ..Workspace::default()
        });
        assert!(workspaces.grouped());
        workspaces.grouped = Some(false);
        workspaces.threads.insert(ThreadKey("claude/123".into()), 1);
        workspaces.collapsed_sections = BTreeSet::from(["workspace:1/settled".into(), "settled".into()]);
        workspaces.save(home.path()).unwrap();
        let mut reloaded = Workspaces::load(home.path()).unwrap();
        assert_eq!(workspaces, reloaded);
        reloaded.remove(1);
        assert!(reloaded.threads.is_empty());
        assert!(reloaded.workspaces.is_empty());
        assert_eq!(reloaded.collapsed_sections, BTreeSet::from(["settled".into()]));
    }

    #[test]
    fn membership_uses_explicit_assignment_then_the_deepest_folder_on_that_host() {
        let mut workspaces = Workspaces::default();
        for (folder, remote, location) in [
            ("/src/main", None, Location::Native),
            ("/src/main/sub", None, Location::Native),
            ("/src/main", Some("remote".into()), Location::Native),
            (
                "/src/main",
                None,
                Location::Wsl {
                    distro: "Ubuntu".into(),
                },
            ),
            (r"C:\src\Main", None, Location::Native),
        ] {
            workspaces.put(Workspace {
                folder: folder.into(),
                remote,
                location,
                ..Workspace::default()
            });
        }
        let key = ThreadKey("claude/123".into());
        let membership = |workspaces: &Workspaces,
                          cwd: Option<&str>,
                          location: &Location,
                          remote: Option<&str>| {
            workspaces
                .membership(&key, cwd.map(Path::new), location, remote)
                .map(|workspace| workspace.id)
        };
        assert_eq!(
            membership(&workspaces, Some("/src/main"), &Location::Native, None),
            Some(1)
        );
        assert_eq!(
            membership(
                &workspaces,
                Some("/src/main/sub/x"),
                &Location::Native,
                None
            ),
            Some(2)
        );
        assert_eq!(
            membership(
                &workspaces,
                Some("/src/../src/mainland"),
                &Location::Native,
                None
            ),
            None
        );
        assert_eq!(
            membership(
                &workspaces,
                Some("/src/main"),
                &Location::Native,
                Some("remote")
            ),
            Some(3)
        );
        assert_eq!(
            membership(
                &workspaces,
                Some("/src/main"),
                &Location::Wsl {
                    distro: "Ubuntu".into()
                },
                None
            ),
            Some(4)
        );
        assert_eq!(
            membership(
                &workspaces,
                Some("c:/src/main/sub"),
                &Location::Native,
                None
            ),
            Some(5)
        );
        workspaces.threads.insert(key.clone(), 1);
        assert_eq!(
            membership(&workspaces, None, &Location::Native, None),
            Some(1)
        );
    }
}
