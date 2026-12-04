//! `gh` があれば Issue を一覧・作成する。Linear は扱わない。トークンは読まない。

use std::path::Path;

/// `HISYOCODE_GH` があればそれを使う（pr_open / githost と同じ）。
fn gh_bin() -> String {
    std::env::var("HISYOCODE_GH").unwrap_or_else(|_| "gh".into())
}

pub fn available() -> bool {
    crate::sys::cmd(gh_bin())
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn list(cwd: &Path) -> Result<String, String> {
    if !cwd.is_dir() {
        return Err("フォルダがありません".into());
    }
    run(cwd, &["issue", "list", "--limit", "10"])
}

pub fn create(cwd: &Path, title: &str, body: &str) -> Result<String, String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("タイトルを入力してください".into());
    }
    if !cwd.is_dir() {
        return Err("フォルダがありません".into());
    }
    run(
        cwd,
        &["issue", "create", "--title", title, "--body", body],
    )
}

fn run(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = crate::sys::cmd(gh_bin())
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "gh がありません".into()
            } else {
                e.to_string()
            }
        })?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        return Ok(if stdout.is_empty() {
            "完了".into()
        } else {
            stdout
        });
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if stderr.is_empty() { stdout } else { stderr })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rejects_empty_title_and_missing_dir() {
        assert_eq!(create(Path::new("."), "", "x").unwrap_err(), "タイトルを入力してください");
        let missing = std::env::temp_dir().join("hisyocode-no-such-issue-dir");
        let _ = fs::remove_dir_all(&missing);
        assert_eq!(create(&missing, "t", "").unwrap_err(), "フォルダがありません");
        assert_eq!(list(&missing).unwrap_err(), "フォルダがありません");
    }
}
