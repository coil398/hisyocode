//! 同じプロンプトを複数の送り先へ。送り先ごとに worktree を分けられる。
//! プロセスの起動は呼び出し側（所有プロバイダの start）。

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent::{delegate::prepare_worktree_with_setup_in, location::{self, HostOs, Location}};
use crate::session::Timestamp;
use crate::terminal::ProjectDirectory;
use crate::threads::ThreadKey;

use crate::generate;

fn unique_branch(base: &str, taken: &mut BTreeSet<String>) -> String {
    if taken.insert(base.to_string()) {
        return base.to_string();
    }
    let mut index = 1;
    loop {
        let name = format!("{base}-{index}");
        if taken.insert(name.clone()) {
            return name;
        }
        index += 1;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanoutTarget {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub location: Location,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
}

pub fn parse_targets(
    raw: &str,
    default_provider: &str,
    default_location: &Location,
    default_remote: Option<&str>,
) -> Vec<FanoutTarget> {
    let provider_id = |raw: &str| {
        let id = raw.to_ascii_lowercase();
        match id.as_str() {
            "antigravity" => Some("agy".to_owned()),
            "cursor-agent" => Some("cursor".to_owned()),
            "claude" | "codex" | "opencode" | "cursor" | "agy" | "grok" | "devin" | "deepseek" => Some(id),
            _ if id == default_provider => Some(id),
            _ => None,
        }
    };
    let mut targets = Vec::new();
    for token in raw.split(|ch: char| ch == ',' || ch.is_whitespace()).filter(|s| !s.is_empty()) {
        let (provider, model) = token
            .split_once([':', '/'])
            .and_then(|(prefix, model)| provider_id(prefix).map(|id| (id, (!model.is_empty()).then_some(model))))
            .or_else(|| provider_id(token).map(|id| (id, None)))
            .unwrap_or_else(|| (default_provider.to_owned(), Some(token)));
        let target = FanoutTarget {
            provider,
            model: model.map(str::to_owned),
            effort: None,
            location: default_location.clone(),
            remote: default_remote.map(str::to_owned),
        };
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    targets
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanoutEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_computer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_route: Option<crate::text::links::Route>,
    pub key: Option<ThreadKey>,
    pub provider: String,
    pub model: Option<String>,
    pub location: Location,
    pub remote: Option<String>,
    pub cwd: PathBuf,
    pub branch: Option<String>,
    pub error: Option<String>,
}

pub struct FanoutTargetsReq<'a> {
    pub targets: &'a [FanoutTarget],
    pub prompt: &'a str,
    pub source_cwd: &'a Path,
    pub source_location: &'a Location,
    pub home: &'a Path,
    pub branch_prefix: &'a str,
    pub use_worktree: bool,
}

pub fn plan_targets(req: FanoutTargetsReq<'_>) -> (Option<String>, Vec<FanoutEntry>) {
    let base = req.targets.iter().any(|target| req.use_worktree && target.remote.is_none()).then(|| {
        let project = ProjectDirectory::new(req.source_cwd, req.source_location.clone())?;
        let bytes = crate::git::project_git::git(&project, &["rev-parse", "HEAD"])?;
        Ok::<_, String>(String::from_utf8_lossy(&bytes).trim().to_owned())
    });
    let mut taken = BTreeSet::new();
    let entries = req.targets.iter().map(|target| {
        let mut entry = FanoutEntry {
            launch_computer: None,
            launch_route: None,
            key: None,
            provider: target.provider.clone(),
            model: target.model.clone(),
            location: target.location.clone(),
            remote: target.remote.clone(),
            cwd: req.source_cwd.to_path_buf(),
            branch: None,
            error: None,
        };
        if let Some(base) = base.as_ref().filter(|_| target.remote.is_none()) {
            let prepared = (|| {
                let base = base.as_ref().map_err(Clone::clone)?;
                let project = match &target.location {
                    Location::Native => {
                        let cwd = match (HostOs::current(), req.source_location) {
                            (HostOs::Windows, Location::Wsl { distro }) if req.source_cwd.to_string_lossy().starts_with('/') => {
                                PathBuf::from(location::windows_view(&req.source_cwd.to_string_lossy(), distro).map_err(|error| error.to_string())?)
                            }
                            _ => req.source_cwd.to_path_buf(),
                        };
                        ProjectDirectory { cwd, location: Location::Native }
                    }
                    wsl => ProjectDirectory::new(req.source_cwd, wsl.clone())?,
                };
                let refs = crate::git::project_git::git(&project, &["for-each-ref", "--format=%(refname:strip=2)", "refs/heads"])?;
                taken.extend(String::from_utf8_lossy(&refs).lines().map(str::to_owned));
                let slug = target.model.as_deref().and_then(generate::branch_name)
                    .unwrap_or_else(|| "default".into());
                let provider = generate::branch_name(&target.provider).unwrap_or_else(|| "ai".into());
                let branch = unique_branch(&format!("{}{provider}-{slug}", req.branch_prefix), &mut taken);
                let (cwd, branch, created, _) = prepare_worktree_with_setup_in(
                    req.home, &project.location, &project.cwd, req.prompt, Some(branch), Some(base),
                ).map_err(|error| error.to_string())?;
                if !created {
                    return Err(format!("{branch} の worktree を新しく作成できませんでした"));
                }
                Ok::<_, String>((cwd, branch))
            })();
            match prepared {
                Ok((cwd, branch)) => {
                    entry.cwd = cwd;
                    entry.branch = Some(branch);
                }
                Err(error) => entry.error = Some(error),
            }
        }
        entry
    }).collect();
    (base.and_then(Result::ok), entries)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanoutGroup {
    pub id: String,
    pub prompt: String,
    pub created_at: Timestamp,
    pub base_rev: Option<String>,
    pub source_cwd: PathBuf,
    pub entries: Vec<FanoutEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanoutStore {
    pub version: u32,
    pub groups: Vec<FanoutGroup>,
}

impl Default for FanoutStore {
    fn default() -> Self {
        Self { version: 1, groups: Vec::new() }
    }
}

impl FanoutStore {
    const LIMIT: usize = 50;

    pub fn path(home: &Path) -> PathBuf {
        home.join(".hisyocode").join("fanout_groups.json")
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.to_string()),
        }
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        Self::load(path)?;
        let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|error| error.to_string())?;
        let count = self.groups.len().min(Self::LIMIT);
        serde_json::to_writer(&mut file, &serde_json::json!({
            "version": self.version,
            "groups": &self.groups[..count],
        })).map_err(|error| error.to_string())?;
        file.flush().and_then(|_| file.as_file().sync_all()).map_err(|error| error.to_string())?;
        file.persist(path).map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn insert(&mut self, group: FanoutGroup) {
        self.groups.insert(0, group);
        self.groups.truncate(Self::LIMIT);
    }

    pub fn group_for_key(&self, key: &ThreadKey) -> Option<&FanoutGroup> {
        self.groups.iter().find(|group| group.entries.iter().any(|entry| entry.key.as_ref() == Some(key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hisyocode-fanout-{name}-{}-{}",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(repo: &Path, args: &[&str]) {
        let out = crate::sys::cmd("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "hisyocode")
            .env("GIT_AUTHOR_EMAIL", "hisyocode@localhost")
            .env("GIT_COMMITTER_NAME", "hisyocode")
            .env("GIT_COMMITTER_EMAIL", "hisyocode@localhost")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    fn init_repo(path: &Path) {
        git(path, &["init", "-b", "main"]);
        fs::write(path.join("README"), "x").unwrap();
        git(path, &["add", "README"]);
        git(path, &["-c", "user.name=hisyocode", "-c", "user.email=hisyocode@localhost", "commit", "-m", "init"]);
    }

    #[test]
    fn parses_provider_and_legacy_models_with_location_defaults() {
        let location = Location::Wsl { distro: "Ubuntu".into() };
        let targets = parse_targets(
            "claude:opus, CLAUDE/opus, codex:gpt-5.4 claude/sonnet, codex, opus, vendor/model, Antigravity",
            "claude", &location, Some("other"),
        );
        assert_eq!(
            targets.iter().map(|target| (target.provider.as_str(), target.model.as_deref())).collect::<Vec<_>>(),
            vec![
                ("claude", Some("opus")), ("codex", Some("gpt-5.4")), ("claude", Some("sonnet")),
                ("codex", None), ("claude", Some("vendor/model")), ("agy", None),
            ],
        );
        assert!(targets.iter().all(|target| target.location == location && target.remote.as_deref() == Some("other")));
        assert!(parse_targets(" , ", "claude", &location, None).is_empty());
    }

    #[test]
    fn worktrees_share_base_and_keep_successes_when_one_target_fails() {
        let tmp = Tmp::new("mixed-worktrees");
        let repo = tmp.0.join("repo");
        fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        git(&repo, &["branch", "fan/claude-sonnet-one"]);
        let mut targets = parse_targets("claude:sonnet-one, claude:sonnet_one, codex", "claude", &Location::Native, None);
        targets.insert(1, FanoutTarget {
            provider: "codex".into(), model: Some("other".into()), effort: None,
            location: Location::Wsl { distro: "hisyocode-invalid/distro".into() }, remote: None,
        });
        targets.push(parse_targets("codex", "claude", &Location::Native, Some("remote"))[0].clone());
        let (base, entries) = plan_targets(FanoutTargetsReq {
            targets: &targets, prompt: "update README", source_cwd: &repo, source_location: &Location::Native,
            home: &tmp.0, branch_prefix: "fan/", use_worktree: true,
        });
        let base = base.unwrap();
        assert_eq!(entries[0].branch.as_deref(), Some("fan/claude-sonnet-one-1"));
        assert!(entries[1].error.is_some());
        assert_eq!(entries[2].branch.as_deref(), Some("fan/claude-sonnet-one-2"));
        assert_eq!(entries[3].branch.as_deref(), Some("fan/codex-default"));
        for index in [0, 2, 3] {
            let entry = &entries[index];
            assert!(entry.error.is_none(), "{entry:?}");
            let project = ProjectDirectory::new(&entry.cwd, Location::Native).unwrap();
            let head = crate::git::project_git::git(&project, &["rev-parse", "HEAD"]).unwrap();
            assert_eq!(String::from_utf8(head).unwrap().trim(), base);
        }
        assert_ne!(entries[0].cwd, entries[2].cwd);
        assert_eq!(entries[4].cwd, repo);
        assert!(entries[4].branch.is_none() && entries[4].error.is_none());

        let (base, shared) = plan_targets(FanoutTargetsReq {
            targets: &targets, prompt: "update README", source_cwd: &repo, source_location: &Location::Native,
            home: &tmp.0, branch_prefix: "fan/", use_worktree: false,
        });
        assert!(base.is_none());
        assert!(shared.iter().all(|entry| entry.cwd == repo && entry.branch.is_none() && entry.error.is_none()));
    }

    #[test]
    fn plans_worktree_in_running_wsl_distro() {
        let Ok(distro) = std::env::var("WSL_DISTRO_NAME") else { return; };
        let tmp = Tmp::new("wsl-worktree");
        let repo = tmp.0.join("repo");
        fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        let location = Location::Wsl { distro };
        let targets = parse_targets("codex", "claude", &location, None);
        let (base, entries) = plan_targets(FanoutTargetsReq {
            targets: &targets, prompt: "update README", source_cwd: &repo, source_location: &location,
            home: &tmp.0, branch_prefix: "fan/", use_worktree: true,
        });
        assert!(base.is_some());
        assert!(entries[0].error.is_none(), "{:?}", entries[0].error);
        assert_eq!(entries[0].branch.as_deref(), Some("fan/codex-default"));
        assert!(entries[0].cwd.join("README").is_file());
    }

    #[test]
    fn saves_and_finds_recent_groups_and_preserves_corrupt_file() {
        let tmp = Tmp::new("groups");
        let path = FanoutStore::path(&tmp.0);
        let key = ThreadKey("child-thread".into());
        let mut store = FanoutStore::load(&path).unwrap();
        for index in 0..55 {
            store.insert(FanoutGroup {
                id: index.to_string(), prompt: "update README".into(), created_at: index,
                base_rev: Some("base".into()), source_cwd: tmp.0.clone(),
                entries: vec![FanoutEntry {
                    launch_computer: None,
                    launch_route: None,
                    key: (index == 54).then(|| key.clone()), provider: "codex".into(), model: None,
                    location: Location::Native, remote: None, cwd: tmp.0.clone(),
                    branch: Some("work".into()), error: None,
                }],
            });
        }
        store.save_atomic(&path).unwrap();
        let reloaded = FanoutStore::load(&path).unwrap();
        assert_eq!(reloaded, store);
        assert_eq!(reloaded.groups.len(), 50);
        assert_eq!(reloaded.groups.last().unwrap().id, "5");
        assert_eq!(reloaded.group_for_key(&key).unwrap().id, "54");

        fs::write(&path, b"{broken").unwrap();
        assert!(FanoutStore::load(&path).is_err());
        assert!(store.save_atomic(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{broken");
    }

}
