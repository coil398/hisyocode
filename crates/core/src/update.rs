use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct UpdateResult {
    pub available: bool,
    pub pulled: bool,
    pub local: String,
    pub remote: String,
    pub message: String,
}

pub fn check() -> Result<UpdateResult, String> {
    let root = find_repo().ok_or("リポジトリが見つかりません")?;
    remember(&root);
    let local_sha = git(&root, &["rev-parse", "HEAD"])?;
    let remote_sha = remote_sha(&root)?;
    if same_sha(&local_sha, &remote_sha) {
        return Ok(UpdateResult {
            available: false,
            pulled: false,
            local: short_sha(&local_sha),
            remote: short_sha(&remote_sha),
            message: String::new(),
        });
    }
    let message = git(&root, &["log", "-1", "--pretty=%s", &remote_sha]).unwrap_or_default();
    Ok(UpdateResult {
        available: true,
        pulled: false,
        local: short_sha(&local_sha),
        remote: short_sha(&remote_sha),
        message,
    })
}

pub fn install() -> Result<UpdateResult, String> {
    let Some(root) = find_repo() else {
        return Err("リポジトリが見つかりません".into());
    };
    remember(&root);
    let dirty = git(&root, &["status", "--porcelain", "-uno"]).unwrap_or_default();
    let stashed = if !dirty.trim().is_empty() {
        git_timeout(&root, &["stash", "push", "-m", "hisyocode-update"], 8_000).is_ok()
    } else {
        false
    };
    let local = git(&root, &["rev-parse", "HEAD"])?;
    let pull = git_timeout(&root, &["pull", "--ff-only", "origin", "main"], 45_000)
        .or_else(|_| git_timeout(&root, &["pull", "--ff-only"], 45_000));
    let pop = if stashed {
        Some(git_timeout(&root, &["stash", "pop"], 8_000))
    } else {
        None
    };
    pull?;
    if let Some(Err(e)) = pop {
        return Err(format!("stash pop に失敗: {e}"));
    }
    let now = git(&root, &["rev-parse", "HEAD"])?;
    let pulled = now != local;
    Ok(UpdateResult {
        available: false,
        pulled,
        local: short_sha(&now),
        remote: short_sha(&now),
        message: if pulled { "更新しました".into() } else { "すでに最新".into() },
    })
}

fn remote_sha(root: &Path) -> Result<String, String> {
    for spec in ["HEAD", "refs/heads/main", "refs/heads/master"] {
        if let Ok(out) = git_timeout(root, &["ls-remote", "origin", spec], 10_000) {
            if let Some(sha) = out.split_whitespace().next() {
                if sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Ok(sha.to_string());
                }
            }
        }
    }
    Err("ソースの更新を確認できません".into())
}

fn same_sha(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

pub fn repo_path() -> Option<PathBuf> {
    find_repo()
}

pub fn repo_dir() -> Option<PathBuf> {
    find_repo()
}

fn find_repo() -> Option<PathBuf> {
    find_repo_from(std::env::current_exe().ok().as_deref(), &crate::sys::home_dir())
}

fn find_repo_from(exe: Option<&Path>, home: &Path) -> Option<PathBuf> {
    if let Some(root) = exe.and_then(Path::parent)
        .and_then(|dir| dir.ancestors().find(|p| is_repo(p)))
    {
        return Some(root.to_path_buf());
    }
    let saved = crate::plugins::load_config(home).clone_path.map(PathBuf::from);
    saved.into_iter().chain([
        "hisyocode", "src/hisyocode", "code/hisyocode", "dev/hisyocode",
        "git/hisyocode", "Projects/hisyocode", "projects/hisyocode",
    ].into_iter().map(|rel| home.join(rel))).find(|p| is_repo(p))
}

fn is_repo(p: &Path) -> bool {
    p.join(".git").exists() && std::fs::read_to_string(p.join("crates/core/Cargo.toml"))
        .ok().and_then(|text| text.parse::<toml::Table>().ok())
        .is_some_and(|manifest| manifest.get("package").and_then(|pkg| pkg.get("name"))
            .and_then(toml::Value::as_str) == Some("hisyocode-core"))
}

fn remember(root: &Path) {
    let home = crate::sys::home_dir();
    if home.as_os_str().is_empty() {
        return;
    }
    let mut cfg = crate::plugins::load_config(&home);
    let s = root.to_string_lossy().to_string();
    if cfg.clone_path.as_deref() != Some(s.as_str()) {
        cfg.clone_path = Some(s);
        let _ = crate::plugins::save_config(&home, &cfg);
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    git_timeout(root, args, 4000)
}

fn read_pipe(pipe: Option<impl std::io::Read>) -> String {
    let mut text = String::new();
    if let Some(mut pipe) = pipe {
        let _ = std::io::Read::read_to_string(&mut pipe, &mut text);
    }
    text
}

fn git_timeout(root: &Path, args: &[&str], ms: u64) -> Result<String, String> {
    let mut child = crate::sys::cmd("git")
        .args(args)
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || read_pipe(stdout));
    let err_reader = std::thread::spawn(move || read_pipe(stderr));
    let start = std::time::Instant::now();
    let st = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if start.elapsed().as_millis() as u64 > ms => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err("timeout".into());
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(30)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    };
    let stdout_text = out_reader.join().unwrap_or_default();
    let stderr_text = err_reader.join().unwrap_or_default();
    if !st.success() {
        return Err(stderr_text.trim().to_string());
    }
    Ok(stdout_text.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_prefers_its_own_checkout_and_rejects_an_unrelated_saved_repo() {
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("build");
        let saved = home.path().join("saved");
        let default = home.path().join("src/hisyocode");
        for path in [&source, &saved, &default] {
            std::fs::create_dir_all(path.join("crates/core")).unwrap();
            std::fs::write(path.join(".git"), "gitdir: elsewhere").unwrap();
            std::fs::write(path.join("crates/core/Cargo.toml"), "[package]\nname = 'hisyocode-core'").unwrap();
        }
        let cfg = crate::plugins::Config {
            clone_path: Some(saved.to_str().unwrap().into()), ..Default::default()
        };
        crate::plugins::save_config(home.path(), &cfg).unwrap();
        let exe = source.join("target/debug/hisyocode");
        assert_eq!(find_repo_from(Some(&exe), home.path()), Some(source));
        assert_eq!(find_repo_from(None, home.path()), Some(saved.clone()));
        std::fs::write(saved.join("crates/core/Cargo.toml"), "[package]\nname = 'unrelated'").unwrap();
        assert_eq!(find_repo_from(None, home.path()), Some(default));
    }
}
