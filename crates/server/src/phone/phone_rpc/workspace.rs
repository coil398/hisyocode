//! スマホから開く作業フォルダのファイル・ターミナル・Git。

use std::path::Component;

use base64::Engine;
use hisyocode_core::agent::location::HostOs;
use hisyocode_core::terminal::{spawn_shell, ProjectTerminal};
use hisyocode_core::{text::file_view, git::pr_open};

use super::*;

const TEXT_LIMIT: u64 = 300_000;
const IMAGE_LIMIT: u64 = 2_000_000;
const ECHO_WAIT: Duration = Duration::from_millis(60);

pub(super) const METHODS: &[&str] = &[
    "phone.files",
    "phone.file",
    "phone.terminal",
    "phone.git",
    "phone.gitFile",
    "phone.review",
    "phone.prs",
    "phone.commit",
];

/// gh・push・コミットなどネットワークや hook を待つ呼び出し。作業スレッドの外で動かす。
pub(super) const SLOW_METHODS: &[&str] = &["phone.git", "phone.gitFile", "phone.review", "phone.prs", "phone.commit", "phone.archiveStatus"];

pub(super) fn run_slow(project: &ProjectDirectory, method: &str, body: Value) -> Result<Value, String> {
    match method {
        "phone.git" => git(project),
        "phone.review" | "phone.gitFile" => review(project, method, decode(body)?),
        "phone.prs" => {
            let query: ReviewQuery = decode(body)?;
            let repos = repositories(project)?;
            let repo = match query.repository {
                Some(_) => review_repository(&repos, query.repository.as_deref())?,
                None => repos.first().unwrap_or(project),
            };
            prs(repo, query.repository.is_some())
        }
        "phone.commit" => {
            let query: CommitBody = decode(body)?;
            if let Some(selected) = &query.repository {
                let repos = repositories(project)?;
                let repo = review_repository(&repos, Some(selected))?;
                commit(repo, query)
            } else {
                commit(project, query)
            }
        }
        _ => Err("unknown method".into()),
    }
}

pub(super) struct PhoneTerminal {
    term: ProjectTerminal,
    version: u64,
}

#[derive(Deserialize)]
struct Where {
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
}

#[derive(Deserialize)]
struct PathQuery {
    #[serde(default)]
    path: String,
}

#[derive(Deserialize)]
struct TerminalQuery {
    input: Option<String>,
    since: Option<u64>,
    cols: Option<u16>,
    rows: Option<u16>,
    #[serde(default)]
    restart: bool,
}

#[derive(Deserialize)]
struct CommitBody {
    message: String,
    repository: Option<PathBuf>,
    #[serde(default)]
    push: bool,
}

fn relative(path: &str) -> Result<PathBuf, String> {
    let path = Path::new(path);
    if path.components().all(|part| matches!(part, Component::Normal(_) | Component::CurDir)) {
        Ok(path.to_owned())
    } else {
        Err("フォルダの外は開けません".into())
    }
}

fn resolve(project: &ProjectDirectory, path: &str) -> Result<PathBuf, String> {
    let root = project_files::filesystem_root(project)?;
    let full = root.join(relative(path)?);
    let inside = full.canonicalize().map_err(|_| "ファイルがありません".to_string())?
        .starts_with(root.canonicalize().map_err(|_| "フォルダがありません".to_string())?);
    if inside { Ok(full) } else { Err("フォルダの外は開けません".into()) }
}

impl Phone {
    pub(super) fn workspace(
        &mut self,
        backend: &impl Backend,
        home: &Path,
        method: &str,
        body: Value,
        sidebar: Option<&SidebarSnapshot>,
    ) -> Result<Value, String> {
        let project = self.locate(backend, home, &body, sidebar)?;
        match method {
            "phone.files" => files(&project, decode(body)?),
            "phone.file" => file(&project, decode(body)?),
            "phone.terminal" => self.terminal(home, &project, decode(body)?),
            // 本番では ws.rs が先に phone_slow へ回す。直接呼ぶテスト用。
            _ => run_slow(&project, method, body),
        }
    }

    pub(super) fn locate(
        &mut self,
        backend: &impl Backend,
        home: &Path,
        body: &Value,
        sidebar: Option<&SidebarSnapshot>,
    ) -> Result<ProjectDirectory, String> {
        let place: Where = decode(body.clone())?;
        if sidebar.is_none() {
            self.refresh(backend);
        }
        if !self.is_known_project(home, sidebar, &place.cwd, &place.location) {
            return Err("フォルダが見つかりません".into());
        }
        ProjectDirectory::new(&place.cwd, place.location)
    }

