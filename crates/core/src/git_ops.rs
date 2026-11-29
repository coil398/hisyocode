//! リポジトリの clone / 新規作成 / 既存 remote への公開。ホストのアカウント作成はしない。

use std::fs;
use std::path::{Path, PathBuf};

fn git(cwd: Option<&Path>, args: &[&str]) -> Result<String, String> {
    let mut cmd = crate::sys::cmd("git");
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    cmd.args(args);
    let out = cmd.output().map_err(|_| "git がない".to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { "git が失敗した".into() } else { err })
    }
}

fn reject_empty(value: &str, what: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        Err(format!("{what}が空"))
    } else {
        Ok(())
    }
}

pub fn init(path: &Path) -> Result<PathBuf, String> {
    if path.exists() && !path.is_dir() {
        return Err("フォルダではない".into());
    }
    fs::create_dir_all(path).map_err(|e| e.to_string())?;
    if path.join(".git").exists() {
        return Err("既にリポジトリがある".into());
    }
    git(Some(path), &["init"])?;
    Ok(path.to_path_buf())
}

pub fn clone(url: &str, dest: &Path) -> Result<PathBuf, String> {
    reject_empty(url, "URL")?;
    if dest.exists() {
        return Err("複製先がすでにある".into());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    git(None, &["clone", "--", url, &dest.to_string_lossy()])?;
    Ok(dest.to_path_buf())
}

pub fn add_remote(path: &Path, name: &str, url: &str) -> Result<(), String> {
    reject_empty(url, "URL")?;
    let name = if name.trim().is_empty() { "origin" } else { name.trim() };
    if name.starts_with('-') {
        return Err("remote 名が不正".into());
    }
    if git(Some(path), &["remote", "get-url", "--", name]).is_ok() {
        git(Some(path), &["remote", "set-url", "--", name, url])?;
    } else {
        git(Some(path), &["remote", "add", "--", name, url])?;
    }
    Ok(())
}

/// ユーザーが渡した URL を remote にし、現在の HEAD を push する。リポジトリの新規作成 API は呼ばない。
pub fn publish(path: &Path, url: &str) -> Result<String, String> {
    let url = url.trim();
    if !url.is_empty() {
        add_remote(path, "origin", url)?;
    }
    let remotes = git(Some(path), &["remote"])?;
    if remotes.lines().all(|line| line.trim() != "origin") {
        return Err("remote がない".into());
    }
    git(Some(path), &["push", "-u", "origin", "HEAD"])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-gitops-{}-{}",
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
    fn init_and_clone_local_repo() {
        let root = temp();
        let src = root.join("src");
        init(&src).unwrap();
        git(Some(&src), &["config", "user.email", "dev@example.com"]).unwrap();
        git(Some(&src), &["config", "user.name", "dev"]).unwrap();
        fs::write(src.join("README.md"), "ok").unwrap();
        git(Some(&src), &["add", "README.md"]).unwrap();
        git(Some(&src), &["commit", "-m", "init"]).unwrap();
        let dest = root.join("copy");
        clone(&src.to_string_lossy(), &dest).unwrap();
        assert!(dest.join("README.md").exists());
        assert_eq!(init(&src).unwrap_err(), "既にリポジトリがある");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn publish_without_remote_is_refused() {
        let root = temp();
        init(&root).unwrap();
        assert_eq!(publish(&root, "").unwrap_err(), "remote がない");
        let _ = fs::remove_dir_all(&root);
    }
}
