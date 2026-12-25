use super::*;

/// Issue への操作。GitHub の `gh issue` だけが対応する。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssueEdit {
    Comment(String),
    Close,
    Reopen,
    Labels { add: Vec<String>, remove: Vec<String> },
    Assignees { add: Vec<String>, remove: Vec<String> },
}

/// `a, -b` のような入力を追加と削除に分ける。
pub fn split_changes(text: &str) -> (Vec<String>, Vec<String>) {
    let mut add = Vec::new();
    let mut remove = Vec::new();
    for item in text.split(|c: char| c == ',' || c == '、') {
        let item = item.trim();
        if let Some(name) = item.strip_prefix('-') {
            if !name.is_empty() {
                remove.push(name.to_owned());
            }
        } else if !item.is_empty() {
            add.push(item.trim_start_matches('+').to_owned());
        }
    }
    (add, remove)
}

pub(super) fn issue_edit_args(number: u64, edit: &IssueEdit) -> Result<Vec<String>, String> {
    let number = number.to_string();
    let mut args: Vec<String> = vec!["issue".into()];
    match edit {
        IssueEdit::Comment(body) => {
            if body.trim().is_empty() {
                return Err("コメントを入力してください".into());
            }
            args.extend(["comment".into(), number, "--body".into(), body.clone()]);
        }
        IssueEdit::Close => args.extend(["close".into(), number]),
        IssueEdit::Reopen => args.extend(["reopen".into(), number]),
        IssueEdit::Labels { add, remove } | IssueEdit::Assignees { add, remove } => {
            if add.is_empty() && remove.is_empty() {
                return Err("変更がありません".into());
            }
            let (add_flag, remove_flag) = if matches!(edit, IssueEdit::Labels { .. }) {
                ("--add-label", "--remove-label")
            } else {
                ("--add-assignee", "--remove-assignee")
            };
            args.extend(["edit".into(), number]);
            if !add.is_empty() {
                args.extend([add_flag.into(), add.join(",")]);
            }
            if !remove.is_empty() {
                args.extend([remove_flag.into(), remove.join(",")]);
            }
        }
    }
    Ok(args)
}

pub fn edit_issue(repo: &Repository, number: u64, edit: &IssueEdit) -> Result<(), String> {
    if repo.host != GitHost::GitHub {
        return Err("この操作は GitHub でしか使えません".into());
    }
    gh(repo, issue_edit_args(number, edit)?).map(drop)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullEdit {
    pub add_reviewers: Vec<String>,
    pub remove_reviewers: Vec<String>,
    pub add_labels: Vec<String>,
    pub remove_labels: Vec<String>,
}

pub(super) fn pull_edit_args(number: u64, edit: &PullEdit) -> Result<Vec<String>, String> {
    let mut args = vec!["pr".into(), "edit".into(), number.to_string()];
    for (flag, names) in [
        ("--add-reviewer", &edit.add_reviewers),
        ("--remove-reviewer", &edit.remove_reviewers),
        ("--add-label", &edit.add_labels),
        ("--remove-label", &edit.remove_labels),
    ] {
        if names.is_empty() {
            continue;
        }
        let values = names.iter().map(|name| {
            let name = name.trim();
            if name.is_empty() || name.starts_with('-') {
                return Err("レビュアーまたはラベルの名前を確認してください");
            }
            // gh はラベルとレビュアーを CSV として読む。
            Ok(if name.contains([',', '"', '\r', '\n']) {
                format!("\"{}\"", name.replace('"', "\"\""))
            } else {
                name.to_owned()
            })
        }).collect::<Result<Vec<_>, _>>()?;
        args.extend([flag.into(), values.join(",")]);
    }
    if args.len() == 3 {
        return Err("変更を入力してください".into());
    }
    Ok(args)
}

pub fn edit_pull(repo: &Repository, number: u64, edit: &PullEdit) -> Result<(), String> {
    if repo.host != GitHost::GitHub {
        return Err("この操作は GitHub でしか使えません".into());
    }
    gh(repo, pull_edit_args(number, edit)?).map(drop)
}

/// リポジトリのメイン作業フォルダを取得する。
pub fn main_checkout(project: &ProjectDirectory) -> Result<ProjectDirectory, String> {
    let list = project_git::git(project, &["worktree", "list", "--porcelain", "-z"])?;
    let path = list.split(|byte| *byte == 0).next()
        .and_then(|field| field.strip_prefix(b"worktree "))
        .ok_or("メインの作業フォルダが見つかりません")?;
    ProjectDirectory::new(&crate::project::project_files::git_path(path), project.location.clone())
}

/// worktree の起点にするもの。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeSource {
    Pull { number: u64, branch: String, fork: bool },
    Issue { number: u64 },
}