    fn terminal(&mut self, home: &Path, project: &ProjectDirectory, query: TerminalQuery) -> Result<Value, String> {
        let key = project.key();
        if query.restart {
            if let Some(mut old) = self.terminals.remove(&key) {
                let _ = old.term.close();
            }
        }
        if !self.terminals.contains_key(&key) {
            let choice = project.shell()?;
            let env = hisyocode_core::project::project_ports::project_env(home, project);
            let io = spawn_shell(&choice, Some(&project.cwd), HostOs::current(), &env)?;
            self.terminals.insert(key.clone(), PhoneTerminal { term: ProjectTerminal::new(io), version: 1 });
        }
        let shell = self.terminals.get_mut(&key).ok_or("ターミナルを開けませんでした")?;
        if let (Some(cols), Some(rows)) = (query.cols, query.rows) {
            shell.term.resize(cols.clamp(20, 200), rows.clamp(5, 100), 0, 0)?;
        }
        if shell.term.running() {
            if let Some(input) = &query.input {
                shell.term.write(input.as_bytes())?;
                std::thread::sleep(ECHO_WAIT);
            }
            for _ in 0..64 {
                if !shell.term.poll_changed()? {
                    break;
                }
                shell.version += 1;
            }
            if shell.term.exit_code()?.is_some() {
                while matches!(shell.term.poll_changed(), Ok(true)) {
                    shell.version += 1;
                }
                shell.term.finish_with_error("ターミナルを終了しました");
                shell.version += 1;
            }
        }
        let mut reply = json!({ "version": shell.version, "running": shell.term.running() });
        if query.since != Some(shell.version) {
            let text = shell.term.text();
            let text = text.lines().map(str::trim_end).collect::<Vec<_>>().join("\n");
            reply["text"] = json!(text.trim_end());
        }
        Ok(reply)
    }
}

fn files(project: &ProjectDirectory, query: PathQuery) -> Result<Value, String> {
    let root = project_files::filesystem_root(project)?;
    let directory = resolve(project, &query.path)?;
    if !directory.is_dir() {
        return Err("フォルダではありません".into());
    }
    let relative = directory.strip_prefix(&root).map_err(|_| "フォルダの外は開けません")?;
    let entries = project_files::list(&root, relative, false).map_err(|_| "フォルダを読めませんでした")?;
    Ok(json!({
        "path": relative.to_string_lossy().replace('\\', "/"),
        "entries": entries.iter().map(|entry| json!({
            "name": entry.name(),
            "path": entry.path.to_string_lossy().replace('\\', "/"),
            "directory": entry.directory,
        })).collect::<Vec<_>>(),
    }))
}

fn file(project: &ProjectDirectory, query: PathQuery) -> Result<Value, String> {
    let path = resolve(project, &query.path)?;
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    if file_view::is_image(&path) {
        let length = std::fs::metadata(&path).map_err(|_| "ファイルを読めませんでした")?.len();
        if length > IMAGE_LIMIT {
            return Err("ファイルが大きすぎます".into());
        }
        let bytes = std::fs::read(&path).map_err(|_| "ファイルを読めませんでした")?;
        let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("png").to_ascii_lowercase();
        let mime = match ext.as_str() {
            "jpg" => "jpeg".to_owned(),
            "ico" => "x-icon".to_owned(),
            _ => ext,
        };
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        return Ok(json!({ "name": name, "kind": "image", "mime": format!("image/{mime}"), "data": data }));
    }
    let loaded = file_view::load_limited(&path, TEXT_LIMIT)?;
    if !loaded.kind.editable() {
        return Err("このファイルは開けません".into());
    }
    Ok(json!({ "name": name, "kind": "text", "text": loaded.text }))
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ReviewScope {
    #[default]
    Working,
    Staged,
    Unstaged,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewQuery {
    repository: Option<PathBuf>,
    #[serde(default)]
    scope: ReviewScope,
    file_id: Option<String>,
}

fn candidate_roots(project: &ProjectDirectory) -> Vec<PathBuf> {
    use hisyocode_core::project::project_repos;
    let mut candidates = vec![project.cwd.clone()];
    if let Ok(config_root) = project_files::filesystem_root(project) {
        // Read repository registrations in the host filesystem and interpret their paths
        // in the same execution environment as the conversation.
        let config = project_repos::load(&config_root);
        candidates.extend(
            config
                .roots
                .iter()
                .filter(|root| !root.trim().is_empty())
                .filter(|raw| {
                    !config
                        .exclude
                        .iter()
                        .any(|pattern| project_repos::is_excluded(pattern, raw))
                })
                .map(|root| project.cwd.join(root))
                .filter(|root| {
                    !config
                        .exclude
                        .iter()
                        .any(|pattern| project_repos::is_excluded(pattern, &root.to_string_lossy()))
                }),
        );
    }
    candidates
}

fn repositories(project: &ProjectDirectory) -> Result<Vec<ProjectDirectory>, String> {
    let candidates = candidate_roots(project);
    let mut repos: Vec<ProjectDirectory> = Vec::new();
    for (index, candidate) in candidates.into_iter().enumerate() {
        let repository = ProjectDirectory::new(&candidate, project.location.clone())
            .and_then(|candidate| project_git::branches(&candidate))
            .and_then(|branches| branches.map(|branches|
                ProjectDirectory::new(&branches.root, project.location.clone())
            ).transpose());
        let repository = match repository {
            Ok(Some(repository)) => repository,
            Ok(None) => continue,
            Err(error) if index == 0 => return Err(error),
            Err(error) => {
                hisyocode_core::dlog::kv("phone.review.repository_unavailable", &[
                    ("path", &candidate.to_string_lossy()), ("error", &error),
                ]);
                continue;
            }
        };
        if repos.iter().all(|repo| repo.cwd != repository.cwd) {
            repos.push(repository);
        }
    }
    Ok(repos)
}

fn review_repository<'a>(repos: &'a [ProjectDirectory], selected: Option<&Path>) -> Result<&'a ProjectDirectory, String> {
    repos.iter().find(|repo| selected.is_none_or(|path| repo.cwd == path))
        .ok_or_else(|| "リポジトリが見つかりません".into())
}

