use super::*;

pub(super) fn parse_numstat(text: &str) -> Result<Vec<DiffStat>, String> {
    let mut stats = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '\t');
        let additions = parts.next().unwrap_or("");
        let deletions = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        if path.is_empty() {
            return Err(format!("numstat: {line}"));
        }
        let additions = if additions == "-" {
            0
        } else {
            additions
                .parse()
                .map_err(|_| format!("numstat additions: {line}"))?
        };
        let deletions = if deletions == "-" {
            0
        } else {
            deletions
                .parse()
                .map_err(|_| format!("numstat deletions: {line}"))?
        };
        stats.push(DiffStat {
            path: PathBuf::from(path),
            additions,
            deletions,
        });
    }
    Ok(stats)
}

/// cwd の work tree を読む。ref・HEAD・index は更新しない。work tree の外なら None。
pub fn git_context(cwd: &Path) -> Option<GitContext> {
    let top = git(cwd, &["rev-parse", "--show-toplevel"]).ok()?;
    if top.is_empty() {
        return None;
    }
    let branch = match git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(name) if !name.is_empty() && name != "HEAD" => Some(name),
        _ => None,
    };
    Some(GitContext {
        branch,
        worktree: Some(git_filesystem_path(cwd, &top)),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkingChange {
    pub path: String,
    pub status: String,
}

/// `git status --porcelain`。リポジトリを変更しない。失敗時は空。
pub fn working_changes(cwd: &Path) -> Vec<WorkingChange> {
    checked_working_changes(cwd).unwrap_or_default()
}

pub fn checked_working_changes(cwd: &Path) -> Result<Vec<WorkingChange>, String> {
    let args = ["status", "--porcelain", "-z", "-uall"];
    git_output(&args, git_command(cwd, &args, None)?.output()).map(|output| parse_porcelain_z(&output))
}

#[derive(Clone, Copy, Default)]
pub struct ArchiveGitStatus {
    pub(super) modified: usize,
    pub(super) unpushed: u64,
    pub(super) changes_unknown: bool,
    pub(super) commits_unknown: bool,
}

impl ArchiveGitStatus {
    pub fn inspect(cwd: &Path) -> Self {
        let mut status = Self::default();
        match checked_working_changes(cwd) {
            Ok(changes) => status.modified = changes.len(),
            Err(error) => {
                crate::dlog::err("thread.archive.git_status", &error);
                status.changes_unknown = true;
                return status;
            }
        }
        match unpushed_commits(cwd) {
            Ok(count) => status.unpushed = count,
            Err(error) => {
                crate::dlog::err("thread.archive.git_commits", &error);
                status.commits_unknown = true;
            }
        }
        status
    }

    pub fn warnings(checks: impl IntoIterator<Item = Self>) -> Vec<String> {
        let mut total = Self::default();
        for check in checks {
            total.modified += check.modified;
            total.unpushed += check.unpushed;
            total.changes_unknown |= check.changes_unknown;
            total.commits_unknown |= check.commits_unknown;
        }
        let mut warnings = Vec::new();
        if total.modified > 0 {
            warnings.push(format!("未コミットの変更 {} 件", total.modified));
        }
        if total.unpushed > 0 {
            warnings.push(format!("未プッシュのコミット {} 件", total.unpushed));
        }
        if total.changes_unknown {
            warnings.push("変更の有無を確認できませんでした".into());
        }
        if total.commits_unknown {
            warnings.push("未プッシュのコミットを確認できませんでした".into());
        }
        warnings
    }
}

fn unpushed_commits(cwd: &Path) -> Result<u64, String> {
    let count = match git(cwd, &["rev-list", "--count", "@{upstream}..HEAD"]) {
        Ok(count) => count,
        Err(_) => {
            if git(cwd, &["for-each-ref", "--count=1", "refs/remotes/"])?.is_empty() {
                return Err("比較するリモート追跡ブランチが見つかりません".into());
            }
            git(cwd, &["rev-list", "--count", "HEAD", "--not", "--remotes"])?
        }
    };
    count.parse().map_err(|error: std::num::ParseIntError| error.to_string())
}

pub fn parse_porcelain(text: &str) -> Vec<WorkingChange> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.len() < 3 {
            continue;
        }
        let status = line[..2].trim().to_string();
        let rest = line[2..].trim();
        let path = rest
            .split_once(" -> ")
            .map(|(_, after)| after)
            .unwrap_or(rest)
            .to_string();
        if status.is_empty() || path.is_empty() {
            continue;
        }
        out.push(WorkingChange { path, status });
    }
    out
}

/// `git status --porcelain -z` の結果。変更名の後の項目は元の名前なので飛ばす。
pub(crate) fn parse_porcelain_z(bytes: &[u8]) -> Vec<WorkingChange> {
    let text = String::from_utf8_lossy(bytes);
    let mut entries = text.split('\0');
    let mut out = Vec::new();
    while let Some(entry) = entries.next() {
        let Some((status, path)) = entry.split_at_checked(2) else { continue };
        if status.contains(['R', 'C']) {
            entries.next();
        }
        out.push(WorkingChange { path: path.trim_start().to_owned(), status: status.trim().to_owned() });
    }
    out
}

/// `@{upstream}...HEAD` の (behind, ahead)。upstream が無いときは None。
pub fn ahead_behind(cwd: &Path) -> Option<(u64, u64)> {
    let text = git(cwd, &["rev-list", "--left-right", "--count", "@{upstream}...HEAD"]).ok()?;
    parse_ahead_behind(&text)
}

pub fn parse_ahead_behind(text: &str) -> Option<(u64, u64)> {
    let mut parts = text.split_whitespace();
    let behind = parts.next()?.parse().ok()?;
    let ahead = parts.next()?.parse().ok()?;
    Some((behind, ahead))
}
