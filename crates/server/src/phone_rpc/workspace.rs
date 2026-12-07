//! スマホから開く作業フォルダのファイル・ターミナル・Git。

use std::path::Component;

use base64::Engine;
use hisyocode_core::agent::location::HostOs;
use hisyocode_core::terminal::{spawn_shell, ProjectTerminal};
use hisyocode_core::{file_view, pr_open};

use super::*;

const TEXT_LIMIT: u64 = 300_000;
const IMAGE_LIMIT: u64 = 2_000_000;
const ECHO_WAIT: Duration = Duration::from_millis(60);

pub(super) const METHODS: &[&str] = &[
    "phone.files",
    "phone.file",
    "phone.terminal",
    "phone.git",
    "phone.prs",
    "phone.commit",
];

/// gh・push・コミットなどネットワークや hook を待つ呼び出し。作業スレッドの外で動かす。
pub(super) const SLOW_METHODS: &[&str] = &["phone.git", "phone.prs", "phone.commit", "phone.archiveStatus"];

pub(super) fn run_slow(project: &ProjectDirectory, method: &str, body: Value) -> Result<Value, String> {
    match method {
        "phone.git" => git(project),
        "phone.prs" => prs(project),
        "phone.commit" => commit(project, decode(body)?),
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
            return Err("プロジェクトが見つかりません".into());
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
            let env = hisyocode_core::project_ports::project_env(home, project);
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
    let pr = pr_open::status_in(project, None).ok().map(|pr| json!({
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
    }));
    Ok(json!({ "repository": true, "branch": refresh.branches.current, "files": files, "pr": pr }))
}

fn prs(project: &ProjectDirectory) -> Result<Value, String> {
    let list = pr_open::list_open_in(project)?;
    Ok(json!({ "prs": list.iter().map(|pr| json!({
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