pub(super) fn registered_repository(project: &ProjectDirectory, selected: &Path) -> Result<ProjectDirectory, String> {
    let target = std::fs::canonicalize(selected).unwrap_or_else(|_| selected.to_path_buf());
    for candidate in candidate_roots(project) {
        let resolved = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        if candidate == selected || resolved == target {
            return ProjectDirectory::new(&candidate, project.location.clone());
        }
    }
    Err("リポジトリが見つかりません".into())
}

fn review_file_id(file: &project_git::ReviewFile) -> String {
    let kind = if file.untracked { "u" } else { "t" };
    let path = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(file.path.as_os_str().as_encoded_bytes());
    format!("{kind}{path}")
}

fn review(project: &ProjectDirectory, method: &str, query: ReviewQuery) -> Result<Value, String> {
    let repos = repositories(project)?;
    if repos.is_empty() && query.repository.is_none() && method == "phone.review" {
        return Ok(json!({ "repositories": [], "files": [] }));
    }
    let repo = review_repository(&repos, query.repository.as_deref())?;
    let scope = match query.scope {
        ReviewScope::Working => project_git::DiffScope::Working,
        ReviewScope::Staged => project_git::DiffScope::Staged,
        ReviewScope::Unstaged => project_git::DiffScope::Unstaged,
    };
    let files = project_git::scoped_review_files(repo, &scope)?;
    if method == "phone.gitFile" {
        let id = query.file_id.ok_or("ファイルを選んでください")?;
        let file = files.iter().find(|file| review_file_id(file) == id)
            .ok_or("差分が見つかりません。更新してください")?;
        let file = project_git::scoped_review_patch(repo, &scope, file)?;
        return Ok(json!({
            "path": file.path.to_string_lossy(),
            "hunks": file.hunks,
            "summary": file.summary,
        }));
    }
    let rows: Vec<_> = files.iter().map(|file| json!({
        "id": review_file_id(file),
        "path": file.path.to_string_lossy(),
        "added": file.added,
        "removed": file.removed,
        "untracked": file.untracked,
    })).collect();
    let branch = project_git::branches(repo)?.and_then(|branches| branches.current);
    let roots: Vec<_> = repos.iter().map(|repo| repo.cwd.to_string_lossy()).collect();
    Ok(json!({ "repositories": roots, "repository": repo.cwd.to_string_lossy(), "branch": branch, "files": rows }))
}

fn git(project: &ProjectDirectory) -> Result<Value, String> {
    let Some(refresh) = project_git::refresh(project, true, &[])? else {
        return Ok(json!({ "repository": false, "files": [], "pr": null }));
    };
    let diff = refresh.diff.transpose()?;
    let files = diff.map_or_else(Vec::new, |diff| diff.files).into_iter().map(|file| json!({
        "path": file.path.to_string_lossy().replace('\\', "/"),
        "added": file.added,
        "removed": file.removed,
        "untracked": file.untracked,
        "deleted": file.deleted,
    })).collect::<Vec<_>>();
    let pr = current_pr(project);
    Ok(json!({ "repository": true, "branch": refresh.branches.current, "files": files, "pr": pr }))
}

