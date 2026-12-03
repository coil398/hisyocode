//! 同じプロンプトを複数モデルへ。モデルごとに worktree を分けられる。
//! プロセスの起動は呼び出し側（所有プロバイダの start）。

use std::path::{Path, PathBuf};

use crate::generate;
use crate::worktrees;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanoutReq<'a> {
    pub models: &'a [String],
    pub prompt: &'a str,
    pub cwd: &'a Path,
    pub hisyocode_base: &'a Path,
    pub branch_prefix: &'a str,
    pub use_worktree: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanoutPlan {
    pub model: String,
    pub cwd: PathBuf,
    pub branch: Option<String>,
}

pub fn plan(req: FanoutReq<'_>) -> Result<Vec<FanoutPlan>, String> {
    if req.prompt.trim().is_empty() {
        return Err("空".into());
    }
    let mut models = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for model in req.models {
        let trimmed = model.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            continue;
        }
        models.push(trimmed.to_string());
    }
    if models.is_empty() {
        return Err("モデルがありません".into());
    }
    let mut out = Vec::new();
    let mut taken = std::collections::BTreeSet::new();
    for (index, model) in models.into_iter().enumerate() {
        let (cwd, branch) = if req.use_worktree {
            let slug = generate::branch_name(&model).unwrap_or_else(|| format!("m{index}"));
            let branch = unique_branch(&format!("{}{slug}", req.branch_prefix), &mut taken);
            let dest = worktrees::create_worktree(req.cwd, &branch, req.hisyocode_base)
                .map_err(|err| err.to_string())?;
            (dest, Some(branch))
        } else {
            (req.cwd.to_path_buf(), None)
        };
        out.push(FanoutPlan {
            model,
            cwd,
            branch,
        });
    }
    Ok(out)
}

fn unique_branch(base: &str, taken: &mut std::collections::BTreeSet<String>) -> String {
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
    fn plans_shared_cwd_or_one_worktree_per_model() {
        let tmp = Tmp::new("repo");
        let repo = tmp.0.join("repo");
        let base = tmp.0.join("base");
        fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        let models = vec!["opus".into(), "  opus  ".into(), "sonnet".into(), "".into()];
        let shared = plan(FanoutReq {
            models: &models,
            prompt: "fix typo",
            cwd: &repo,
            hisyocode_base: &base,
            branch_prefix: "hisyocode/",
            use_worktree: false,
        })
        .unwrap();
        assert_eq!(shared.len(), 2);
        assert_eq!(shared[0].cwd, repo);
        assert_eq!(shared[0].branch, None);
        assert_eq!(shared[1].model, "sonnet");

        let split = plan(FanoutReq {
            models: &["opus".into(), "sonnet".into()],
            prompt: "fix typo",
            cwd: &repo,
            hisyocode_base: &base,
            branch_prefix: "hisyocode/",
            use_worktree: true,
        })
        .unwrap();
        assert_eq!(split.len(), 2);
        assert_eq!(split[0].branch.as_deref(), Some("hisyocode/opus"));
        assert_eq!(split[1].branch.as_deref(), Some("hisyocode/sonnet"));
        assert_ne!(split[0].cwd, split[1].cwd);
        assert!(split[0].cwd.starts_with(&base));
        assert!(split[0].cwd.exists());
        assert!(plan(FanoutReq {
            models: &["opus".into()],
            prompt: "  ",
            cwd: &repo,
            hisyocode_base: &base,
            branch_prefix: "hisyocode/",
            use_worktree: false,
        })
        .is_err());
    }
}