/// worktree を切る起点とブランチ名。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeStart {
    pub base: String,
    pub branch: String,
}

/// PR は先頭コミットを取得して起点にし、Issue は既定ブランチを起点にする。
pub fn worktree_start(repo: &Repository, source: &WorktreeSource) -> Result<WorktreeStart, String> {
    let git = |args: &[&str]| project_git::git(&repo.project, args).map(|out| String::from_utf8_lossy(&out).trim().to_owned());
    match source {
        WorktreeSource::Pull { number, branch, fork } => {
            let refspec = match repo.host {
                GitHost::GitLab => format!("merge-requests/{number}/head"),
                GitHost::Bitbucket if *fork || branch.starts_with('-') => return Err("フォークの PR は取得できません".into()),
                GitHost::Bitbucket => branch.clone(),
                _ => format!("pull/{number}/head"),
            };
            git(&["fetch", "origin", &refspec])?;
            let base = git(&["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?;
            let local = project_git::branches(&repo.project)?.ok_or(UNSUPPORTED_ORIGIN)?.local;
            let branch = if *fork || local.iter().any(|name| name == branch) {
                format!("pr-{number}")
            } else {
                branch.clone()
            };
            Ok(WorktreeStart { base, branch })
        }
        WorktreeSource::Issue { number } => worktree_branch_start(&repo.project, &format!("issue-{number}")),
    }
}

/// 既定ブランチ（リモートがあればそちら）から `branch` を始める。
pub fn worktree_branch_start(project: &ProjectDirectory, branch: &str) -> Result<WorktreeStart, String> {
    let git = |args: &[&str]| project_git::git(project, args).map(|out| String::from_utf8_lossy(&out).trim().to_owned());
    let default = pr_open::default_base(project);
    let remote = format!("origin/{default}");
    let base = if git(&["rev-parse", "--verify", "--quiet", &format!("{remote}^{{commit}}")]).is_ok() {
        remote
    } else {
        default
    };
    Ok(WorktreeStart { base, branch: safe_branch(branch) })
}

fn safe_branch(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/') { c } else { '-' })
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == '-' || c == '/').replace("//", "/");
    if cleaned.is_empty() { "issue".into() } else { cleaned }
}

/// 手で入力したリモートブランチやコミットが解決できるか確かめる。
pub fn resolve_start(project: &ProjectDirectory, text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() || text.starts_with('-') {
        return Err("起点を入力してください".into());
    }
    project_git::git(project, &["rev-parse", "--verify", "--quiet", &format!("{text}^{{commit}}")])
        .map(|_| text.to_owned())
        .map_err(|_| format!("{text} が見つかりません"))
}

pub fn switch_pull(repo: &Repository, number: u64, branch: &str, fork: bool) -> Result<(), String> {
    let branches = project_git::branches(&repo.project)?.ok_or(UNSUPPORTED_ORIGIN)?;
    if !fork && branches.local.iter().any(|local| local == branch) {
        project_git::switch(&repo.project, branch, false)
    } else {
        let name = if fork {
            format!("pr-{number}")
        } else {
            branch.into()
        };
        gh(
            repo,
            vec![
                "pr".into(),
                "checkout".into(),
                number.to_string(),
                format!("--branch={name}"),
            ],
        )
        .map(drop)
    }
}