fn current_pr(project: &ProjectDirectory) -> Option<Value> {
    pr_open::status_in(project, None).ok().map(|pr| json!({
        "number": pr.number,
        "title": pr.title,
        "url": pr.url,
        "state": pr.state,
        "review": pr.review_decision,
        "checks": pr.checks.iter().map(|check| json!({
            "name": check.name,
            "state": match check.state {
                pr_open::CheckState::Passed => "passed",
                pr_open::CheckState::Pending => "pending",
                pr_open::CheckState::Failed => "failed",
                pr_open::CheckState::Skipped => "skipped",
            },
            "url": check.url,
        })).collect::<Vec<_>>(),
    }))
}

fn prs(project: &ProjectDirectory, review: bool) -> Result<Value, String> {
    let current = review.then(|| current_pr(project)).flatten();
    let list = match pr_open::list_open_in(project) {
        Ok(list) => list,
        Err(_) if current.is_some() => Vec::new(),
        Err(error) => return Err(error),
    };
    Ok(json!({ "current": current, "prs": list.iter().map(|pr| json!({
        "number": pr.number,
        "title": pr.title,
        "head": pr.head,
        "base": pr.base,
        "url": pr.url,
    })).collect::<Vec<_>>() }))
}

fn commit(project: &ProjectDirectory, body: CommitBody) -> Result<Value, String> {
    let message = body.message.trim();
    if message.is_empty() {
        return Err("コミットメッセージを入力してください".into());
    }
    project_git::commit_all(project, message)?;
    if body.push {
        project_git::push(project).map_err(|error| format!("コミットしました。push できませんでした: {error}"))?;
    }
    Ok(json!({ "committed": true, "pushed": body.push }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository() -> (tempfile::TempDir, ProjectDirectory) {
        let dir = tempfile::tempdir().unwrap();
        let project = ProjectDirectory::new(dir.path(), Location::Native).unwrap();
        git_command(&project, &["init", "-q"]);
        (dir, project)
    }

    fn git_command(project: &ProjectDirectory, args: &[&str]) {
        let output = hisyocode_core::sys::cmd("git").args(args)
            .current_dir(&project.cwd).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn review_lists_every_untracked_file_and_loads_the_last_patch_on_request() {
        let (_dir, project) = repository();
        for index in 0..60 {
            std::fs::write(project.cwd.join(format!("new-{index:02}.txt")), format!("line {index}\n")).unwrap();
        }
        for scope in ["working", "unstaged"] {
            let list = run_slow(&project, "phone.review", json!({ "scope": scope })).unwrap();
            let files = list["files"].as_array().unwrap();
            assert_eq!(files.len(), 60);
            let last = &files[59];
            assert_eq!(last["path"], "new-59.txt");
            assert_eq!(last["untracked"], true);
            assert!(last.get("hunks").is_none());
            let patch = run_slow(&project, "phone.gitFile", json!({ "scope": scope, "fileId": last["id"] })).unwrap();
            assert_eq!(patch["hunks"][0]["lines"][0]["text"], "line 59");
        }
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn review_distinguishes_non_utf8_paths_with_the_same_display_name() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let (_dir, project) = repository();
        let tracked = project.cwd.join(OsStr::from_bytes(b"file-\xfe.txt"));
        let untracked = project.cwd.join(OsStr::from_bytes(b"file-\xff.txt"));
        std::fs::write(&tracked, "staged\n").unwrap();
        git_command(&project, &["add", "-A"]);
        std::fs::write(&tracked, "tracked\n").unwrap();
        std::fs::write(untracked, "untracked\n").unwrap();
        let list = run_slow(&project, "phone.review", json!({})).unwrap();
        let files = list["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "file-�.txt");
        assert_eq!(files[0]["path"], files[1]["path"]);
        assert_ne!(files[0]["id"], files[1]["id"]);
        for (row, expected) in files.iter().zip(["tracked", "untracked"]) {
            let patch = run_slow(&project, "phone.gitFile", json!({ "fileId": row["id"] })).unwrap();
            assert_eq!(patch["hunks"][0]["lines"][0]["text"], expected);
        }
    }

    #[test]
    fn review_keeps_the_main_repository_when_an_additional_repository_moves() {
        let (_dir, project) = repository();
        let (_extra_dir, extra) = repository();
        let missing = project.cwd.join("removed");
        hisyocode_core::project::project_repos::add_root(&project.cwd, missing.to_str().unwrap()).unwrap();
        hisyocode_core::project::project_repos::add_root(&project.cwd, extra.cwd.to_str().unwrap()).unwrap();
        let list = run_slow(&project, "phone.review", json!({})).unwrap();
        assert_eq!(list["repositories"].as_array().unwrap().len(), 2);
        assert_eq!(list["repository"], list["repositories"][0]);
        assert!(run_slow(&project, "phone.review", json!({ "repository": missing })).is_err());
    }
}
