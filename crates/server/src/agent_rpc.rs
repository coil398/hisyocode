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
use hisyocode_core::{dlog, file_view, project_files, project_git, project_ports, session_hooks, session_prompts, subagents::agy, transfer};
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
    return hisyocode_core::checkpoint::strip_verbatim(path.to_path_buf())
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
    fn snapshot(&self, after: Option<u64>) -> Option<hisyocode_core::model_catalog::ModelCatalog>;
}

struct CatalogDiscovery;

impl ModelDiscovery for CatalogDiscovery {
    fn request(&self, refresh: bool) {
        hisyocode_core::model_catalog::request_refresh(refresh);
    }

    fn snapshot(&self, after: Option<u64>) -> Option<hisyocode_core::model_catalog::ModelCatalog> {
        hisyocode_core::model_catalog::snapshot(after)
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
        params.account_profile = hisyocode_core::account_profiles::last_claude(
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
mod tests {
    use super::{agy, session_hooks, session_prompts, FolderListing, Location, ProjectFile, ProjectFileListing, SessionHooks, WorkerResult};
    use crate::backend::MemoryBackend;
    use crate::{Loopback, RpcRequest};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use hisyocode_core::agent::{
        AgentEvent, ApprovalKind, ApprovalRequest, FakeAdapter, FakeRule, FakeScript, RateLimitSnapshot,
        RateWindow, Supervisor,
    };
    use hisyocode_core::transfer;
    use serde_json::{json, Value};
    use std::{fs, path::Path};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn request(id: &str, method: &str, body: Value) -> RpcRequest {
        RpcRequest {
            id: id.into(),
            method: method.into(),
            body,
        }
    }

    #[test]
    fn transfer_git_rpc_summarizes_changes_and_only_deletes_new_branches() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let sub = repo.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let git = |args: &[&str]| {
            let output = hisyocode_core::sys::cmd("git").current_dir(&repo).args(args).output().unwrap();
            assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
            output.stdout
        };
        git(&["init", "-b", "main"]);
        git(&["config", "core.hooksPath", ".git/hooks"]);
        git(&["config", "commit.gpgsign", "false"]);
        fs::write(repo.join("tracked"), "base\n").unwrap();
        fs::write(sub.join("kept"), "subfolder\n").unwrap();
        git(&["add", "tracked", "sub/kept"]);
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-m", "initial"]);
        git(&["branch", "existing"]);
        fs::write(repo.join("tracked"), "changed\n").unwrap();
        fs::File::create(sub.join("large")).unwrap()
            .set_len(hisyocode_core::transfer::MAX_TRANSFER_BYTES as u64 + 1).unwrap();
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
        let call = |mut body: Value| {
            body["project"] = json!({"cwd": sub, "location": Location::Native});
            super::linked_git_in(Some(&supervisor), request("git", "agent.projectGit", body), temp.path())
        };

        let summary = call(json!({"op": "changesSummary"}));
        assert_eq!(summary.error, None);
        let summary = summary.body.unwrap();
        assert_eq!(summary["tracked_count"], 1);
        assert_eq!(summary["untracked_count"], 1);
        assert_eq!(summary["skipped_entries"], json!([]));
        assert_eq!(summary["base_branch"], "main");
        let same_tree = call(json!({"op": "sameWorkingTree", "other": {"cwd": repo, "location": Location::Native}}));
        assert_eq!(same_tree.body, Some(json!(true)));

        let (existing, _, _) = hisyocode_core::agent::delegate::prepare_worktree_in_checked(
            &temp.path().join(".hisyocode"), &Location::Native, &repo, "existing", Some("protected".into()), None,
        ).unwrap();
        let reused = call(json!({"op": "createWorktree", "branch": "protected", "title": "transfer"}));
        assert_eq!(reused.error, None);
        assert_eq!(reused.body.unwrap()["created"], false);
        let attempted = call(json!({"op": "cleanupWorktree", "path": existing, "deleteBranch": null}));
        assert!(attempted.error.unwrap().contains("今回作成した worktree"));
        assert!(existing.is_dir());

        let created = call(json!({"op": "createWorktree", "branch": "started", "title": "transfer"}));
        let started_tree: hisyocode_core::transfer::CreatedWorktree = serde_json::from_value(created.body.unwrap()).unwrap();
        assert_eq!(started_tree.cwd, started_tree.worktree_root.join("sub"));
        let started = super::start(&supervisor, "start".into(), json!({
            "provider": "fake", "cwd": started_tree.cwd, "location": Location::Native
        }), false);
        assert_eq!(started.error, None);
        let cleanup = call(json!({"op": "cleanupWorktree", "path": started_tree.worktree_root}));
        assert!(cleanup.error.unwrap().contains("今回作成した worktree"));
        assert!(started_tree.cwd.is_dir());

        for (branch, branch_created) in [("new", true), ("existing", false)] {
            let created = call(json!({"op": "createWorktree", "branch": branch, "title": "transfer"}));
            assert_eq!(created.error, None);
            let tree: hisyocode_core::transfer::CreatedWorktree = serde_json::from_value(created.body.unwrap()).unwrap();
            assert_eq!(tree.branch_created, branch_created);
            let attempted = call(json!({"op": "cleanupWorktree", "path": tree.worktree_root, "deleteBranch": "main"}));
            assert!(attempted.error.is_some());
            if !branch_created {
                let protected = call(json!({"op": "cleanupWorktree", "path": tree.worktree_root, "deleteBranch": branch}));
                assert!(protected.error.is_some());
                assert!(tree.worktree_root.is_dir());
            }
            let cleanup = call(json!({
                "op": "cleanupWorktree", "path": tree.worktree_root,
                "deleteBranch": branch_created.then_some(branch),
            }));
            assert_eq!(cleanup.error, None);
            assert!(!tree.worktree_root.is_dir());
            assert_eq!(!git(&["branch", "--list", branch]).is_empty(), !branch_created);
        }

        fs::remove_file(sub.join("large")).unwrap();
        let new_subdir = sub.join("new-app");
        fs::create_dir(&new_subdir).unwrap();
        fs::write(new_subdir.join("file"), "transferred").unwrap();
        let call_at = |cwd: &Path, mut body: Value| {
            body["project"] = json!({"cwd": cwd, "location": Location::Native});
            super::linked_git_in(Some(&supervisor), request("git", "agent.projectGit", body), temp.path())
        };
        let changes = call_at(&new_subdir, json!({"op": "captureChanges"}));
        assert_eq!(changes.error, None);
        let created = call_at(&new_subdir, json!({
            "op": "createWorktree", "title": "transfer", "branch": "new-app"
        }));
        assert_eq!(created.error, None);
        let tree: transfer::CreatedWorktree = serde_json::from_value(created.body.unwrap()).unwrap();
        assert_eq!(tree.relative_subdir.as_deref(), Some("sub/new-app"));
        assert_eq!(tree.cwd, tree.worktree_root);
        let applied = call_at(&tree.worktree_root, json!({
            "op": "applyChanges", "changes": changes.body.unwrap(), "resolveSubdir": tree.relative_subdir
        }));
        assert_eq!(applied.error, None);
        let report: transfer::ApplyChangesReport = serde_json::from_value(applied.body.unwrap()).unwrap();
        let cwd = tree.worktree_root.join("sub/new-app");
        assert_eq!(report.resolved_cwd.as_deref(), Some(cwd.as_path()));
        assert_eq!(fs::read(cwd.join("file")).unwrap(), b"transferred");
    }

    fn script() -> FakeScript {
        let mut script = FakeScript::new("native-1");
        script.after_start = vec![AgentEvent::RateLimits {
            snapshot: RateLimitSnapshot {
                windows: vec![RateWindow {
                    label: "5h".into(),
                    used_percent: 40.0,
                    window_minutes: Some(300),
                    resets_at_ms: None,
                }],
                plan: Some("plus".into()),
            },
        }];
        script.rules.push(FakeRule {
            text: "hello".into(),
            events: vec![
                AgentEvent::Approval {
                    request: ApprovalRequest {
                        id: "ap-1".into(),
                        turn_id: "t1".into(),
                        item_id: None,
                        kind: ApprovalKind::Command {
                            command: "ls".into(),
                            cwd: "/tmp/example".into(),
                        },
                        detail: Some("ls".into()), reason: None, diff: None,
                    },
                },
            ],
        });
        script
    }

    fn loopback() -> Loopback<MemoryBackend> {
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
        Loopback::new(MemoryBackend::with_supervisor(supervisor))
    }

    fn remote_panel_thread(provider: &str, cwd: &Path, native: &str) -> (Loopback<MemoryBackend>, String) {
        let mut script = FakeScript::new(native);
        script.provider_id = Some(provider.into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let mut rpc = Loopback::new(MemoryBackend::with_supervisor(supervisor));
        let started = rpc.call(request("start", "agent.start", json!({"provider": provider, "cwd": cwd})));
        assert_eq!(started.error, None);
        let thread = started.body.unwrap()["threadId"].as_str().unwrap().to_owned();
        assert_eq!(wait_native(&mut rpc, &thread)["nativeSessionId"], native);
        (rpc, thread)
    }

    #[test]
    fn threads_pin_saves_managed_native_id_under_host_key() {
        let _isolated = crate::backend::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let native = "managed-native";
        let (mut rpc, thread) = remote_panel_thread("codex", &home, native);
        rpc.backend_mut().phone_home = Some(home);
        let session = crate::backend::fixture_session(native, "Managed", hisyocode_core::session::AgentKind::Codex);
        rpc.backend_mut().insert_session(session);
        let host_key = format!("codex/{thread}");

        let sections = rpc.call(request("list", "threads.list", json!({}))).body.unwrap();
        assert_eq!(sections["sections"]["active"][0]["key"], host_key);
        assert_eq!(sections["sections"]["active"][0]["id"], native);
        let pin = rpc.call(request("pin", "threads.pin", json!({"key": "codex/managed-native"})));
        assert_eq!(pin.error, None);
        assert_eq!(pin.body.unwrap()["undo"]["key"], host_key);
        let stored = rpc.backend().threads();
        assert_eq!(stored.threads.len(), 1);
        assert_eq!(stored.threads[&hisyocode_core::threads::ThreadKey(host_key.clone())].pin, Some(0));

        let sections = rpc.call(request("list", "threads.list", json!({}))).body.unwrap();
        assert_eq!(sections["sections"]["pinned"][0]["key"], host_key);
        assert_eq!(sections["sections"]["pinned"][0]["pin"], 0);
        let agents = rpc.call(request("agents", "agent.list", json!({}))).body.unwrap();
        assert_eq!(agents[0]["sidebar"]["key"], host_key);
        assert_eq!(agents[0]["sidebar"]["pin"], 0);

        let unpin = rpc.call(request("unpin", "threads.unpin", json!({"key": host_key})));
        assert_eq!(unpin.error, None);
        let sections = rpc.call(request("list", "threads.list", json!({}))).body.unwrap();
        assert_eq!(sections["sections"]["pinned"], json!([]));
    }

    #[test]
    fn remote_folders_browse_the_host_tree() {
        let root = std::env::temp_dir().join(format!("hisyocode-folders-{}", uuid::Uuid::new_v4()));
        let project = root.join("project");
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::write(root.join("file.txt"), "not a folder").unwrap();
        let mut rpc = loopback();
        let mut browse = |path: &Path| -> Option<FolderListing> {
            let response = rpc.call(request("folders", "agent.folders", json!({
                "path": path, "location": Location::Native,
            })));
            assert_eq!(response.error, None);
            serde_json::from_value(response.body.unwrap()).unwrap()
        };
        let listing = browse(&root).unwrap();
        let child = &listing.rows[1];
        assert_eq!(child.name, "project");
        assert!(child.git);
        assert_eq!(listing.rows.len(), 2);
        let listing = browse(Path::new(&child.path)).unwrap();
        assert_eq!(listing.rows[0].name, "..");
        assert_eq!(Path::new(&listing.rows[0].path).canonicalize().unwrap(), root.canonicalize().unwrap());
        assert_eq!(listing.breadcrumbs.last().unwrap().1, listing.path);
        assert!(browse(&root.join("file.txt")).is_none());
        assert!(browse(Path::new("relative")).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_project_files_are_scoped_to_the_thread_cwd() {
        let base = std::env::temp_dir().join(format!("hisyocode-files-{}", uuid::Uuid::new_v4()));
        let project = base.join("project");
        let sibling = base.join("project-backup");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        let file = project.join("src/hello.rs");
        let contents = "fn main() {\n    println!(\"こんにちは\");\n}\n";
        fs::write(&file, contents).unwrap();
        fs::write(sibling.join("other.rs"), "outside").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&sibling, project.join("escape")).unwrap();
            std::os::unix::fs::symlink(sibling.join("other.rs"), project.join("other.rs")).unwrap();
        }
        let (mut rpc, thread) = remote_panel_thread("fake", &project, "remote-project-files");
        let listed = rpc.call(request("list", "agent.projectFiles", json!({
            "threadId": thread, "directories": ["", "src", "../project-backup", "escape"], "search": true,
        })));
        assert_eq!(listed.error, None);
        let listed: ProjectFileListing = serde_json::from_value(listed.body.unwrap()).unwrap();
        assert_eq!(Path::new(&listed.root).canonicalize().unwrap(), project.canonicalize().unwrap());
        assert!(listed.listings[0].as_ref().unwrap().iter().any(|row| row.path == "src" && row.directory));
        assert_eq!(listed.listings[1].as_ref().unwrap()[0].path, "src/hello.rs");
        assert!(listed.listings[2..].iter().all(Result::is_err));
        let index = listed.index.unwrap();
        assert!(index.files.iter().any(|path| path == "src/hello.rs"));
        assert!(!index.files.iter().any(|path| path.starts_with("escape/")));

        let mut read = |path: &Path| rpc.call(request("read", "agent.projectFile", json!({
            "threadId": thread, "path": path,
        })));
        for path in [Path::new("src/hello.rs"), &file] {
            let response = read(path);
            assert_eq!(response.error, None);
            let opened: ProjectFile = serde_json::from_value(response.body.unwrap()).unwrap();
            assert_eq!(opened.path.canonicalize().unwrap(), file.canonicalize().unwrap());
            assert_eq!(opened.text, contents);
        }
        for (name, contents) in [("report.csv", "Name,Count\r\nMay,42\r\n"), ("report.tsv", "Name\tCount\nMay\t42\n")] {
            fs::write(project.join(name), contents).unwrap();
            let response = read(Path::new(name));
            assert_eq!(response.error, None);
            let opened: ProjectFile = serde_json::from_value(response.body.unwrap()).unwrap();
            assert_eq!(opened.text, contents);
            assert!(!opened.html);
        }
        for path in [Path::new("../project-backup/other.rs"), &sibling.join("other.rs")] {
            assert_eq!(read(path).error.as_deref(), Some("作業フォルダの外は開けません"));
        }
        #[cfg(unix)]
        for path in ["other.rs", "escape/other.rs"] {
            assert_eq!(read(Path::new(path)).error.as_deref(), Some("作業フォルダの外は開けません"));
        }
        drop(rpc);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn remote_panel_reads_grok_rules() {
        let root = std::env::temp_dir().join(format!("hisyocode-grok-rules-{}", uuid::Uuid::new_v4()));
        let rules = root.join(".grok/rules");
        fs::create_dir_all(&rules).unwrap();
        let path = rules.join("project.md");
        fs::write(&path, "Project rule").unwrap();
        let (mut rpc, thread) = remote_panel_thread("grok", &root, "remote-grok");
        let response = rpc.call(request("prompts", "agent.sessionPrompts", json!({"threadId": thread})));
        assert_eq!(response.error, None);
        let prompts: session_prompts::Prompts = serde_json::from_value(response.body.unwrap()).unwrap();
        assert!(prompts.instructions.iter().any(|file| Path::new(&file.source) == path && &*file.text == "Project rule"));
        assert!(prompts.turns.is_empty());
        drop(rpc);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_panel_reads_project_mcp_configuration() {
        use hisyocode_core::mcp_selection::{SessionServer, Source};

        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join(".mcp.json"),
            r#"{"mcpServers":{"fixture-mcp":{"command":"fixture"}}}"#).unwrap();
        let (mut rpc, thread) = remote_panel_thread("claude", project.path(), "remote-mcp");
        let response = rpc.call(request("mcp", "agent.sessionMcp", json!({"threadId": thread})));
        assert_eq!(response.error, None);
        let rows: Vec<SessionServer> = serde_json::from_value(response.body.unwrap()).unwrap();
        assert!(rows.iter().any(|row| row.server.source == Source::Project && row.server.name == "fixture-mcp"));

        // 名前付きアカウントで動くスレッドは、そのアカウントの設定を返す。
        let _isolated = crate::backend::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let account = home.join(".hisyocode/claude-profiles/work");
        fs::create_dir_all(&account).unwrap();
        fs::write(account.join(".claude.json"), r#"{"mcpServers":{"work-mcp":{"command":"fixture"}}}"#).unwrap();
        hisyocode_core::account_profiles::remember_claude(&home, &Location::Native, Some("work")).unwrap();
        let (mut rpc, thread) = remote_panel_thread("claude", project.path(), "remote-mcp-work");
        let response = rpc.call(request("mcp", "agent.sessionMcp", json!({"threadId": thread})));
        assert_eq!(response.error, None);
        let rows: Vec<SessionServer> = serde_json::from_value(response.body.unwrap()).unwrap();
        assert!(rows.iter().any(|row| row.server.name == "work-mcp"));
    }

    #[test]
    fn remote_panel_reads_project_hooks_and_recorded_prompts() {
        let _home = crate::backend::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let native = uuid::Uuid::new_v4().to_string();
        let cwd = home.join(format!("panel-project-{native}"));
        let transcript_dir = std::env::var_os("CLAUDE_CONFIG_DIR").map(std::path::PathBuf::from)
            .unwrap_or_else(|| home.join(".claude")).join("projects").join(&native);
        fs::create_dir_all(&transcript_dir).unwrap();
        fs::create_dir_all(cwd.join(".claude")).unwrap();
        fs::write(
            cwd.join(".claude/settings.json"),
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"bash ./guard.sh","timeout":3}]}]}}"#,
        ).unwrap();
        fs::write(cwd.join("guard.sh"), "#!/bin/bash\n# Check the project\nexit 0\n").unwrap();
        fs::write(cwd.join("CLAUDE.md"), "Project instructions").unwrap();
        fs::write(
            transcript_dir.join(format!("{native}.jsonl")),
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"typed question"}}"#, "\n",
                r#"{"type":"system","subtype":"hook_response","hook_event":"UserPromptSubmit","exit_code":0,"stdout":"{\"hookSpecificOutput\":{\"additionalContext\":\"recorded context\",\"hookEventName\":\"UserPromptSubmit\"}}"}"#, "\n",
            )
        ).unwrap();
        let (mut rpc, thread) = remote_panel_thread("claude", &cwd, &native);

        let response = rpc.call(request("hooks", "agent.sessionHooks", json!({"threadId": thread})));
        assert_eq!(response.error, None);
        let configuration: SessionHooks = serde_json::from_value(response.body.unwrap()).unwrap();
        let entry = configuration.hooks.iter().find(|entry| entry.hook.scope == session_hooks::Scope::Project).unwrap();
        assert_eq!(entry.hook.source, cwd.join(".claude/settings.json"));
        assert_eq!(entry.hook.matcher.as_deref(), Some("Bash"));
        assert_eq!(entry.hook.timeout, Some(3.into()));
        assert_eq!(entry.description.as_deref(), Some("Check the project"));

        let response = rpc.call(request("prompts", "agent.sessionPrompts", json!({"threadId": thread})));
        assert_eq!(response.error, None);
        let prompts: session_prompts::Prompts = serde_json::from_value(response.body.unwrap()).unwrap();
        assert!(prompts.instructions.iter().any(|file| &*file.text == "Project instructions"));
        assert!(prompts.turns.iter().flat_map(|turn| &turn.context).any(|prompt| {
            matches!(prompt, session_prompts::InjectedPrompt::Hook(context)
                if context.event == "UserPromptSubmit" && context.text == "recorded context")
        }));
        assert!(rpc.call(request("missing", "agent.sessionHooks", json!({"threadId": native}))).error.is_some());
        fs::remove_dir_all(transcript_dir).unwrap();
    }

    #[test]
    fn remote_panel_worker_matches_the_local_reader() {
        let _home = crate::backend::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let native = uuid::Uuid::new_v4().to_string();
        let logs = home.join(".gemini/antigravity-cli/brain").join(&native).join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("transcript.jsonl"),
            concat!(
                r#"{"step_index":0,"type":"PLANNER_RESPONSE","created_at":"2026-11-29T10:00:02Z","model":"gemini-pro-orchestrator-neon","tool_calls":[{"name":"exit_plan_mode","args":{"plan":"\"Run the tests\""}}]}"#, "\n",
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-11-29T10:00:10Z","model":"gemini-flash-worker-agy","input_tokens":20,"cache_read_tokens":30,"output_tokens":5,"tool_calls":[{"name":"update_steps","args":{"steps":"[{\"status\":\"done\",\"title\":\"Run the tests\"}]"}}]}"#, "\n",
            )
        ).unwrap();
        let (mut rpc, thread) = remote_panel_thread("agy", &home, &native);
        let response = rpc.call(request("worker", "agent.agyWorker", json!({"threadId": thread})));
        assert_eq!(response.error, None);
        let worker = serde_json::from_value::<WorkerResult>(response.body.unwrap()).unwrap().unwrap().unwrap();
        let local = agy::Reader::open(&home, &Location::Native, &native).unwrap().read_worker().unwrap().unwrap();
        assert_eq!(worker, local);
        assert_eq!(worker.current_role, Some(agy::WorkerRole::Worker));
        assert_eq!(worker.checklist[0].status, agy::StepStatus::Done);
        let tokens = worker.models.iter().find(|model| model.role == agy::WorkerRole::Worker).unwrap();
        assert_eq!((tokens.steps, tokens.input_tokens, tokens.cache_read_tokens, tokens.output_tokens), (1, 20, 30, 5));
    }

    fn start_body() -> Value {
        json!({
            "provider": "fake",
            "cwd": "/tmp/example",
            "location": { "type": "native" }
        })
    }

    fn wait_native(loopback: &mut Loopback<MemoryBackend>, thread_id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let listed = loopback.call(request("l", "agent.list", json!({})));
            assert_eq!(listed.error, None, "{listed:?}");
            let rows = listed.body.as_ref().and_then(|b| b.as_array()).cloned().unwrap_or_default();
            if let Some(row) = rows.iter().find(|row| row["threadId"] == thread_id) {
                if row["nativeSessionId"].as_str().is_some() {
                    return row.clone();
                }
            }
            if Instant::now() >= deadline {
                panic!("native session id missing: {rows:?}");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn memory_backend_without_supervisor_is_no_agent() {
        let mut loopback = Loopback::new(MemoryBackend::new());
        let response = loopback.call(request("p", "agent.providers", json!({})));
        assert_eq!(response.error.as_deref(), Some("no agent"));
    }

    #[test]
    fn agent_models_returns_host_and_wsl_catalog_with_revision() {
        use super::Location;
        use hisyocode_core::model_catalog::{Model, ModelCatalog, ModelList, ModelState};

        struct Fixture(ModelCatalog);
        impl super::ModelDiscovery for Fixture {
            fn request(&self, _: bool) {}
            fn snapshot(&self, after: Option<u64>) -> Option<ModelCatalog> {
                (after != Some(self.0.revision)).then(|| self.0.clone())
            }
        }
        let model = Model { id: "opus".into(), name: "Claude Opus".into(), is_default: true, resolved_id: None, efforts: vec![], default_effort: None, ..Model::default() };
        let native = ModelList {
            provider: "Claude".into(), location: Location::Native, state: ModelState::Ready,
            failure: None,
            fetched_at_ms: Some(123), models: vec![model],
        };
        let wsl = ModelList {
            location: Location::Wsl { distro: "Ubuntu".into() }, state: ModelState::Loading,
            failure: None,
            fetched_at_ms: None, models: vec![], ..native.clone()
        };
        let fixture = Fixture(ModelCatalog { revision: 7, refreshing: true, entries: vec![native, wsl] });
        let response = super::models("m".into(), json!({}), &fixture);
        let body = response.body.unwrap();
        assert_eq!(body["revision"], 7);
        assert_eq!(body["entries"][0]["models"][0]["id"], "opus");
        assert_eq!(body["entries"][1]["location"], json!({"type":"wsl","distro":"Ubuntu"}));
        assert_eq!(body["entries"][1]["models"], json!([]));
        assert_eq!(super::models("same".into(), json!({"after":7}), &fixture).body, Some(Value::Null));

        let invalid = loopback().call(request("invalid", "agent.models", json!({"after":"wrong"})));
        assert_eq!(invalid.error.as_deref(), Some("invalid agent.models body"));
    }

    #[test]
    fn locations_include_native() {
        let mut loopback = loopback();
        let response = loopback.call(request("loc", "agent.locations", json!({})));
        assert_eq!(response.error, None);
        let body = response.body.expect("body");
        let host = body["host"].as_str().unwrap();
        assert!(host == "unix" || host == "windows", "{body:?}");
        assert_eq!(body["locations"][0], json!({ "type": "native" }));
        if host == "unix" {
            assert_eq!(body["locations"].as_array().unwrap().len(), 1);
        }
    }

    #[test]
    fn send_prompt_rejects_unsupported_image_extension() {
        let response = loopback().call(request(
            "image",
            "agent.sendPrompt",
            json!({
                "threadId": "h-image",
                "parts": [{ "type": "image", "name": "photo.svg", "dataBase64": "AA==" }],
            }),
        ));
        assert_eq!(response.error.as_deref(), Some("画像形式を確認"));
    }

    #[test]
    fn send_prompt_passes_the_remote_send_id_and_saves_the_image_on_the_host() {
        let _isolated = crate::backend::IsolatedHome::new();
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
        let (tx, rx) = std::sync::mpsc::channel();
        supervisor.subscribe(Arc::new(move |record| {
            let _ = tx.send(record.event.clone());
        }));
        let mut rpc = Loopback::new(MemoryBackend::with_supervisor(supervisor));
        let started = rpc.call(request("start", "agent.start", start_body()));
        assert_eq!(started.error, None);
        let thread_id = started.body.unwrap()["threadId"].as_str().unwrap().to_owned();
        let send_id = uuid::Uuid::new_v4().to_string();
        let sent = rpc.call(request("send", "agent.sendPrompt", json!({
            "threadId": thread_id,
            "parts": [
                {"type": "text", "text": "hello"},
                {"type": "image", "name": "client.png", "dataBase64": STANDARD.encode(b"image")},
            ],
            "options": {"sendId": send_id},
        })));
        assert_eq!(sent.error, None);

        let mut echoed = false;
        let mut stored = None;
        while !echoed || stored.is_none() {
            match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
                AgentEvent::Item { kind: hisyocode_core::agent::ItemKind::UserMessage, item_id, text, .. } => {
                    assert_eq!(text, "hello");
                    assert_eq!(item_id, format!("hisyocode-send:{send_id}"));
                    echoed = true;
                }
                AgentEvent::Attachment { path } => stored = Some(path),
                _ => {}
            }
        }
        let path = stored.unwrap();
        assert_eq!(path.parent().unwrap().file_name().unwrap(), thread_id.as_str());
        assert_ne!(path.file_name().unwrap(), "client.png");
        assert_eq!(fs::read(path).unwrap(), b"image");
    }

    #[test]
    fn send_prompt_rejects_an_image_larger_than_ten_mib() {
        let data = STANDARD.encode(vec![0; super::MAX_REMOTE_IMAGE + 1]);
        let response = loopback().call(request(
            "image",
            "agent.sendPrompt",
            json!({
                "threadId": "h-image",
                "parts": [{ "type": "image", "name": "photo.png", "dataBase64": data }],
            }),
        ));
        assert_eq!(response.error.as_deref(), Some("画像は 10MB まで"));
    }

    #[test]
    fn send_prompt_resumes_the_same_delegated_thread() {
        let mut rpc = loopback();
        let parent = rpc.call(request("start", "agent.start", start_body()));
        let parent = parent.body.unwrap()["threadId"].as_str().unwrap().to_owned();
        let delegated = rpc.call(request("delegate", "agent.delegate", json!({
            "parentThreadId": parent, "provider": "fake", "task": "確認",
        })));
        assert_eq!(delegated.error, None);
        let child = delegated.body.unwrap()["threadId"].as_str().unwrap().to_owned();
        let stopped = rpc.call(request("stop", "agent.stop", json!({ "threadId": child })));
        assert_eq!(stopped.error, None);
        let reply = rpc.call(request("followup", "agent.sendPrompt", json!({
            "threadId": child, "resumeChild": true,
            "parts": [{ "type": "text", "text": "追記" }],
            "options": { "planMode": true },
        })));
        assert_eq!(reply.error, None);
        let listed = rpc.call(request("list", "agent.list", json!({}))).body.unwrap();
        let info = listed.as_array().unwrap().iter().find(|info| info["threadId"] == child).unwrap();
        assert_eq!(info["parent"], parent);
        assert_eq!(info["delegated"], true);
        assert_ne!(info["status"]["type"], "exited");
    }

    #[test]
    fn remote_child_delegation_resumes_the_same_thread_after_stop() {
        let mut rpc = loopback();
        let mut body = start_body();
        body["initialPrompt"] = json!("read the files");
        let started = rpc.call(request("start", "agent.startRemoteChild", body));
        assert_eq!(started.error, None);
        let child = started.body.unwrap()["threadId"].as_str().unwrap().to_owned();
        let row = wait_native(&mut rpc, &child);
        assert_eq!(row["delegated"], true);
        assert!(row["parent"].is_null());

        let stopped = rpc.call(request("stop", "agent.stop", json!({"threadId": child})));
        assert_eq!(stopped.error, None);
        let reply = rpc.call(request("followup", "agent.sendPrompt", json!({
            "threadId": child, "resumeChild": true,
            "parts": [{ "type": "text", "text": "follow up" }],
        })));
        assert_eq!(reply.error, None);
        let row = wait_native(&mut rpc, &child);
        assert_eq!(row["delegated"], true);
        assert!(row["parent"].is_null());
        assert_ne!(row["status"]["type"], "exited");
    }

    #[test]
    fn remote_delegation_resumes_historical_parent_under_its_owned_id() {
        use hisyocode_core::agent::ThreadId;
        let _home = crate::backend::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
        hisyocode_core::event_replay::persist_supervised(home.clone(), &supervisor);
        let mut rpc = Loopback::new(MemoryBackend::with_supervisor(supervisor.handle()));
        let mut body = start_body();
        body["initialPrompt"] = json!("parent task");
        body["model"] = json!("parent-model");
        let started = rpc.call(request("start", "agent.start", body));
        let parent = started.body.unwrap()["threadId"].as_str().unwrap().to_owned();
        wait_native(&mut rpc, &parent);
        let stopped = rpc.call(request("stop", "agent.stop", json!({"threadId": parent})));
        assert_eq!(stopped.error, None);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !supervisor.status(&ThreadId(parent.clone())).is_some_and(|status| status.is_exited()) {
            assert!(Instant::now() < deadline, "parent did not stop");
            thread::sleep(Duration::from_millis(10));
        }
        let resumed = rpc.call(request("resume", "agent.resumeThread", json!({"threadId": parent})));
        assert_eq!(resumed.error, None);
        assert_eq!(resumed.body.unwrap()["threadId"], parent);
        let params = supervisor.start_meta(&ThreadId(parent)).unwrap().1;
        assert!(params.initial_prompt.is_none());
        assert_eq!(params.resume_native_id.as_deref(), Some("native-1"));
    }

    #[test]
    fn delegate_requires_an_owned_parent_thread() {
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
        let response = super::dispatch(Some(&supervisor), "d".into(), "agent.delegate", json!({
            "parentThreadId": "h-missing", "provider": "fake", "task": "確認"
        }));
        assert_eq!(response.error.as_deref(), Some("親スレッドが見つかりません"));
    }

    #[test]
    fn goal_rpc_pauses_resumes_and_clears_owned_goal() {
        use hisyocode_core::agent::{EventWindow, ThreadId};
        use hisyocode_core::session::GoalStatus;
        let mut fake = script();
        fake.capabilities.goal_pause = true;
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(fake))]);
        let mut loopback = Loopback::new(MemoryBackend::with_supervisor(supervisor.handle()));
        let created = loopback.call(request("start", "agent.start", start_body()));
        let id = created.body.as_ref().unwrap()["threadId"].as_str().unwrap();
        wait_native(&mut loopback, id);
        let mut cursor = 0;
        for (method, status) in [
            ("agent.setGoal", Some(GoalStatus::Active)),
            ("agent.pauseGoal", Some(GoalStatus::Paused)),
            ("agent.resumeGoal", Some(GoalStatus::Active)),
            ("agent.clearGoal", None),
        ] {
            let mut body = json!({"threadId": id});
            if method == "agent.setGoal" {
                body["objective"] = json!("ship the recap");
            }
            let response = loopback.call(request(method, method, body));
            assert_eq!(response.error, None, "{response:?}");
            assert_eq!(response.body, Some(json!({"ok": true})));
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let EventWindow { events, .. } = supervisor.events_since(&ThreadId(id.into()), cursor).unwrap();
                cursor = events.last().map_or(cursor, |event| event.seq);
                if events.iter().any(|event| match &event.event {
                    AgentEvent::GoalUpdated { goal } => Some(goal.status) == status && goal.objective == "ship the recap",
                    AgentEvent::GoalCleared => status.is_none(),
                    _ => false,
                }) {
                    break;
                }
                assert!(Instant::now() < deadline, "missing goal event for {method}");
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn start_send_approve_stop_and_usage() {
        let mut loopback = loopback();
        let started = loopback.call(request("s", "agent.start", start_body()));
        assert_eq!(started.error, None, "{started:?}");
        let thread_id = started.body.as_ref().unwrap()["threadId"].as_str().unwrap().to_string();
        assert!(thread_id.starts_with("h-"));
        let row = wait_native(&mut loopback, &thread_id);
        assert_eq!(row["provider"], "fake");
        assert_eq!(row["nativeSessionId"], "native-1");
        assert_eq!(row["location"], json!({ "type": "native" }));

        let usage = loopback.call(request("u", "agent.usage", json!({})));
        let rows = usage.body.as_ref().unwrap().as_array().unwrap();
        let fake = rows.iter().find(|row| row["provider"] == "fake").unwrap();
        assert_eq!(fake["state"]["type"], "known");
        assert_eq!(fake["state"]["snapshot"]["plan"], "plus");
        assert_eq!(fake["state"]["snapshot"]["windows"][0]["label"], "5h");

        let sent = loopback.call(request(
            "snd",
            "agent.send",
            json!({ "threadId": thread_id, "text": "hello" }),
        ));
        assert_eq!(sent.error, None, "{sent:?}");

        let deadline = Instant::now() + Duration::from_secs(2);
        let events = loop {
            let ev = loopback.call(request(
                "ev",
                "agent.eventsBatch",
                json!({ "threads": [{ "threadId": thread_id, "sinceSeq": 0 }] }),
            ));
            let evs = ev.body.as_ref().unwrap()[&thread_id]["window"]["events"]
                .as_array().unwrap().clone();
            if evs.iter().any(|e| e["event"]["type"] == "approval") || Instant::now() >= deadline {
                break evs;
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            events.iter().any(|e| e["event"]["type"] == "approval"
                && e["event"]["request"]["id"] == "ap-1"),
            "{events:?}"
        );

        let approved = loopback.call(request(
            "ap",
            "agent.approve",
            json!({
                "threadId": thread_id,
                "approvalId": "ap-1",
                "decision": "accept"
            }),
        ));
        assert_eq!(approved.error, None, "{approved:?}");

        let stopped = loopback.call(request(
            "st",
            "agent.stop",
            json!({ "threadId": thread_id }),
        ));
        assert_eq!(stopped.error, None, "{stopped:?}");
    }

    #[test]
    fn resume_starts_with_native_id() {
        let mut loopback = loopback();
        let started = loopback.call(request(
            "r",
            "agent.resume",
            json!({
                "provider": "fake",
                "cwd": "/tmp/example",
                "resumeNativeId": "native-1"
            }),
        ));
        assert_eq!(started.error, None, "{started:?}");
        let thread_id = started.body.as_ref().unwrap()["threadId"].as_str().unwrap().to_string();
        let row = wait_native(&mut loopback, &thread_id);
        assert_eq!(row["nativeSessionId"], "native-1");
    }

    #[test]
    fn agent_first_reply_reads_saved_turn_before_later_messages() {
        use super::first_reply;
        use hisyocode_core::agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent, ThreadId, TurnOutcome, delegate::FirstReplyResult};

        let home = tempfile::tempdir().unwrap();
        let thread = ThreadId("h-0000000000000045".into());
        let packet = json!({"threadId": thread});
        let supervisor = Supervisor::new(Vec::new());
        let append = |seq, event| {
            hisyocode_core::events::append(home.path(), &ThreadEvent {
                thread_id: thread.clone(), seq, at_ms: 0, event,
            }).unwrap();
        };
        let message = |text: &str| AgentEvent::Item {
            turn_id: "1".into(), item_id: text.into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: text.into(), exit_code: None, outcome: None,
        };
        append(1, AgentEvent::TurnStarted { turn_id: "1".into() });
        append(2, message("最初の結果"));
        assert_eq!(first_reply("running".into(), packet.clone(), home.path(), &supervisor).body, Some(Value::Null));
        append(3, AgentEvent::TurnCompleted { turn_id: "1".into(), outcome: TurnOutcome::Completed });
        append(4, message("あとから届いた結果"));
        let reply = first_reply("done".into(), packet, home.path(), &supervisor);
        assert_eq!(reply.error, None);
        assert_eq!(serde_json::from_value::<FirstReplyResult>(reply.body.unwrap()).unwrap(),
            FirstReplyResult::Completed("最初の結果".into()));
    }

    #[test]
    fn claude_remote_fresh_start_inherits_but_resume_and_fork_keep_their_account() {
        use hisyocode_core::{account_profiles, agent::{location::Location, ThreadId}};
        let _isolation = crate::backend::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let accounts = account_profiles::AccountHome::for_location(&home, &Location::Native).unwrap();
        accounts.create("claude", "work").unwrap();
        account_profiles::remember_claude(&home, &Location::Native, Some("work")).unwrap();
        let mut claude = script();
        claude.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![
            Arc::new(FakeAdapter::new(claude)), Arc::new(FakeAdapter::new(script())),
        ]);
        let mut backend = Loopback::new(MemoryBackend::with_supervisor(supervisor.handle()));
        for (method, provider, extra, expected) in [
            ("agent.start", "claude", json!({}), Some("work")),
            ("agent.start", "fake", json!({}), None),
            ("agent.resume", "claude", json!({"resumeNativeId":"original"}), None),
            ("agent.start", "claude", json!({"forkFromNativeId":"original"}), None),
            ("agent.start", "claude", json!({"accountProfile": null}), None),
            ("agent.start", "claude", json!({}), Some("work")),
        ] {
            let mut body = json!({"provider":provider, "cwd":home});
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let response = backend.call(request("test", method, body));
            assert!(response.error.is_none(), "{response:?}");
            let id = ThreadId(response.body.unwrap()["threadId"].as_str().unwrap().into());
            assert_eq!(supervisor.start_meta(&id).unwrap().1.account_profile.as_deref(), expected);
        }
    }

    #[test]
    fn resume_without_id_is_invalid() {
        let mut loopback = loopback();
        let response = loopback.call(request(
            "r",
            "agent.resume",
            json!({ "provider": "fake", "cwd": "/tmp/example" }),
        ));
        assert_eq!(response.error.as_deref(), Some("invalid request"));
    }

    #[test]
    fn wsl_start_respects_the_host_platform() {
        let mut loopback = loopback();
        let response = loopback.call(request(
            "s",
            "agent.start",
            json!({
                "provider": "fake",
                "cwd": "/tmp/example",
                "location": { "type": "wsl", "distro": "Ubuntu" }
            }),
        ));
        if cfg!(windows) {
            assert_eq!(response.error, None, "{response:?}");
            let thread = response.body.as_ref().unwrap()["threadId"].as_str().unwrap();
            let row = wait_native(&mut loopback, thread);
            assert_eq!(row["location"], json!({ "type": "wsl", "distro": "Ubuntu" }));
        } else {
            let error = response.error.as_deref().unwrap_or("");
            assert!(error.starts_with("WSL が起動していません（WSL2 Ubuntu）"), "{response:?}");
        }
    }

    #[test]
    fn providers_include_fake() {
        let mut loopback = loopback();
        let response = loopback.call(request("p", "agent.providers", json!({})));
        assert_eq!(response.error, None);
        let rows = response.body.unwrap();
        assert_eq!(rows[0]["id"], "fake");
        assert_eq!(rows[0]["availability"]["type"], "ready");
        assert_eq!(rows[0]["capabilities"]["resume"], true);
    }

    #[test]
    fn empty_send_is_rejected() {
        let mut loopback = loopback();
        let started = loopback.call(request("s", "agent.start", start_body()));
        let thread_id = started.body.as_ref().unwrap()["threadId"].as_str().unwrap();
        let response = loopback.call(request(
            "snd",
            "agent.send",
            json!({ "threadId": thread_id, "text": "" }),
        ));
        assert_eq!(response.error.as_deref(), Some("empty text"));
    }
}
