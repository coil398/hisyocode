//! 所有しているプロバイダプロセス向けの RPC。
//!
//! 既存の `send` / `permit.decide` / `threads.*` は観察型のセッション向け。
//! こちらは `Supervisor` が起動した子プロセスを操作する。

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{ErrorKind, Write};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};

use hisyocode_core::agent::location::{self, list_location_choices, HostOs, Location};
use hisyocode_core::agent::{
    AgentError, ApprovalDecision, EventWindow, PromptPart, ProviderId, SessionStatus, StartParams, Supervisor, ThreadId,
    UsageState,
};
use hisyocode_core::session::PermissionMode;
use hisyocode_core::{dlog, text::file_view, project::project_files, git::project_git, project::project_ports, session::session_hooks, session::session_prompts, subagents::agy, remote::transfer};
use hisyocode_core::terminal::ProjectDirectory;

use crate::{fail, json_ok, RpcResponse};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStartBody {
    #[serde(default)]
    pub project: Option<hisyocode_core::agent::ProjectLaunch>,
    #[serde(alias = "codexProfile")]
    pub account_profile: Option<String>,
    pub provider: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub additional_folders: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "supervised")]
    pub permission_mode: PermissionMode,
    #[serde(default)]
    pub initial_prompt: Option<String>,
    #[serde(default)]
    pub resume_native_id: Option<String>,
    #[serde(default)]
    pub fork_from_native_id: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    pub service_tier: Option<hisyocode_core::agent::CodexSpeed>,
    #[serde(default)]
    pub location: Location,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentResumeBody {
    #[serde(alias = "codexProfile")]
    pub account_profile: Option<String>,
    pub provider: String,
    pub resume_native_id: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "supervised")]
    pub permission_mode: PermissionMode,
    #[serde(default)]
    pub initial_prompt: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    pub service_tier: Option<hisyocode_core::agent::CodexSpeed>,
    #[serde(default)]
    pub location: Location,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentThreadBody {
    pub thread_id: String,
}

#[derive(Serialize, Deserialize)]
pub struct SessionHooks {
    pub home: PathBuf,
    pub hooks: Vec<session_hooks::ConfiguredHook>,
}

pub type WorkerResult = Result<Option<Arc<agy::WorkerState>>, agy::WorkerLogLinkError>;

#[derive(Default)]
pub(crate) struct PanelReaders {
    filesystems: session_hooks::Filesystems,
    hooks: session_hooks::Reader,
    prompts: session_prompts::Reader,
    worker: Option<(Location, String, agy::Reader)>,
}

impl PanelReaders {
    pub(crate) fn dispatch(
        &mut self, supervisor: Option<&Supervisor>, id: String, method: &str, body: serde_json::Value,
    ) -> RpcResponse {
        let Ok(req) = serde_json::from_value::<AgentThreadBody>(body) else {
            return fail(id, "invalid request");
        };
        let _span = hisyocode_core::dlog::slow("agent.panel");
        let result = self.read(supervisor, method, &req.thread_id);
        hisyocode_core::dlog::kv("agent.panel", &[
            ("method", method), ("thread", &req.thread_id),
            ("result", if result.is_ok() { "ok" } else { "error" }),
        ]);
        match result {
            Ok(body) => json_ok(id, body),
            Err(error) => fail(id, error),
        }
    }

    fn read(
        &mut self, supervisor: Option<&Supervisor>, method: &str, thread: &str,
    ) -> Result<serde_json::Value, String> {
        let (provider, params, native_id) = supervisor
            .and_then(|sup| sup.start_meta(&ThreadId(thread.into())))
            .ok_or("スレッドが見つかりません")?;
        if method == "agent.projectPorts" {
            let project = ProjectDirectory::new(&params.cwd, params.location)?;
            return encode(project_listeners(&project)?.into_keys().collect::<Vec<_>>());
        }
        let home = hisyocode_core::sys::home_dir();
        match method {
            "agent.sessionMcp" => {
                let provider = hisyocode_core::mcp_selection::Provider::for_id(provider.as_str())
                    .ok_or("このセッションの MCP は読めません")?;
                encode(hisyocode_core::mcp_selection::session_servers(
                    &home, &params.location, Some(&params.cwd), provider, params.account_profile.as_deref())?)
            }
            "agent.sessionHooks" | "agent.sessionPrompts" => {
                let fs = self.filesystems.resolve(home.clone(), &params.location).ok_or("設定を読めません")?;
                if method == "agent.sessionHooks" {
                    let provider = session_hooks::Provider::for_id(provider.as_str()).ok_or("プロバイダーを確認")?;
                    let cwd = Some(params.cwd.as_path());
                    let hooks = self.hooks.read(&[provider], &fs, &params.location, cwd);
                    encode(SessionHooks {
                        home: fs.home().to_path_buf(),
                        hooks: session_hooks::describe_hooks(hooks, &fs, &params.location, cwd),
                    })
                } else {
                    let provider = session_prompts::Provider::for_id(provider.as_str()).ok_or("プロバイダーを確認")?;
                    let query = session_prompts::Query {
                        provider, location: params.location, cwd: Some(params.cwd),
                        thread: thread.into(), native_id,
                    };
                    encode(self.prompts.read(&home, &query, &fs))
                }
            }
            "agent.agyWorker" if matches!(provider.as_str(), "agy" | "antigravity") => {
                let Some(conversation) = agy::conversation_id(&home, thread, native_id) else {
                    return encode(WorkerResult::Ok(None));
                };
                if self.worker.as_ref().is_none_or(|(location, id, _)| {
                    location != &params.location || id != &conversation
                }) {
                    let reader = agy::Reader::open(&home, &params.location, &conversation)?;
                    self.worker = Some((params.location, conversation, reader));
                }
                let (_, _, reader) = self.worker.as_mut().expect("opened worker reader");
                match reader.read_worker() {
                    Ok(worker) => encode(WorkerResult::Ok(worker)),
                    Err(error) => match error.get_ref().and_then(|inner| inner.downcast_ref::<agy::WorkerLogLinkError>()) {
                        Some(link) => encode(WorkerResult::Err(*link)),
                        None => Err(error.to_string()),
                    },
                }
            }
            _ => Err("プロバイダーを確認".into()),
        }
    }
}

