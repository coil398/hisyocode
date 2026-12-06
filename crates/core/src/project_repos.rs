//! 1 プロジェクトに複数リポジトリを載せる（除外とサブモジュール検出）。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRepos {
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoEntry {
    pub path: PathBuf,
    pub excluded: bool,
    pub submodules: Vec<String>,
}

pub fn path(project: &Path) -> PathBuf {
    project.join(".hisyocode/repos.json")
}

pub fn load(project: &Path) -> ProjectRepos {
    let Ok(raw) = fs::read_to_string(path(project)) else {
        return ProjectRepos::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// 登録した追加フォルダだけを読む。サブモジュールの探索は行わない。
pub fn configured_roots(project: &Path) -> Vec<PathBuf> {
    let config = load(project);
    config.roots.iter().filter_map(|raw| {
        let path = Path::new(raw);
        if raw.trim().is_empty() { return None; }
        let root = if path.is_absolute() { path.to_owned() } else { project.join(path) };
        (!config.exclude.iter().any(|pattern| {
            is_excluded(pattern, raw) || is_excluded(pattern, &root.to_string_lossy())
        })).then_some(root)
    }).collect()
}

pub fn save(project: &Path, repos: &ProjectRepos) -> Result<(), String> {
    if !project.is_dir() {
        return Err("フォルダがありません".into());
    }
    if let Some(dir) = path(project).parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(
        path(project),
        serde_json::to_string_pretty(repos).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

fn normalize(project: &Path, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("パスを入力してください".into());
    }
    let path = PathBuf::from(trimmed);
    let path = if path.is_absolute() {
        path
    } else {
        project.join(path)
    };
    Ok(path.to_string_lossy().to_string())
}

pub fn is_excluded(pattern: &str, repo: &str) -> bool {
    let pattern = pattern.trim();
    let repo = repo.replace('\\', "/");
    if pattern.is_empty() {
        return false;
    }
    if let Some(rest) = pattern.strip_prefix('*') {
        return repo.ends_with(rest);
    }
    if let Some(rest) = pattern.strip_suffix('*') {
        return repo.starts_with(rest);
    }
    Path::new(&repo) == Path::new(pattern) || repo.ends_with(&format!("/{pattern}"))
}

pub fn add_root(project: &Path, raw: &str) -> Result<ProjectRepos, String> {
    let path = normalize(project, raw)?;
    let mut repos = load(project);
    if !repos.roots.iter().any(|item| item == &path) {
        repos.roots.push(path);
    }
    save(project, &repos)?;
    Ok(repos)
}

pub fn remove_root(project: &Path, raw: &str) -> Result<ProjectRepos, String> {
    let path = normalize(project, raw)?;
    let mut repos = load(project);
    repos.roots.retain(|item| item != &path && Path::new(item) != Path::new(raw.trim()));
    save(project, &repos)?;
    Ok(repos)
}

pub fn add_exclude(project: &Path, pattern: &str) -> Result<ProjectRepos, String> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Err("除外を入力してください".into());
    }
    let mut repos = load(project);
    if !repos.exclude.iter().any(|item| item == pattern) {
        repos.exclude.push(pattern.to_string());
    }
    save(project, &repos)?;
    Ok(repos)
}

pub fn submodules(repo: &Path) -> Vec<String> {
    let out = crate::sys::cmd("git")
        .current_dir(repo)
        .args(["submodule", "status", "--recursive"])
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            // " 040000 hash path (desc)" or "-hash path"
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                Some(parts[1].to_string())
            } else {
                None
            }
        })
        .collect()
}

pub fn list(project: &Path) -> Vec<RepoEntry> {
    let cfg = load(project);
    let mut paths = vec![project.to_path_buf()];
    for root in &cfg.roots {
        let path = PathBuf::from(root);
        if !paths.iter().any(|item| item == &path) {
            paths.push(path);
        }
    }
    paths
        .into_iter()
        .map(|path| {
            let display = path.to_string_lossy();
            let excluded = cfg.exclude.iter().any(|pattern| is_excluded(pattern, &display));
            let subs = if excluded { Vec::new() } else { submodules(&path) };
            RepoEntry {
                path,
                excluded,
                submodules: subs,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-prepos-{}-{}",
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
    fn add_and_exclude_roots() {
        let project = temp();
        let extra = project.join("other");
        fs::create_dir_all(&extra).unwrap();
        add_root(&project, &extra.to_string_lossy()).unwrap();
        add_exclude(&project, "*/other").unwrap();
        let rows = list(&project);
        assert_eq!(rows.len(), 2);
        assert!(!rows[0].excluded);
        assert!(rows[1].excluded);
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn configured_roots_resolve_relative_paths_and_skip_excluded_entries() {
        let project = temp();
        save(&project, &ProjectRepos {
            roots: vec!["src/repo".into(), "vendor/repo".into(), " ".into()],
            exclude: vec!["vendor/*".into()],
        }).unwrap();
        assert_eq!(configured_roots(&project), [project.join("src/repo")]);
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn exclude_patterns() {
        assert!(is_excluded("*/vendor", "/tmp/example/vendor"));
        assert!(!is_excluded("*/vendor", "/tmp/example/src"));
    }
}
