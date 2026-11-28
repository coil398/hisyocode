//! ワークスペースと、そこから開始したスレッドの所属。
use std::{
    collections::BTreeMap,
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workspaces {
    pub workspaces: Vec<Workspace>,
    pub grouped: Option<bool>,
    pub threads: BTreeMap<ThreadKey, u64>,
}

impl Workspaces {
    pub fn load(home: &Path) -> Result<Self, String> {
        match fs::read(path(home)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.to_string()),
        }
    }

    pub fn save(&self, home: &Path) -> Result<(), String> {
        let dest = path(home);
        let dir = dest.parent().unwrap();
        fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|error| error.to_string())?;
        serde_json::to_writer_pretty(&mut temp, self).map_err(|error| error.to_string())?;
        temp.flush().map_err(|error| error.to_string())?;
        temp.persist(dest).map_err(|error| error.to_string())?;
        Ok(())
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
    matches!(provider, "claude" | "codex" | "cursor" | "agy")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        workspaces.save(home.path()).unwrap();
        let mut reloaded = Workspaces::load(home.path()).unwrap();
        assert_eq!(workspaces, reloaded);
        reloaded.remove(1);
        assert!(reloaded.threads.is_empty());
        assert!(reloaded.workspaces.is_empty());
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