fn encode(value: impl Serialize) -> Result<serde_json::Value, String> {
    serde_json::to_value(value).map_err(|error| error.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDirectory {
    pub cwd: PathBuf,
    pub location: Location,
}

impl RemoteDirectory {
    pub(crate) fn resolve(self) -> Result<ProjectDirectory, String> {
        let project = ProjectDirectory::new(&self.cwd, self.location)?;
        if HostOs::current() == HostOs::Windows {
            location::validate_location(&project.location, HostOs::Windows).map_err(|error| error.to_string())?;
        }
        if !project_files::filesystem_root(&project)?.is_absolute() {
            return Err("フォルダのパスを確認".into());
        }
        Ok(project)
    }
}

pub(crate) fn linked_git(supervisor: Option<&Supervisor>, request: crate::RpcRequest) -> RpcResponse {
    linked_git_in(supervisor, request, &hisyocode_core::sys::home_dir())
}

fn linked_git_in(supervisor: Option<&Supervisor>, request: crate::RpcRequest, home: &Path) -> RpcResponse {
    #[derive(Deserialize)]
    struct GitRequest {
        project: RemoteDirectory,
        #[serde(flatten)]
        operation: GitOperation,
    }

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "camelCase")]
    enum GitOperation {
        Refresh { diff: bool, patches: Vec<project_git::PatchRequest> },
        Patch { path: PathBuf },
        Switch { name: String, create: bool },
        CaptureChanges,
        ChangesSummary,
        SameWorkingTree { other: RemoteDirectory },
        ApplyChanges {
            changes: transfer::WorkingTreeChanges,
            #[serde(rename = "resolveSubdir")]
            resolve_subdir: Option<String>,
        },
        CreateWorktree { title: String, branch: Option<String>, base: Option<String> },
        CleanupWorktree { path: PathBuf, #[serde(rename = "deleteBranch")] delete_branch: Option<String> },
    }

    let _span = dlog::slow("agent.projectGit");
    let result = (|| {
        let req: GitRequest = serde_json::from_value(request.body).map_err(|_| "invalid request")?;
        let project = req.project.resolve()?;
        let relative = |path: &Path| {
            if path.as_os_str().is_empty() || !path.components().all(|part| matches!(part, Component::Normal(_))) {
                return Err("ファイルのパスを確認".to_owned());
            }
            Ok(())
        };
        match req.operation {
            GitOperation::Refresh { diff, patches } => {
                for patch in &patches {
                    relative(&patch.path)?;
                }
                let refresh = project_git::refresh(&project, diff, &patches)?;
                dlog::kv("agent.projectGit", &[
                    ("op", "refresh"),
                    ("patches", &patches.len().to_string()),
                    ("changed", &refresh.as_ref().map_or_else(|| "none".into(), |r| r.branches.changed.to_string())),
                ]);
                encode(refresh)
            }
            GitOperation::Patch { path } => {
                relative(&path)?;
                let branches = project_git::branches(&project)?.ok_or("Git リポジトリがない")?;
                let repo = ProjectDirectory::new(&branches.root, project.location)?;
                let patch = project_git::untracked_patch(&repo, &path);
                dlog::kv("agent.projectGit", &[("op", "patch"), ("ok", &patch.result.is_ok().to_string())]);
                encode(patch)
            }
            GitOperation::CaptureChanges => encode(transfer::capture_working_tree_changes(&project)?),
            GitOperation::ApplyChanges { changes, resolve_subdir } => {
                encode(transfer::apply_changes_with_subdir(&project, &changes, resolve_subdir.as_deref())?)
            }
            GitOperation::ChangesSummary => encode(transfer::summarize_working_tree_changes(&project)?),
            GitOperation::SameWorkingTree { other } => {
                encode(transfer::same_working_tree(&project, &other.resolve()?)?)
            }
            GitOperation::CreateWorktree { title, branch, base } => {
                let tree = transfer::create_worktree(home, &project, &title, branch, base.as_deref())?;
                encode(tree)
            }
            GitOperation::CleanupWorktree { path, delete_branch } => {
                let supervisor = supervisor.ok_or("スレッドに接続できません")?;
                transfer::cleanup_worktree(home, Some(supervisor), &project, &path, delete_branch.as_deref())?;
                encode(())
            }
            GitOperation::Switch { name, create } => {
                let supervisor = supervisor.ok_or("スレッドに接続できません")?;
                let branches = project_git::branches(&project)?.ok_or("Git リポジトリがない")?;
                if supervisor.list().iter().any(|thread| {
                    matches!(thread.status, SessionStatus::Running | SessionStatus::WaitingApproval)
                        && supervisor.start_meta(&thread.thread_id).and_then(|(_, params, _)| {
                            ProjectDirectory::new(&params.cwd, params.location).ok()
                        }).is_some_and(|dir| dir.location == project.location && dir.cwd.starts_with(&branches.root))
                }) {
                    return Err("この作業場所でスレッドが実行中".into());
                }
                project_git::switch(&project, &name, create)?;
                encode(())
            }
        }
    })();
    match result {
        Ok(body) => json_ok(request.id, body),
        Err(error) => {
            dlog::err("agent.projectGit", &error);
            fail(request.id, error)
        }
    }
}

pub(crate) fn project_listeners(project: &ProjectDirectory) -> Result<BTreeMap<u16, IpAddr>, String> {
    #[cfg(windows)]
    let pids = project_ports::action_pids(&project.cwd);
    #[cfg(not(windows))]
    let pids = [];
    project_ports::listeners(project, &pids)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct FolderRow {
    pub name: String,
    pub path: String,
    pub git: bool,
}

#[derive(Serialize, Deserialize)]
pub struct FolderListing {
    pub path: String,
    pub breadcrumbs: Vec<(String, String)>,
    pub rows: Vec<FolderRow>,
}

#[derive(Deserialize)]
struct FoldersBody {
    location: Location,
    path: Option<String>,
}

fn location_home(location: &Location) -> Result<PathBuf, String> {
    match location {
        Location::Native => Ok(hisyocode_core::sys::home_dir()),
        Location::Wsl { distro } => hisyocode_core::agent::location::wsl_home(distro)
            .map(PathBuf::from)
            .map_err(|error| error.to_string()),
    }
}

fn list_folders(req: FoldersBody) -> Result<Option<FolderListing>, String> {
    location::validate_location(&req.location, HostOs::current()).map_err(|error| error.to_string())?;
    let cwd = match req.path {
        Some(path) => PathBuf::from(path),
        None => location_home(&req.location)?,
    };
    let (cwd, host) = match &req.location {
        Location::Native => (cwd.clone(), cwd),
        Location::Wsl { distro } => {
            let path = location::location_cwd(&cwd.to_string_lossy(), &req.location, HostOs::Windows)
                .map_err(|error| error.to_string())?;
            let host = location::windows_view(&path, distro).map_err(|error| error.to_string())?;
            (PathBuf::from(path), PathBuf::from(host))
        }
    };
    if !host.is_absolute() {
        return Ok(None);
    }
    let entries = match fs::read_dir(host) {
        Ok(entries) => entries,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let path = display_path(&cwd);
    let mut rows = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        let entry_path = entry.path();
        if kind.is_dir() || (kind.is_symlink() && entry_path.is_dir()) {
            rows.push(FolderRow {
                path: display_path(&cwd.join(&name)),
                name,
                git: entry_path.join(".git").exists(),
            });
        }
    }
    rows.sort_by_cached_key(|row| (row.name.to_lowercase(), row.name.clone()));
    let mut breadcrumbs: Vec<_> = cwd.ancestors().map(|part| {
        let path = display_path(part);
        let name = part.file_name().and_then(|name| name.to_str()).unwrap_or(&path).to_owned();
        (name, path)
    }).collect();
    breadcrumbs.reverse();
    if let Some((_, parent)) = breadcrumbs.iter().rev().nth(1) {
        rows.insert(0, FolderRow { name: "..".into(), path: parent.clone(), git: false });
    }
    Ok(Some(FolderListing { path, rows, breadcrumbs }))
}

fn display_path(path: &Path) -> String {
    #[cfg(windows)]
    return hisyocode_core::git::checkpoint::strip_verbatim(path.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/");
    #[cfg(not(windows))]
    path.to_string_lossy().into_owned()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectFilesBody {
    thread_id: String,
    directories: Vec<PathBuf>,
    search: bool,
    #[serde(default)]
    show_hidden: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ProjectFileEntry {
    pub path: String,
    pub directory: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ProjectFileIndex {
    pub files: Vec<String>,
    pub capped: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ProjectFileListing {
    pub root: String,
    pub listings: Vec<Result<Vec<ProjectFileEntry>, String>>,
    pub index: Option<ProjectFileIndex>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectFileBody {
    thread_id: String,
    path: String,
}

#[derive(Serialize, Deserialize)]
pub struct ProjectFile {
    pub path: PathBuf,
    pub text: String,
    pub html: bool,
}

fn thread_project(supervisor: &Supervisor, thread: String) -> Result<ProjectDirectory, String> {
    let (_, params, _) = supervisor.start_meta(&ThreadId(thread)).ok_or("スレッドが見つかりません")?;
    ProjectDirectory::new(&params.cwd, params.location)
}

fn project_target(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let target = path.canonicalize().map_err(|_| "パスが見つかりません")?;
    if !target.starts_with(root) {
        return Err("作業フォルダの外は開けません".into());
    }
    Ok(target)
}

fn list_project_files(supervisor: &Supervisor, req: ProjectFilesBody) -> Result<ProjectFileListing, String> {
    let project = thread_project(supervisor, req.thread_id)?;
    let root = project_root(&project)?;
    let listings = req.directories.into_iter().map(|directory| {
        if directory.has_root() || directory.components().any(|part| matches!(part, std::path::Component::Prefix(_))) {
            return Err("相対パスを指定".into());
        }
        let target = project_target(&root, &root.join(&directory))?;
        let rows = project_files::list(&target, Path::new(""), req.show_hidden).map_err(|_| "フォルダが読めません")?;
        Ok(rows.into_iter().filter_map(|entry| {
            let path = directory.join(entry.path);
            Some(ProjectFileEntry {
                path: display_path(Path::new(path.to_str()?)),
                directory: entry.directory,
            })
        }).collect())
    }).collect();
    let index = req.search.then(|| {
        let index = project_files::index(&root, req.show_hidden);
        ProjectFileIndex {
            files: index.files.iter().filter(|path| path.to_str().is_some()).map(|path| display_path(path)).collect(),
            capped: index.capped,
        }
    });
    Ok(ProjectFileListing { root: display_path(&project.cwd), listings, index })
}

fn project_root(project: &ProjectDirectory) -> Result<PathBuf, String> {
    project_files::filesystem_root(project)?.canonicalize().map_err(|_| "作業フォルダが見つかりません".into())
}

fn read_project_file(supervisor: &Supervisor, req: ProjectFileBody) -> Result<ProjectFile, String> {
    let project = thread_project(supervisor, req.thread_id)?;
    let root = project_root(&project)?;
    let path = if let Some(relative) = req.path.strip_prefix("~/") {
        location_home(&project.location)?.join(relative)
    } else {
        PathBuf::from(req.path)
    };
    let logical = ProjectDirectory::new(&project.cwd.join(path), project.location.clone())?;
    let host = project_files::filesystem_root(&logical)?;
    let target = project_target(&root, &host)?;
    let file = file_view::load(&target)?;
    match file.kind {
        kind if kind.editable() => Ok(ProjectFile {
            path: PathBuf::from(display_path(&project.cwd.join(target.strip_prefix(&root).expect("project target")))),
            text: file.text,
            html: file.kind == file_view::Kind::Html,
        }),
        _ => Err("テキストとして開けません".into()),
    }
}

fn project_read(
    supervisor: &Supervisor, id: String, method: &str, body: serde_json::Value,
) -> RpcResponse {
    let _span = dlog::slow("agent.projectRead");
    let result = match method {
        "agent.folders" => serde_json::from_value(body).map_err(|_| "invalid request".to_owned())
            .and_then(list_folders).and_then(|listing| {
                let rows = listing.as_ref().map_or(0, |listing| listing.rows.len());
                Ok((encode(listing)?, rows))
            }),
        "agent.projectFiles" => serde_json::from_value(body).map_err(|_| "invalid request".to_owned())
            .and_then(|req| list_project_files(supervisor, req)).and_then(|listing| {
                let rows = listing.listings.iter().filter_map(|rows| rows.as_ref().ok()).map(Vec::len).sum::<usize>()
                    + listing.index.as_ref().map_or(0, |index| index.files.len());
                Ok((encode(listing)?, rows))
            }),
        _ => serde_json::from_value(body).map_err(|_| "invalid request".to_owned())
            .and_then(|req| read_project_file(supervisor, req)).and_then(|file| {
                let bytes = file.text.len();
                Ok((encode(file)?, bytes))
            }),
    };
    match result {
        Ok((body, count)) => {
            dlog::kv("agent.projectRead", &[("method", method), ("count", &count.to_string())]);
            json_ok(id, body)
        }
        Err(error) => {
            dlog::kv("agent.projectRead", &[("method", method), ("error", &error)]);
            fail(id, error)
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSendBody {
    pub thread_id: String,
    pub text: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApproveBody {
    pub thread_id: String,
    pub approval_id: String,
    pub decision: ApprovalDecision,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentPromptBody {
    pub(crate) thread_id: String,
    pub(crate) parts: Vec<AgentPromptPart>,
    #[serde(default)]
    pub(crate) options: hisyocode_core::agent::TurnOptions,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum AgentPromptPart {
    Text {
        text: String,
    },
    Image {
        name: String,
        #[serde(rename = "dataBase64")]
        data_base64: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentAnswerInputBody {
    thread_id: String,
    approval_id: String,
    answers: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentSetGoalBody {
    thread_id: String,
    objective: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentRevertBody {
    thread_id: String,
    before_turn_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentSetNameBody {
    thread_id: String,
    name: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentEventCursor {
    pub thread_id: ThreadId,
    pub since_seq: u64,
}

#[derive(Debug, Deserialize)]
struct AgentEventsBatchBody {
    threads: Vec<AgentEventCursor>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentEventsResult {
    Window(EventWindow),
    Error(String),
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ThreadStarted {
    thread_id: ThreadId,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LocationsBody {
    host: HostLabel,
    computer_name: String,
    locations: Vec<Location>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum HostLabel {
    Unix,
    Windows,
}

fn supervised() -> PermissionMode {
    PermissionMode::Supervised
}

#[derive(Deserialize)]
struct AgentModelsBody {
    after: Option<u64>,
    #[serde(default)]
    refresh: bool,
}

trait ModelDiscovery {
    fn request(&self, refresh: bool);
    fn snapshot(&self, after: Option<u64>) -> Option<hisyocode_core::providers::model_catalog::ModelCatalog>;
}

struct CatalogDiscovery;

impl ModelDiscovery for CatalogDiscovery {
    fn request(&self, refresh: bool) {
        hisyocode_core::providers::model_catalog::request_refresh(refresh);
    }

    fn snapshot(&self, after: Option<u64>) -> Option<hisyocode_core::providers::model_catalog::ModelCatalog> {
        hisyocode_core::providers::model_catalog::snapshot(after)
    }
}

fn models(id: String, body: serde_json::Value, discovery: &impl ModelDiscovery) -> RpcResponse {
    let params: AgentModelsBody = match serde_json::from_value(body) {
        Ok(params) => params,
        Err(_) => return fail(id, "invalid agent.models body"),
    };
    discovery.request(params.refresh);
    json_ok(id, discovery.snapshot(params.after))
}

pub fn dispatch(
    supervisor: Option<&Supervisor>,
    id: String,
    method: &str,
    body: serde_json::Value,
) -> RpcResponse {
    let Some(supervisor) = supervisor else {
        return fail(id, "no agent");
    };
    match method {
        "agent.providers" => json_ok(id, supervisor.providers()),
        "agent.models" => models(id, body, &CatalogDiscovery),
        "agent.locations" => locations(id),
        "agent.folders" | "agent.projectFiles" | "agent.projectFile" => project_read(supervisor, id, method, body),
        "agent.start" => start(supervisor, id, body, false),
        "agent.startRemoteChild" => start(supervisor, id, body, true),
        "agent.resumeThread" => resume_thread(supervisor, id, body),
        "agent.delegate" => delegate(supervisor, id, body),
        "agent.resume" => resume(supervisor, id, body),
        "agent.send" => send(supervisor, id, body),
        "agent.sendPrompt" => send_prompt(supervisor, id, body),
        "agent.setPermissionMode" => set_permission_mode(supervisor, id, body),
        "agent.answerInput" => answer_input(supervisor, id, body),
        "agent.setGoal" => set_goal(supervisor, id, body),
        "agent.pauseGoal" => thread_op(supervisor, id, body, Supervisor::pause_goal),
        "agent.resumeGoal" => thread_op(supervisor, id, body, Supervisor::resume_goal),
        "agent.clearGoal" => thread_op(supervisor, id, body, Supervisor::clear_goal),
        "agent.compactAfterCacheExpiry" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct CacheCompactBody {
                thread_id: String,
                idle_cutoff_ms: u64,
            }
            let Ok(incoming) = serde_json::from_value::<CacheCompactBody>(body) else {
                return fail(id, "invalid request");
            };
            match supervisor.compact_after_cache_expiry(&ThreadId(incoming.thread_id), incoming.idle_cutoff_ms) {
                Ok(cursor) => json_ok(id, serde_json::json!({ "cursor": cursor })),
                Err(err) => fail(id, agent_error(&err)),
            }
        }
        "agent.compact" => thread_op(supervisor, id, body, |sup, tid| sup.compact(tid)),
        "agent.revert" => revert(supervisor, id, body),
        "agent.setName" => set_name(supervisor, id, body),
        "agent.clear" => thread_op(supervisor, id, body, |sup, tid| sup.clear(tid)),
        "agent.approve" => approve(supervisor, id, body),
        "agent.stop" => thread_op(supervisor, id, body, |sup, tid| sup.stop(tid)),
        "agent.interrupt" => thread_op(supervisor, id, body, |sup, tid| sup.interrupt(tid)),
        "agent.list" => json_ok(id, supervisor.list()),
        "agent.usage" => usage(supervisor, id),
        "agent.firstReply" => first_reply(id, body, &hisyocode_core::sys::home_dir(), supervisor),
        "agent.eventsBatch" => events_batch(supervisor, id, body),
        _ => fail(id, "unknown method"),
    }
}

const MAX_REMOTE_IMAGE: usize = 10 * 1024 * 1024;

fn decode_image(name: &str, data: &str) -> Result<(String, Vec<u8>), &'static str> {
    let ext = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|ext| matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"))
        .ok_or("画像形式を確認")?;
    if data.len() > MAX_REMOTE_IMAGE.div_ceil(3) * 4 {
        return Err("画像は 10MB まで");
    }
    let bytes = STANDARD.decode(data).map_err(|_| "画像データを読めません")?;
    if bytes.len() > MAX_REMOTE_IMAGE {
        return Err("画像は 10MB まで");
    }
    Ok((ext, bytes))
}

fn send_prompt(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let steer = body.get("steer").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let resume_child = body.get("resumeChild").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let Ok(incoming) = serde_json::from_value::<AgentPromptBody>(body) else {
        return fail(id, "invalid request");
    };
    match deliver_prompt_with_resume(supervisor, incoming, steer, resume_child) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(error) => fail(id, error),
    }
}

pub(crate) fn deliver_prompt(supervisor: &Supervisor, incoming: AgentPromptBody, steer: bool) -> Result<(), String> {
    deliver_prompt_with_resume(supervisor, incoming, steer, false)
}

fn deliver_prompt_with_resume(
    supervisor: &Supervisor,
    incoming: AgentPromptBody,
    steer: bool,
    resume_child: bool,
) -> Result<(), String> {
    let thread_id = ThreadId(incoming.thread_id);
    if resume_child && !steer && supervisor.status_current(&thread_id).map_err(|error| agent_error(&error))?.is_none() {
        let home = hisyocode_core::sys::home_dir();
        if hisyocode_core::events::log_path(&home, &thread_id.0)
            .is_ok_and(|path| path.with_extension("delegated").is_file())
        {
            restore_thread(supervisor, &home, thread_id.clone(), &incoming.options)?;
        }
    }
    let dir = hisyocode_core::sys::home_dir()
        .join(".hisyocode")
        .join("remote-images")
        .join(&thread_id.0);
    let mut parts = Vec::with_capacity(incoming.parts.len());
    let mut images = Vec::new();
    for part in incoming.parts {
        match part {
            AgentPromptPart::Text { text } => parts.push(PromptPart::Text(text)),
            AgentPromptPart::Image { name, data_base64 } => {
                let (ext, bytes) = decode_image(&name, &data_base64)?;
                let path = dir.join(format!("{}.{}", uuid::Uuid::new_v4(), ext));
                images.push((path.clone(), bytes));
                parts.push(PromptPart::LocalImage { path });
            }
        }
    }
    let mut created = Vec::new();
    if !images.is_empty() {
        // 保存先には Supervisor が発行したスレッド ID だけを使う。
        if supervisor.start_meta_current(&thread_id).map_err(|error| agent_error(&error))?.is_none() {
            return Err(agent_error(&AgentError::NotFound { what: thread_id.0 }));
        }
        if std::fs::create_dir_all(&dir).is_err() {
            return Err("画像を保存できません".into());
        }
        let saved = images.iter().try_for_each(|(path, bytes)| {
            let mut file = std::fs::File::create_new(path)?;
            created.push(path);
            file.write_all(bytes)
        });
        if saved.is_err() {
            for path in created {
                let _ = std::fs::remove_file(path);
            }
            return Err("画像を保存できません".into());
        }
    }
    let result = if steer {
        supervisor.steer_prompt(&thread_id, &parts)
    } else if resume_child {
        supervisor.send_prompt_resuming_delegated(&thread_id, &parts, &incoming.options)
    } else {
        supervisor.send_prompt_with_options(&thread_id, &parts, &incoming.options)
    };
    if matches!(&result, Err(error) if !matches!(error, AgentError::SupervisorOutcomeUnknown { .. })) {
        for path in created {
            let _ = std::fs::remove_file(path);
        }
    }
    result.map_err(|error| agent_error(&error))
}

fn answer_input(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(req) = serde_json::from_value::<AgentAnswerInputBody>(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.answer_input(&ThreadId(req.thread_id), &req.approval_id, &req.answers) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn set_goal(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(req) = serde_json::from_value::<AgentSetGoalBody>(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.set_goal(&ThreadId(req.thread_id), &req.objective) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn revert(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(req) = serde_json::from_value::<AgentRevertBody>(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.revert(&ThreadId(req.thread_id), &req.before_turn_id) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn set_name(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(req) = serde_json::from_value::<AgentSetNameBody>(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.set_name(&ThreadId(req.thread_id), &req.name) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn set_permission_mode(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Request {
        thread_id: String,
        mode: hisyocode_core::session::PermissionMode,
    }
    let Ok(req) = serde_json::from_value::<Request>(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.set_permission_mode(&ThreadId(req.thread_id), &req.mode) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentDelegateBody {
    parent_thread_id: String,
    provider: String,
    task: String,
    #[serde(default)] model: Option<String>,
    #[serde(default)] location: Option<Location>,
    #[serde(default)] cwd: Option<PathBuf>,
    #[serde(default)] worktree: bool,
    #[serde(default)] branch: Option<String>,
}

fn delegate(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let Ok(req) = serde_json::from_value::<AgentDelegateBody>(body) else { return fail(id, "invalid request"); };
    let parent = ThreadId(req.parent_thread_id);
    let parent_params = match supervisor.start_meta_current(&parent) {
        Ok(Some((_, params, _))) => params,
        Ok(None) => return fail(id, "親スレッドが見つかりません"),
        Err(error) => return fail(id, agent_error(&error)),
    };
    let cwd = req.cwd.unwrap_or(parent_params.cwd);
    match hisyocode_core::agent::delegate::delegate(supervisor, hisyocode_core::agent::delegate::DelegateRequest {
        parent, provider: ProviderId(req.provider), task: req.task, model: req.model,
        location: req.location.unwrap_or(parent_params.location), cwd,
        worktree: req.worktree.then_some(hisyocode_core::agent::delegate::WorktreeChoice { branch: req.branch }),
    }) {
        Ok(out) => json_ok(id, serde_json::json!({"threadId":out.child,"cwd":out.cwd,"branch":out.branch})),
        Err(err) => fail(id, err),
    }
}

fn locations(id: String) -> RpcResponse {
    let host = HostOs::current();
    json_ok(
        id,
        LocationsBody {
            host: match host {
                HostOs::Unix => HostLabel::Unix,
                HostOs::Windows => HostLabel::Windows,
            },
            computer_name: hisyocode_core::sys::computer_name(),
            locations: list_location_choices(host),
        },
    )
}

fn start(supervisor: &Supervisor, id: String, body: serde_json::Value, remote_child: bool) -> RpcResponse {
    let has_account = body.get("accountProfile").is_some() || body.get("codexProfile").is_some();
    let mut params = match serde_json::from_value::<AgentStartBody>(body) {
        Ok(params) => params,
        Err(_) => return fail(id, "invalid request"),
    };
    if remote_child && (params.resume_native_id.is_some() || params.fork_from_native_id.is_some()) {
        return fail(id, "invalid request");
    }
    if params.provider == "claude" && params.account_profile.is_none()
        && params.resume_native_id.is_none() && params.fork_from_native_id.is_none()
        && !has_account
    {
        params.account_profile = hisyocode_core::providers::account_profiles::last_claude(
            &hisyocode_core::sys::home_dir(), &params.location,
        );
    }
    launch(supervisor, id, params, remote_child)
}

fn resume(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<AgentResumeBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    if incoming.resume_native_id.is_empty() {
        return fail(id, "invalid request");
    }
    launch(
        supervisor,
        id,
        AgentStartBody {
            project: None,
            account_profile: incoming.account_profile,
            provider: incoming.provider,
            cwd: incoming.cwd,
            additional_folders: Vec::new(),
            model: incoming.model,
            permission_mode: incoming.permission_mode,
            initial_prompt: incoming.initial_prompt,
            resume_native_id: Some(incoming.resume_native_id),
            service_tier: incoming.service_tier,
            fork_from_native_id: None,
            effort: incoming.effort,
            location: incoming.location,
        },
        false,
    )
}

fn launch(supervisor: &Supervisor, id: String, body: AgentStartBody, remote_child: bool) -> RpcResponse {
    if body.cwd.as_os_str().is_empty() {
        return fail(id, "invalid request");
    }
    let provider = ProviderId(body.provider);
    let mut params = StartParams {
        project: body.project,
        side_session: false,
        account_profile: body.account_profile,
        cwd: body.cwd,
        additional_folders: body.additional_folders,
        model: body.model,
        permission_mode: body.permission_mode,
        initial_prompt: body.initial_prompt,
        resume_native_id: body.resume_native_id,
        fork_from_native_id: body.fork_from_native_id,
        effort: body.effort,
        service_tier: body.service_tier,
        location: body.location,
    };
    if let Some(native_id) = params.resume_native_id.as_ref().or(params.fork_from_native_id.as_ref()) {
        use hisyocode_core::event_replay;
        let home = hisyocode_core::sys::home_dir();
        if let Some(thread_id) = event_replay::thread_id_for(&home, native_id) {
            if let Some(meta) = event_replay::load_meta(&home, &thread_id).filter(|meta| meta.agent == provider.0) {
                params.account_profile = meta.account_profile;
                if let Ok(saved) = event_replay::replay(&home, &thread_id) {
                    if let Some(location) = saved.location {
                        params.location = location;
                    }
                    if let Some(cwd) = saved.cwd {
                        params.cwd = cwd;
                    }
                }
            }
        }
    }
    let result = if remote_child {
        supervisor.start_remote_child(&provider, params)
    } else {
        supervisor.start(&provider, params)
    };
    match result {
        Ok(thread_id) => json_ok(id, ThreadStarted { thread_id }),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn resume_thread(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ResumeThread {
        thread_id: ThreadId,
    }
    let Ok(ResumeThread { thread_id }) = serde_json::from_value(body) else {
        return fail(id, "invalid request");
    };
    match supervisor.status_current(&thread_id) {
        Ok(Some(status)) if !status.is_exited() => return json_ok(id, ThreadStarted { thread_id }),
        Ok(_) => {}
        Err(error) => return fail(id, agent_error(&error)),
    }
    let home = hisyocode_core::sys::home_dir();
    match restore_thread(supervisor, &home, thread_id, &Default::default()) {
        Ok(thread_id) => json_ok(id, ThreadStarted { thread_id }),
        Err(error) => fail(id, error),
    }
}

fn restore_thread(
    supervisor: &Supervisor, home: &Path, thread_id: ThreadId, options: &hisyocode_core::agent::TurnOptions,
) -> Result<ThreadId, String> {
    let session = hisyocode_core::event_replay::replay(home, &thread_id.0)?;
    let permission = supervisor.start_meta_current(&thread_id).map_err(|error| agent_error(&error))?.map(|(_, params, _)| params.permission_mode)
        .or_else(|| hisyocode_core::threads::MetaStore::load(home).ok().and_then(|store| {
            let native = hisyocode_core::threads::ThreadKey::of(&session);
            let owned = hisyocode_core::threads::ThreadKey::with_id(&session, &thread_id.0);
            store.threads.get(&owned).or_else(|| store.threads.get(&native))?.permission_mode.clone()
        })).unwrap_or(PermissionMode::Supervised);
    supervisor.resume_saved(home, thread_id, &session, permission, options).map_err(|error| error.to_string())
}

fn send(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<AgentSendBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    if incoming.text.is_empty() {
        return fail(id, "empty text");
    }
    let thread_id = ThreadId(incoming.thread_id);
    match supervisor.send(&thread_id, &incoming.text) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn approve(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<AgentApproveBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    let thread_id = ThreadId(incoming.thread_id);
    match supervisor.approve(&thread_id, &incoming.approval_id, incoming.decision) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn thread_op(
    supervisor: &Supervisor,
    id: String,
    body: serde_json::Value,
    op: impl FnOnce(&Supervisor, &ThreadId) -> Result<(), AgentError>,
) -> RpcResponse {
    let incoming = match serde_json::from_value::<AgentThreadBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    let thread_id = ThreadId(incoming.thread_id);
    match op(supervisor, &thread_id) {
        Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
        Err(err) => fail(id, agent_error(&err)),
    }
}

fn first_reply(id: String, body: serde_json::Value, home: &Path, supervisor: &Supervisor) -> RpcResponse {
    let Ok(incoming) = serde_json::from_value::<AgentThreadBody>(body) else {
        return fail(id, "invalid request");
    };
    if !incoming.thread_id.strip_prefix("h-").is_some_and(|id| {
        id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return fail(id, "invalid request");
    }
    let _span = hisyocode_core::dlog::slow("agent.first_reply");
    json_ok(id, hisyocode_core::agent::delegate::saved_first_reply(
        home, &ThreadId(incoming.thread_id), Some(supervisor),
    ))
}

fn events_batch(supervisor: &Supervisor, id: String, body: serde_json::Value) -> RpcResponse {
    let incoming = match serde_json::from_value::<AgentEventsBatchBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    let _span = hisyocode_core::dlog::slow("agent.events_batch");
    let results: HashMap<_, _> = incoming.threads.into_iter().map(|cursor| {
        let result = match supervisor.events_for_replay(&cursor.thread_id, cursor.since_seq) {
            Ok(window) => AgentEventsResult::Window(window),
            Err(err) => AgentEventsResult::Error(agent_error(&err)),
        };
        (cursor.thread_id, result)
    }).collect();
    json_ok(id, results)
}

fn usage(supervisor: &Supervisor, id: String) -> RpcResponse {
    json_ok(id, usage_body(supervisor.usage()))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageRow {
    provider: ProviderId,
    #[serde(default)]
    account: Option<String>,
    state: UsageState,
}

fn usage_body(rows: Vec<(ProviderId, Option<String>, UsageState)>) -> Vec<UsageRow> {
    rows.into_iter()
        .map(|(provider, account, state)| UsageRow { provider, account, state })
        .collect()
}

fn agent_error(err: &AgentError) -> String {
    err.to_string()
}

#[cfg(test)]
mod tests;
