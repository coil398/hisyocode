//! リモート読み取り専用 LSP RPC。

use std::collections::HashSet;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

use serde::{Deserialize, Serialize};

use hisyocode_core::agent::location::{self, HostOs, Location};
use hisyocode_core::agent::{Supervisor, ThreadId};
use hisyocode_core::dlog;
use hisyocode_core::lsp::{
    self, LspError, LspHover, LspLocation, LspPool, LspPoolConfig, LspSymbol, ServerAction,
    ServerDetection, ServerSpec, ServerStatusSnapshot,
};
use hisyocode_core::project::project_files;
use hisyocode_core::session::Session;
use hisyocode_core::terminal::ProjectDirectory;
use hisyocode_core::text::file_view;
use hisyocode_core::ui_prefs;

use crate::rpc::agent_rpc::RemoteDirectory;
use crate::{fail, json_ok, RpcResponse};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DefinitionBody {
    #[serde(default)]
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
    #[serde(default)]
    thread_id: Option<String>,
    path: String,
    line: u32,
    character: u32,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    language_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReferencesBody {
    #[serde(default)]
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
    #[serde(default)]
    thread_id: Option<String>,
    path: String,
    line: u32,
    character: u32,
    #[serde(default = "default_true")]
    include_declaration: bool,
    #[serde(default)]
    symbol: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HoverBody {
    #[serde(default)]
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
    #[serde(default)]
    thread_id: Option<String>,
    path: String,
    line: u32,
    character: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SymbolsBody {
    #[serde(default)]
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
    #[serde(default)]
    thread_id: Option<String>,
    path: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusBody {
    #[serde(default)]
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    include_versions: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControlBody {
    #[serde(default)]
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    server_id: String,
    action: ControlAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ControlAction {
    Start,
    Restart,
    Stop,
    #[serde(alias = "stop_all", alias = "stopAll")]
    StopAll,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallBody {
    #[serde(default)]
    location: Location,
    server_id: String,
    action: InstallAction,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum InstallAction {
    Install,
    Update,
    Remove,
}

#[derive(Debug, Serialize, Deserialize)]
struct LocationsResponse {
    locations: Vec<LspLocation>,
    fallback: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct HoverResponse {
    hover: Option<LspHover>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SymbolsResponse {
    symbols: Vec<LspSymbol>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StatusResponse {
    servers: Vec<ServerStatusSnapshot>,
    detected: Vec<ServerDetection>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ControlResponse {
    ok: bool,
    servers: Vec<ServerStatusSnapshot>,
}

#[derive(Debug, Serialize, Deserialize)]
struct InstallResponse {
    ok: bool,
    message: String,
}

fn default_true() -> bool {
    true
}

struct ThreadWake(Thread);

impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWake(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

fn get_or_init_pool<'a>(pool: &'a OnceLock<LspPool>, home: &Path) -> &'a LspPool {
    pool.get_or_init(|| {
        let prefs = ui_prefs::load(home);
        LspPool::new(home.to_path_buf(), LspPoolConfig::from(&prefs.lsp))
    })
}

fn locations_eq(a: &Location, b: &Location) -> bool {
    match (a, b) {
        (Location::Native, Location::Native) => true,
        (Location::Wsl { distro: da }, Location::Wsl { distro: db }) => {
            da.eq_ignore_ascii_case(db)
        }
        _ => false,
    }
}

fn resolve_project(cwd: PathBuf, location: Location) -> Result<(ProjectDirectory, PathBuf), String> {
    let project = RemoteDirectory { cwd, location }.resolve()?;
    let root = project_files::filesystem_root(&project)?
        .canonicalize()
        .map_err(|_| "作業フォルダが見つかりません".to_owned())?;
    Ok((project, root))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LocKey {
    Native,
    Wsl(String),
}

impl From<&Location> for LocKey {
    fn from(loc: &Location) -> Self {
        match loc {
            Location::Native => Self::Native,
            Location::Wsl { distro } => Self::Wsl(distro.to_ascii_lowercase()),
        }
    }
}

pub(crate) fn is_lsp_method(method: &str) -> bool {
    matches!(
        method,
        "lsp.definition"
            | "lsp.references"
            | "lsp.hover"
            | "lsp.symbols"
            | "lsp.status"
            | "lsp.control"
            | "lsp.install"
    )
}

pub(crate) fn collect_session_roots(sessions: &[Session]) -> Vec<(Location, PathBuf)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for session in sessions {
        let Some(cwd) = session.cwd.clone() else {
            continue;
        };
        let loc = session.location.clone().unwrap_or(Location::Native);
        if seen.insert((LocKey::from(&loc), cwd.clone())) {
            out.push((loc, cwd));
        }
    }
    out
}

fn authorize_project(
    cwd: PathBuf,
    location: Location,
    thread_id: Option<&str>,
    supervisor: Option<&Supervisor>,
    session_roots: impl FnOnce() -> Vec<(Location, PathBuf)>,
) -> Result<(ProjectDirectory, PathBuf), String> {
    if let Some(tid) = thread_id.map(str::trim).filter(|s| !s.is_empty()) {
        let (_, params, _) = supervisor
            .and_then(|sup| sup.start_meta(&ThreadId(tid.to_owned())))
            .ok_or_else(|| "スレッドが見つかりません".to_owned())?;
        let (thread_project, thread_root) = resolve_project(params.cwd, params.location)?;
        if cwd.as_os_str().is_empty() {
            return Ok((thread_project, thread_root));
        }
        let (project, root) = resolve_project(cwd, location)?;
        if locations_eq(&project.location, &thread_project.location)
            && (root == thread_root || root.starts_with(&thread_root))
        {
            return Ok((project, root));
        }
        return Err("認可されていない作業フォルダです".into());
    }

    if cwd.as_os_str().is_empty() {
        return Err("invalid request".into());
    }
    let (project, root) = resolve_project(cwd, location)?;
    let mut checked: HashSet<(LocKey, PathBuf)> = HashSet::new();
    if let Some(sup) = supervisor {
        for info in sup.list() {
            let Some((_, params, _)) = sup.start_meta(&info.thread_id) else {
                continue;
            };
            if !locations_eq(&params.location, &project.location) {
                continue;
            }
            if !checked.insert((LocKey::from(&params.location), params.cwd.clone())) {
                continue;
            }
            if let Ok((_, allowed)) = resolve_project(params.cwd, params.location) {
                if root == allowed || root.starts_with(&allowed) {
                    return Ok((project, root));
                }
            }
        }
    }
    for (s_loc, s_cwd) in session_roots() {
        if !locations_eq(&s_loc, &project.location) {
            continue;
        }
        if !checked.insert((LocKey::from(&s_loc), s_cwd.clone())) {
            continue;
        }
        if let Ok((_, allowed)) = resolve_project(s_cwd, s_loc) {
            if root == allowed || root.starts_with(&allowed) {
                return Ok((project, root));
            }
        }
    }
    Err("認可されていない作業フォルダです".into())
}

fn remap_locations_to_project(
    locations: Vec<LspLocation>,
    project: &ProjectDirectory,
    root: &Path,
) -> Vec<LspLocation> {
    locations
        .into_iter()
        .map(|mut loc| {
            if let Ok(rel) = loc.path.strip_prefix(root) {
                loc.path = project.cwd.join(rel);
            }
            loc
        })
        .collect()
}

fn resolve_file_in_project(
    project: &ProjectDirectory,
    root: &Path,
    raw_path: &str,
) -> Result<PathBuf, String> {
    if raw_path.is_empty() || raw_path.contains('\0') {
        return Err("ファイルのパスを確認".into());
    }
    let input = Path::new(raw_path);
    let candidate = if input.is_absolute() {
        ProjectDirectory::new(input, project.location.clone())?
    } else {
        ProjectDirectory::new(&project.cwd.join(input), project.location.clone())?
    };
    let host = project_files::filesystem_root(&candidate)?;
    let target = host.canonicalize().map_err(|_| {
        if input.components().any(|part| matches!(part, Component::ParentDir)) {
            "作業フォルダの外は開けません".to_owned()
        } else {
            "パスが見つかりません".to_owned()
        }
    })?;
    if !target.starts_with(root) {
        return Err("作業フォルダの外は開けません".into());
    }
    Ok(target)
}

fn select_server(
    home: &Path,
    project: &ProjectDirectory,
    root: &Path,
    target: &Path,
    override_language_id: Option<&str>,
) -> Result<(ServerSpec, String), LspError> {
    let catalog = lsp::load_catalog(home, Some(root));
    let candidates = lsp::candidates_for_path(target, &catalog);
    if candidates.is_empty() {
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ファイル");
        return Err(LspError::NotFound(name.to_owned()));
    }
    let prefs = ui_prefs::load(home);
    let root_key = root.to_string_lossy();
    let project_key = project.cwd.to_string_lossy();
    let mut saw_disabled = false;
    let mut auto_install_candidate: Option<(ServerSpec, String)> = None;
    let pick_lang = |spec: &ServerSpec| {
        override_language_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                target
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .and_then(|ext| spec.language_id_for_ext(ext))
            })
            .or_else(|| lsp::language_id_for_path(target, &catalog))
            .unwrap_or_else(|| "plaintext".to_owned())
    };
    for spec in candidates {
        let disabled_globally = prefs.lsp.disabled_servers.iter().any(|id| id == &spec.id);
        let disabled_in_project = [root_key.as_ref(), project_key.as_ref()].into_iter().any(|k| {
            prefs
                .lsp
                .disabled_project_servers
                .get(k)
                .is_some_and(|list| list.iter().any(|id| id == &spec.id))
        });
        if disabled_globally || disabled_in_project {
            saw_disabled = true;
            continue;
        }
        let resolved = lsp::resolve_binary(&spec, Some(root), home, &project.location);
        if resolved.path.is_some() {
            let lang = pick_lang(&spec);
            return Ok((spec, lang));
        }
        if auto_install_candidate.is_none()
            && prefs.lsp.auto_install
            && spec.can_install()
            && lsp::is_official_preset(&spec.id)
            && lsp::project_command_override(root, &spec.id).is_none()
        {
            let lang = pick_lang(&spec);
            auto_install_candidate = Some((spec, lang));
        }
    }
    if let Some(pair) = auto_install_candidate {
        return Ok(pair);
    }
    if saw_disabled {
        Err(LspError::Disabled("このファイル向けの LSP サーバー".into()))
    } else {
        Err(LspError::NotFound("LSP サーバー".into()))
    }
}

fn should_fallback(err: &LspError) -> bool {
    matches!(
        err,
        LspError::NotFound(_)
            | LspError::NotRunning(_)
            | LspError::Disabled(_)
            | LspError::Installing(_)
            | LspError::Timeout
    )
}

fn load_source_text(target: &Path) -> Result<String, String> {
    let file = file_view::load_limited(target, file_view::MAX_BYTES)?;
    if !file.kind.editable() {
        return Err("テキストとして開けません".into());
    }
    Ok(file.text)
}

fn encode(value: impl Serialize) -> Result<serde_json::Value, String> {
    serde_json::to_value(value).map_err(|err| err.to_string())
}

fn fallback_if_allowed(
    project: &ProjectDirectory,
    root: &Path,
    symbol: Option<&str>,
    err: LspError,
) -> Result<LocationsResponse, String> {
    if should_fallback(&err) {
        if let Some(sym) = symbol.map(str::trim).filter(|s| !s.is_empty()) {
            let locations = remap_locations_to_project(
                lsp::fallback_symbol_search(root, sym, &project.location),
                project,
                root,
            );
            return Ok(LocationsResponse {
                locations,
                fallback: true,
            });
        }
    }
    Err(err.to_string())
}

fn definition(
    pool: &OnceLock<LspPool>,
    home: &Path,
    supervisor: Option<&Supervisor>,
    session_roots: impl FnOnce() -> Vec<(Location, PathBuf)>,
    req: DefinitionBody,
) -> Result<LocationsResponse, String> {
    let (project, root) = authorize_project(
        req.cwd,
        req.location,
        req.thread_id.as_deref(),
        supervisor,
        session_roots,
    )?;
    let target = resolve_file_in_project(&project, &root, &req.path)?;
    let (spec, lang) = match select_server(
        home,
        &project,
        &root,
        &target,
        req.language_id.as_deref(),
    ) {
        Ok(pair) => pair,
        Err(err) => {
            return fallback_if_allowed(&project, &root, req.symbol.as_deref(), err);
        }
    };
    let pool = get_or_init_pool(pool, home);
    if !pool.is_document_open(&root, &project.location, &spec.id, &target) {
        let text: Arc<str> = Arc::from(load_source_text(&target)?);
        if let Err(err) =
            block_on(pool.ensure_open_arc(&root, &project.location, &spec.id, &target, text, &lang))
        {
            return fallback_if_allowed(&project, &root, req.symbol.as_deref(), err);
        }
    }
    match block_on(pool.definition(
        &root,
        &project.location,
        &spec.id,
        &target,
        req.line,
        req.character,
        None,
    )) {
        Ok(locations) => Ok(LocationsResponse {
            locations: remap_locations_to_project(locations, &project, &root),
            fallback: false,
        }),
        Err(err) => fallback_if_allowed(&project, &root, req.symbol.as_deref(), err),
    }
}

fn references(
    pool: &OnceLock<LspPool>,
    home: &Path,
    supervisor: Option<&Supervisor>,
    session_roots: impl FnOnce() -> Vec<(Location, PathBuf)>,
    req: ReferencesBody,
) -> Result<LocationsResponse, String> {
    let (project, root) = authorize_project(
        req.cwd,
        req.location,
        req.thread_id.as_deref(),
        supervisor,
        session_roots,
    )?;
    let target = resolve_file_in_project(&project, &root, &req.path)?;
    let (spec, lang) = match select_server(home, &project, &root, &target, None) {
        Ok(pair) => pair,
        Err(err) => {
            return fallback_if_allowed(&project, &root, req.symbol.as_deref(), err);
        }
    };
    let pool = get_or_init_pool(pool, home);
    if !pool.is_document_open(&root, &project.location, &spec.id, &target) {
        let text: Arc<str> = Arc::from(load_source_text(&target)?);
        if let Err(err) =
            block_on(pool.ensure_open_arc(&root, &project.location, &spec.id, &target, text, &lang))
        {
            return fallback_if_allowed(&project, &root, req.symbol.as_deref(), err);
        }
    }
    match block_on(pool.references(
        &root,
        &project.location,
        &spec.id,
        &target,
        req.line,
        req.character,
        req.include_declaration,
        None,
    )) {
        Ok(locations) => Ok(LocationsResponse {
            locations: remap_locations_to_project(locations, &project, &root),
            fallback: false,
        }),
        Err(err) => fallback_if_allowed(&project, &root, req.symbol.as_deref(), err),
    }
}

fn hover(
    pool: &OnceLock<LspPool>,
    home: &Path,
    supervisor: Option<&Supervisor>,
    session_roots: impl FnOnce() -> Vec<(Location, PathBuf)>,
    req: HoverBody,
) -> Result<HoverResponse, String> {
    let (project, root) = authorize_project(
        req.cwd,
        req.location,
        req.thread_id.as_deref(),
        supervisor,
        session_roots,
    )?;
    let target = resolve_file_in_project(&project, &root, &req.path)?;
    let (spec, lang) = select_server(home, &project, &root, &target, None)
        .map_err(|err| err.to_string())?;
    let pool = get_or_init_pool(pool, home);
    if !pool.is_document_open(&root, &project.location, &spec.id, &target) {
        let text: Arc<str> = Arc::from(load_source_text(&target)?);
        block_on(pool.ensure_open_arc(&root, &project.location, &spec.id, &target, text, &lang))
            .map_err(|err| err.to_string())?;
    }
    let hover = block_on(pool.hover(
        &root,
        &project.location,
        &spec.id,
        &target,
        req.line,
        req.character,
        None,
    ))
    .map_err(|err| err.to_string())?;
    Ok(HoverResponse { hover })
}

fn symbols(
    pool: &OnceLock<LspPool>,
    home: &Path,
    supervisor: Option<&Supervisor>,
    session_roots: impl FnOnce() -> Vec<(Location, PathBuf)>,
    req: SymbolsBody,
) -> Result<SymbolsResponse, String> {
    let (project, root) = authorize_project(
        req.cwd,
        req.location,
        req.thread_id.as_deref(),
        supervisor,
        session_roots,
    )?;
    let target = resolve_file_in_project(&project, &root, &req.path)?;
    let (spec, lang) = select_server(home, &project, &root, &target, None)
        .map_err(|err| err.to_string())?;
    let pool = get_or_init_pool(pool, home);
    if !pool.is_document_open(&root, &project.location, &spec.id, &target) {
        let text: Arc<str> = Arc::from(load_source_text(&target)?);
        block_on(pool.ensure_open_arc(&root, &project.location, &spec.id, &target, text, &lang))
            .map_err(|err| err.to_string())?;
    }
    let symbols = block_on(pool.document_symbol(&root, &project.location, &spec.id, &target, None))
        .map_err(|err| err.to_string())?;
    Ok(SymbolsResponse { symbols })
}

fn status(
    pool: &OnceLock<LspPool>,
    home: &Path,
    supervisor: Option<&Supervisor>,
    session_roots: impl FnOnce() -> Vec<(Location, PathBuf)>,
    req: StatusBody,
) -> Result<StatusResponse, String> {
    let (project, root) = authorize_project(
        req.cwd,
        req.location,
        req.thread_id.as_deref(),
        supervisor,
        session_roots,
    )?;
    let prefs = ui_prefs::load(home);
    let detected = lsp::manager::detect_servers_with_prefs(
        home,
        Some(&root),
        &project.location,
        &prefs.lsp,
        req.include_versions,
    );
    let servers = pool
        .get()
        .map(|p| p.status_for_project_with_rss(&root, &project.location))
        .unwrap_or_default();
    Ok(StatusResponse { servers, detected })
}

fn control(
    pool: &OnceLock<LspPool>,
    home: &Path,
    supervisor: Option<&Supervisor>,
    session_roots: impl FnOnce() -> Vec<(Location, PathBuf)>,
    req: ControlBody,
) -> Result<ControlResponse, String> {
    let action = match req.action {
        ControlAction::Start => ServerAction::Start,
        ControlAction::Restart => ServerAction::Restart,
        ControlAction::Stop => ServerAction::Stop,
        ControlAction::StopAll => ServerAction::StopAll,
    };
    if action == ServerAction::StopAll {
        if let Some(p) = pool.get() {
            block_on(p.stop_all());
        }
        let servers = if !req.cwd.as_os_str().is_empty() || req.thread_id.is_some() {
            if let Ok((project, root)) = authorize_project(
                req.cwd,
                req.location,
                req.thread_id.as_deref(),
                supervisor,
                session_roots,
            ) {
                pool.get()
                    .map(|p| p.status_for_project(&root, &project.location))
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        return Ok(ControlResponse { ok: true, servers });
    }
    if req.server_id.trim().is_empty() {
        return Err("サーバーIDを指定".into());
    }
    let (project, root) = authorize_project(
        req.cwd,
        req.location,
        req.thread_id.as_deref(),
        supervisor,
        session_roots,
    )?;
    if action == ServerAction::Stop && pool.get().is_none() {
        return Ok(ControlResponse {
            ok: true,
            servers: Vec::new(),
        });
    }
    let pool = get_or_init_pool(pool, home);
    block_on(pool.control(
        root.clone(),
        project.location.clone(),
        req.server_id,
        action,
    ))
    .map_err(|err| err.to_string())?;
    let servers = pool.status_for_project(&root, &project.location);
    Ok(ControlResponse { ok: true, servers })
}

fn install(pool: &OnceLock<LspPool>, home: &Path, req: InstallBody) -> Result<InstallResponse, String> {
    let server_id = req.server_id.trim();
    if server_id.is_empty() {
        return Err("サーバーIDを指定".into());
    }
    location::validate_location(&req.location, HostOs::current())
        .map_err(|err| err.to_string())?;
    let message = match req.action {
        InstallAction::Install => {
            let path = lsp::install_server(server_id, home, &req.location)
                .map_err(|err| err.to_string())?;
            format!("{server_id} をインストールしました: {}", path.display())
        }
        InstallAction::Update => {
            let path = if let Some(active_pool) = pool.get() {
                block_on(active_pool.hot_swap_update(
                    req.location,
                    server_id.to_owned(),
                    None,
                    None,
                ))
                .map_err(|err| err.to_string())?
            } else {
                lsp::update_server(server_id, home, &req.location)
                    .map_err(|err| err.to_string())?
            };
            format!("{server_id} を更新しました: {}", path.display())
        }
        InstallAction::Remove => {
            lsp::remove_managed_server(server_id, home, &req.location)
                .map_err(|err| err.to_string())?;
            format!("{server_id} を削除しました")
        }
    };
    Ok(InstallResponse { ok: true, message })
}

pub fn dispatch(
    pool: &OnceLock<LspPool>,
    home: &Path,
    supervisor: Option<&Supervisor>,
    sessions: &[Session],
    id: String,
    method: &str,
    body: serde_json::Value,
) -> RpcResponse {
    dispatch_with_roots(
        pool,
        home,
        supervisor,
        || collect_session_roots(sessions),
        id,
        method,
        body,
    )
}

pub(crate) fn dispatch_with_roots(
    pool: &OnceLock<LspPool>,
    home: &Path,
    supervisor: Option<&Supervisor>,
    session_roots: impl FnOnce() -> Vec<(Location, PathBuf)>,
    id: String,
    method: &str,
    body: serde_json::Value,
) -> RpcResponse {
    let _span = dlog::slow("lsp.rpc");
    let result = match method {
        "lsp.definition" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| definition(pool, home, supervisor, session_roots, req))
            .and_then(encode),
        "lsp.references" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| references(pool, home, supervisor, session_roots, req))
            .and_then(encode),
        "lsp.hover" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| hover(pool, home, supervisor, session_roots, req))
            .and_then(encode),
        "lsp.symbols" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| symbols(pool, home, supervisor, session_roots, req))
            .and_then(encode),
        "lsp.status" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| status(pool, home, supervisor, session_roots, req))
            .and_then(encode),
        "lsp.control" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| control(pool, home, supervisor, session_roots, req))
            .and_then(encode),
        "lsp.install" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| install(pool, home, req))
            .and_then(encode),
        _ => Err("unknown method".to_owned()),
    };
    match result {
        Ok(value) => {
            dlog::kv("lsp.rpc", &[("method", method), ("result", "ok")]);
            json_ok(id, value)
        }
        Err(error) => {
            dlog::kv("lsp.rpc", &[("method", method), ("error", &error)]);
            fail(id, error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MemoryBackend;
    use crate::{Loopback, RpcRequest, RPC_METHODS};
    use serde_json::json;
    use std::fs;

    fn req(id: &str, method: &str, body: serde_json::Value) -> RpcRequest {
        RpcRequest {
            id: id.into(),
            method: method.into(),
            body,
        }
    }

    fn session_in(dir: &Path) -> Session {
        let mut s = crate::backend::fixture_session(
            "sess-1",
            "Session 1",
            hisyocode_core::session::AgentKind::Claude,
        );
        s.cwd = Some(dir.to_path_buf());
        s
    }

    fn backend_with_cwd(dir: &Path) -> MemoryBackend {
        let mut b = MemoryBackend::new();
        b.insert_session(session_in(dir));
        b
    }

    #[test]
    fn rpc_methods_and_write_scope_classification() {
        let reads = [
            "lsp.definition",
            "lsp.references",
            "lsp.hover",
            "lsp.symbols",
            "lsp.status",
        ];
        let writes = ["lsp.control", "lsp.install"];
        for method in reads.iter().chain(writes.iter()) {
            assert!(RPC_METHODS.contains(method), "missing {method} in RPC_METHODS");
        }
        for method in reads {
            assert!(!crate::ws::write_method(method), "{method} should be read-only");
        }
        for method in writes {
            assert!(crate::ws::write_method(method), "{method} should require write scope");
        }
    }

    #[test]
    fn unauthorized_cwd_is_rejected_and_registered_cwd_and_subdir_are_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        let allowed_dir = tmp.path().join("allowed");
        let sub_dir = allowed_dir.join("crates/app");
        let secret_dir = tmp.path().join("secret");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::create_dir_all(&secret_dir).unwrap();
        fs::write(secret_dir.join("id_rsa.unknownext"), "let secret_key = 1;\n").unwrap();
        fs::write(sub_dir.join("main.unknownext"), "let sub_sym = 2;\n").unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let pool = OnceLock::new();
        let sessions = vec![session_in(&allowed_dir)];

        // Unauthorized cwd must be rejected for read and non-StopAll control methods.
        let def_denied = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "u1".into(),
            "lsp.definition",
            json!({
                "cwd": secret_dir,
                "path": "id_rsa.unknownext",
                "line": 0,
                "character": 4,
                "symbol": "secret_key"
            }),
        );
        assert_eq!(def_denied.error.as_deref(), Some("認可されていない作業フォルダです"));

        let status_denied = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "u2".into(),
            "lsp.status",
            json!({ "cwd": secret_dir }),
        );
        assert_eq!(status_denied.error.as_deref(), Some("認可されていない作業フォルダです"));

        let ctrl_denied = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "u3".into(),
            "lsp.control",
            json!({ "cwd": secret_dir, "serverId": "rust-analyzer", "action": "stop" }),
        );
        assert_eq!(ctrl_denied.error.as_deref(), Some("認可されていない作業フォルダです"));

        // Sibling prefix collision (/allowed_other vs /allowed) must also be rejected.
        let sibling_dir = tmp.path().join("allowed_other");
        fs::create_dir_all(&sibling_dir).unwrap();
        let sibling_denied = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "u4".into(),
            "lsp.status",
            json!({ "cwd": sibling_dir }),
        );
        assert_eq!(sibling_denied.error.as_deref(), Some("認可されていない作業フォルダです"));

        // StopAll without cwd is allowed.
        let stop_all_ok = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "u5".into(),
            "lsp.control",
            json!({ "action": "stopAll" }),
        );
        assert_eq!(stop_all_ok.error, None);

        // Registered session cwd and its subdirectory are allowed.
        let root_ok = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "a1".into(),
            "lsp.status",
            json!({ "cwd": allowed_dir }),
        );
        assert_eq!(root_ok.error, None);

        let sub_def_ok = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "a2".into(),
            "lsp.definition",
            json!({
                "cwd": sub_dir,
                "path": "main.unknownext",
                "line": 0,
                "character": 4,
                "symbol": "sub_sym"
            }),
        );
        assert_eq!(sub_def_ok.error, None);
        assert!(pool.get().is_none());
    }

    #[test]
    fn thread_id_authorization_and_project_cwd_path_remapping() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript, ProviderId, StartParams, Supervisor};
        use hisyocode_core::session::PermissionMode;

        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real-proj");
        let other_dir = tmp.path().join("other-proj");
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&other_dir).unwrap();
        fs::write(real_dir.join("notes.unknownext"), "let mapped_sym = 7;\n").unwrap();

        #[cfg(unix)]
        let logical_dir = {
            let link = tmp.path().join("link-proj");
            std::os::unix::fs::symlink(&real_dir, &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let logical_dir = real_dir.clone();

        let sup = Supervisor::new(vec![std::sync::Arc::new(FakeAdapter::new(FakeScript::new("n1")))]);
        let tid = sup
            .start(
                &ProviderId("fake".into()),
                StartParams {
                    project: None,
                    side_session: false,
                    account_profile: None,
                    cwd: logical_dir.clone(),
                    additional_folders: Vec::new(),
                    model: None,
                    permission_mode: PermissionMode::Supervised,
                    initial_prompt: None,
                    resume_native_id: None,
                    fork_from_native_id: None,
                    effort: None,
                    service_tier: None,
                    location: Location::Native,
                },
            )
            .unwrap();

        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let pool = OnceLock::new();

        // Wrong cwd for threadId is rejected.
        let mismatch = dispatch(
            &pool,
            &home,
            Some(&sup),
            &[],
            "t1".into(),
            "lsp.status",
            json!({ "threadId": tid.0, "cwd": other_dir }),
        );
        assert_eq!(mismatch.error.as_deref(), Some("認可されていない作業フォルダです"));

        // Matching threadId remaps fallback locations to project.cwd (symlink path, not canonicalized).
        let def_res = dispatch(
            &pool,
            &home,
            Some(&sup),
            &[],
            "t2".into(),
            "lsp.definition",
            json!({
                "threadId": tid.0,
                "cwd": logical_dir,
                "path": "notes.unknownext",
                "line": 0,
                "character": 4,
                "symbol": "mapped_sym"
            }),
        );
        assert_eq!(def_res.error, None);
        let body: LocationsResponse = serde_json::from_value(def_res.body.unwrap()).unwrap();
        assert_eq!(body.locations.len(), 1);
        assert_eq!(body.locations[0].path, logical_dir.join("notes.unknownext"));

        // Unknown threadId is rejected.
        let unknown = dispatch(
            &pool,
            &home,
            Some(&sup),
            &[],
            "t3".into(),
            "lsp.status",
            json!({ "threadId": "missing-thread", "cwd": logical_dir }),
        );
        assert_eq!(unknown.error.as_deref(), Some("スレッドが見つかりません"));
    }

    #[test]
    fn should_fallback_includes_installing_and_status_uses_prefs() {
        assert!(should_fallback(&LspError::Installing("rust-analyzer".into())));
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let mut prefs = ui_prefs::load(&home);
        let canonical = project_dir.canonicalize().unwrap();
        prefs
            .lsp
            .disabled_project_servers
            .insert(canonical.to_string_lossy().into_owned(), vec!["rust-analyzer".into()]);
        ui_prefs::save(&home, &prefs).unwrap();

        let pool = OnceLock::new();
        let sessions = vec![session_in(&project_dir)];
        let res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "p1".into(),
            "lsp.status",
            json!({ "cwd": project_dir, "includeVersions": false }),
        );
        assert_eq!(res.error, None);
        let body: StatusResponse = serde_json::from_value(res.body.unwrap()).unwrap();
        let ra = body
            .detected
            .iter()
            .find(|d| d.server_id == "rust-analyzer")
            .unwrap();
        assert!(
            !ra.enabled,
            "disabled_project_servers must mark rust-analyzer disabled via detect_servers_with_prefs"
        );
    }

    #[test]
    fn path_traversal_is_rejected_for_existing_and_missing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        let outside = tmp.path().join("secret.rs");
        fs::write(&outside, "fn secret() {}\n").unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let pool = OnceLock::new();
        let sessions = vec![session_in(&project_dir)];

        // Existing file outside project via relative ..
        let res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "1".into(),
            "lsp.symbols",
            json!({
                "cwd": project_dir,
                "path": "../secret.rs"
            }),
        );
        assert_eq!(res.error.as_deref(), Some("作業フォルダの外は開けません"));

        // Existing file outside project via absolute path
        let res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "2".into(),
            "lsp.hover",
            json!({
                "cwd": project_dir,
                "path": outside,
                "line": 0,
                "character": 0
            }),
        );
        assert_eq!(res.error.as_deref(), Some("作業フォルダの外は開けません"));

        // Missing file with .. traversal
        let res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "3".into(),
            "lsp.definition",
            json!({
                "cwd": project_dir,
                "path": "../missing.rs",
                "line": 0,
                "character": 0,
                "symbol": "secret"
            }),
        );
        assert_eq!(res.error.as_deref(), Some("作業フォルダの外は開けません"));
        assert!(pool.get().is_none(), "rejected request must not start LspPool");
    }

    #[test]
    fn status_and_definition_fallback_without_starting_pool_thread() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        // Use an extension with no preset LSP server so test never depends on host binaries.
        fs::write(project_dir.join("notes.unknownext"), "let target_sym = 42;\n").unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let pool = OnceLock::new();
        let sessions = vec![session_in(&project_dir)];

        let status_res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "s1".into(),
            "lsp.status",
            json!({
                "cwd": project_dir,
                "includeVersions": false
            }),
        );
        assert_eq!(status_res.error, None);
        let status_body: StatusResponse = serde_json::from_value(status_res.body.unwrap()).unwrap();
        assert!(status_body.servers.is_empty());
        assert!(!status_body.detected.is_empty());
        assert!(pool.get().is_none(), "lsp.status must not lazily initialize LspPool");

        let def_res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "d1".into(),
            "lsp.definition",
            json!({
                "cwd": project_dir,
                "path": "notes.unknownext",
                "line": 0,
                "character": 4,
                "symbol": "target_sym"
            }),
        );
        assert_eq!(def_res.error, None);
        let def_body: LocationsResponse = serde_json::from_value(def_res.body.unwrap()).unwrap();
        assert!(def_body.fallback);
        assert_eq!(def_body.locations.len(), 1);
        assert_eq!(def_body.locations[0].line, 0);
        assert_eq!(def_body.locations[0].character, 4);
        assert!(pool.get().is_none(), "fallback must not start LspPool");

        let ref_res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "r1".into(),
            "lsp.references",
            json!({
                "cwd": project_dir,
                "path": "notes.unknownext",
                "line": 0,
                "character": 4,
                "includeDeclaration": true,
                "symbol": "target_sym"
            }),
        );
        assert_eq!(ref_res.error, None);
        let ref_body: LocationsResponse = serde_json::from_value(ref_res.body.unwrap()).unwrap();
        assert!(ref_body.fallback);
        assert_eq!(ref_body.locations.len(), 1);

        // Without symbol, missing LSP returns an error instead of empty success.
        let err_res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "d2".into(),
            "lsp.definition",
            json!({
                "cwd": project_dir,
                "path": "notes.unknownext",
                "line": 0,
                "character": 4
            }),
        );
        assert!(err_res.error.is_some());
    }

    #[test]
    fn invalid_arguments_and_stop_without_pool_behave_correctly() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let pool = OnceLock::new();
        let sessions = vec![session_in(&project_dir)];

        // Missing required fields
        let res = dispatch(&pool, &home, None, &sessions, "e1".into(), "lsp.definition", json!({ "cwd": project_dir }));
        assert_eq!(res.error.as_deref(), Some("invalid request"));

        // Invalid control action
        let res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "e2".into(),
            "lsp.control",
            json!({
                "cwd": project_dir,
                "serverId": "rust-analyzer",
                "action": "destroy"
            }),
        );
        assert_eq!(res.error.as_deref(), Some("invalid request"));

        // Invalid install action
        let res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "e3".into(),
            "lsp.install",
            json!({
                "serverId": "rust-analyzer",
                "action": "purge"
            }),
        );
        assert_eq!(res.error.as_deref(), Some("invalid request"));

        // Empty serverId
        let res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "e4".into(),
            "lsp.install",
            json!({
                "serverId": "   ",
                "action": "install"
            }),
        );
        assert_eq!(res.error.as_deref(), Some("サーバーIDを指定"));

        // Unknown server remove/install returns an error
        let res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "e5".into(),
            "lsp.install",
            json!({
                "serverId": "nonexistent-lsp-server",
                "action": "install"
            }),
        );
        assert!(res.error.is_some());

        // Stopping when pool was never started succeeds without spawning LspPool
        let stop_res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "c1".into(),
            "lsp.control",
            json!({
                "cwd": project_dir,
                "serverId": "rust-analyzer",
                "action": "stop"
            }),
        );
        assert_eq!(stop_res.error, None);
        let stop_body: ControlResponse = serde_json::from_value(stop_res.body.unwrap()).unwrap();
        assert!(stop_body.ok);
        assert!(stop_body.servers.is_empty());
        assert!(pool.get().is_none());

        // stop_all / stopAll succeed without serverId and without spawning LspPool
        for (id, action) in [("c2", "stop_all"), ("c3", "stopAll")] {
            let res = dispatch(
                &pool,
                &home,
                None,
                &sessions,
                id.into(),
                "lsp.control",
                json!({
                    "cwd": project_dir,
                    "action": action
                }),
            );
            assert_eq!(res.error, None, "action={action}");
            let body: ControlResponse = serde_json::from_value(res.body.unwrap()).unwrap();
            assert!(body.ok);
            assert!(body.servers.is_empty());
            assert!(pool.get().is_none());
        }

        // Relative cwd is rejected
        let res = dispatch(
            &pool,
            &home,
            None,
            &sessions,
            "e6".into(),
            "lsp.status",
            json!({ "cwd": "relative/path" }),
        );
        assert!(res.error.is_some());
    }

    #[test]
    fn loopback_routes_lsp_methods_lazily() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        let mut loopback = Loopback::new(backend_with_cwd(&project_dir));
        assert!(loopback.lsp_pool.get().is_none());

        let status = loopback.call(req(
            "lb-1",
            "lsp.status",
            json!({ "cwd": project_dir }),
        ));
        assert_eq!(status.error, None);
        assert!(loopback.lsp_pool.get().is_none());

        let bad = loopback.call(req("lb-2", "lsp.hover", json!({})));
        assert_eq!(bad.error.as_deref(), Some("invalid request"));
        assert!(loopback.lsp_pool.get().is_none());
    }

    #[test]
    fn ws_read_only_scope_rejects_lsp_writes_and_allows_lsp_reads() {
        use crate::pairing::OsIssuer;
        use crate::ws::Server;
        use std::net::{Ipv4Addr, SocketAddr};
        use std::sync::Arc;
        use std::time::SystemTime;
        use tungstenite::client::IntoClientRequest;
        use tungstenite::http::header::{HeaderValue, AUTHORIZATION};
        use tungstenite::Message;

        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();

        let clock: Arc<dyn Fn() -> SystemTime + Send + Sync> = Arc::new(SystemTime::now);
        let server = Server::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            OsIssuer,
            backend_with_cwd(&project_dir),
            clock,
        )
        .unwrap();
        let ticket = server.read_ticket_for_test();
        let mut request = format!("ws://127.0.0.1:{}/", server.local_addr().port())
            .into_client_request()
            .unwrap();
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", ticket.as_wire())).unwrap();
        auth.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, auth);

        let (mut socket, _) = tungstenite::connect(request).unwrap();
        let call = |socket: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>, r: RpcRequest| -> crate::RpcResponse {
            socket.send(Message::text(serde_json::to_string(&r).unwrap())).unwrap();
            let msg = socket.read().unwrap();
            let text = match msg {
                Message::Text(t) => t,
                other => panic!("unexpected ws message: {other:?}"),
            };
            serde_json::from_str(text.as_str()).unwrap()
        };

        let denied_ctrl = call(
            &mut socket,
            req(
                "w1",
                "lsp.control",
                json!({ "cwd": project_dir, "serverId": "rust-analyzer", "action": "start" }),
            ),
        );
        assert_eq!(denied_ctrl.error.as_deref(), Some("read only"));

        let denied_install = call(
            &mut socket,
            req(
                "w2",
                "lsp.install",
                json!({ "serverId": "rust-analyzer", "action": "install" }),
            ),
        );
        assert_eq!(denied_install.error.as_deref(), Some("read only"));

        let allowed_status = call(
            &mut socket,
            req("r1", "lsp.status", json!({ "cwd": project_dir })),
        );
        assert_eq!(allowed_status.error, None);
    }

    #[cfg(unix)]
    #[test]
    fn non_tokio_dispatch_hover_and_definition_with_mock_ls_and_install_skips_sessions() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingBackend {
            inner: MemoryBackend,
            sessions_calls: Arc<AtomicUsize>,
        }
        impl crate::backend::Backend for CountingBackend {
            fn sessions(&self) -> Vec<Session> {
                self.sessions_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.sessions()
            }
            fn send(&mut self, req: hisyocode_core::send::SendReq) -> Result<String, String> {
                self.inner.send(req)
            }
            fn decide(&mut self, req: hisyocode_core::permit::DecideReq) -> Result<String, String> {
                self.inner.decide(req)
            }
            fn phone_home(&self) -> Option<PathBuf> {
                self.inner.phone_home()
            }
            fn supervisor(&self) -> Option<&Supervisor> {
                self.inner.supervisor()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(home.join(".hisyocode/lsp")).unwrap();
        fs::create_dir_all(&project_dir).unwrap();
        let file = project_dir.join("main.demols");
        fs::write(&file, "fn alpha() {}\n").unwrap();

        let mock_src = tmp.path().join("mini_lsp.rs");
        let mock_bin = tmp.path().join("mini_lsp");
        fs::write(
            &mock_src,
            r##"
use std::io::{self, BufRead, BufReader, Read, Write};
fn read_msg<R: BufRead>(r: &mut R) -> Option<String> {
    let mut len = None;
    let mut line = String::new();
    let mut saw = false;
    loop {
        line.clear();
        if r.read_line(&mut line).ok()? == 0 { return None; }
        let t = line.trim_end_matches(['\r', '\n']);
        if t.is_empty() { if saw { break; } continue; }
        saw = true;
        if let Some((k, v)) = t.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") { len = v.trim().parse().ok(); }
        }
    }
    let mut buf = vec![0u8; len?];
    r.read_exact(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}
fn send(out: &mut io::StdoutLock<'_>, s: &str) {
    let _ = write!(out, "Content-Length: {}\r\n\r\n{s}", s.len());
    let _ = out.flush();
}
fn id_of(msg: &str) -> String {
    let i = msg.find("\"id\":").unwrap() + 5;
    let rest = msg[i..].trim_start();
    let e = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..e].to_owned()
}
fn main() {
    let stdin = io::stdin();
    let mut r = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut last_uri = String::new();
    while let Some(m) = read_msg(&mut r) {
        if m.contains("\"method\":\"initialize\"") {
            send(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{},"result":{{"capabilities":{{"hoverProvider":true,"definitionProvider":true}}}}}}"#, id_of(&m)));
        } else if m.contains("\"method\":\"textDocument/didOpen\"") {
            if let Some(p) = m.find("\"uri\":\"") {
                let rest = &m[p + 7..];
                if let Some(e) = rest.find('"') { last_uri = rest[..e].to_owned(); }
            }
        } else if m.contains("\"method\":\"textDocument/hover\"") {
            send(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{},"result":{{"contents":{{"kind":"markdown","value":"hover-ok"}}}}}}"#, id_of(&m)));
        } else if m.contains("\"method\":\"textDocument/definition\"") {
            send(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{},"result":{{"uri":"{last_uri}","range":{{"start":{{"line":0,"character":3}},"end":{{"line":0,"character":8}}}}}}}}"#, id_of(&m)));
        } else if m.contains("\"method\":\"shutdown\"") {
            send(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{},"result":null}}"#, id_of(&m)));
        } else if m.contains("\"method\":\"exit\"") {
            break;
        }
    }
}
"##,
        )
        .unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let st = hisyocode_core::sys::cmd(rustc)
            .args(["--edition=2021"])
            .arg(&mock_src)
            .arg("-o")
            .arg(&mock_bin)
            .status()
            .unwrap();
        assert!(st.success());
        let mut perms = fs::metadata(&mock_bin).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&mock_bin, perms).unwrap();

        fs::write(
            home.join(".hisyocode/lsp/servers.toml"),
            format!(
                "[servers.demo-ls]\ncommand = \"{}\"\nextensions = [\"demols\"]\nlanguage_id = \"rust\"\n",
                mock_bin.display()
            ),
        )
        .unwrap();

        let sessions = vec![session_in(&project_dir)];
        let pool = Arc::new(OnceLock::new());
        let pool_t = Arc::clone(&pool);
        let home_t = home.clone();
        let proj_t = project_dir.clone();
        std::thread::spawn(move || {
            let h = dispatch(
                &pool_t,
                &home_t,
                None,
                &sessions,
                "h1".into(),
                "lsp.hover",
                json!({ "cwd": proj_t, "path": "main.demols", "line": 0, "character": 3 }),
            );
            assert_eq!(h.error, None, "hover failed: {:?}", h.error);
            let h_body: HoverResponse = serde_json::from_value(h.body.unwrap()).unwrap();
            assert_eq!(h_body.hover.unwrap().markdown, "hover-ok");

            let d = dispatch(
                &pool_t,
                &home_t,
                None,
                &sessions,
                "d1".into(),
                "lsp.definition",
                json!({ "cwd": proj_t, "path": "main.demols", "line": 0, "character": 3 }),
            );
            assert_eq!(d.error, None, "definition failed: {:?}", d.error);
            let d_body: LocationsResponse = serde_json::from_value(d.body.unwrap()).unwrap();
            assert_eq!(d_body.locations.len(), 1);
            assert_eq!(d_body.locations[0].character, 3);
        })
        .join()
        .expect("lsp_rpc::dispatch on non-Tokio thread must not panic");

        // Verify lsp.install never calls backend.sessions().
        let calls = Arc::new(AtomicUsize::new(0));
        let mut lb = Loopback::new(CountingBackend {
            inner: backend_with_cwd(&project_dir),
            sessions_calls: Arc::clone(&calls),
        });
        let _ = lb.call(req(
            "i1",
            "lsp.install",
            json!({ "serverId": "missing-id", "action": "install" }),
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "lsp.install must not list sessions");

        if let Some(p) = pool.get() {
            block_on(p.shutdown_all());
        }
    }

    #[test]
    fn ws_lsp_install_runs_even_while_loopback_worker_is_blocked() {
        use crate::pairing::OsIssuer;
        use crate::ws::Server;
        use std::net::{Ipv4Addr, SocketAddr};
        use std::sync::Barrier;
        use std::time::{Duration, Instant, SystemTime};
        use tungstenite::client::IntoClientRequest;
        use tungstenite::http::header::{HeaderValue, AUTHORIZATION};
        use tungstenite::Message;

        struct BlockingBackend {
            inner: MemoryBackend,
            entered: Arc<Barrier>,
            release: Arc<Barrier>,
        }
        impl crate::backend::Backend for BlockingBackend {
            fn sessions(&self) -> Vec<Session> {
                self.entered.wait();
                self.release.wait();
                self.inner.sessions()
            }
            fn send(&mut self, req: hisyocode_core::send::SendReq) -> Result<String, String> {
                self.inner.send(req)
            }
            fn decide(&mut self, req: hisyocode_core::permit::DecideReq) -> Result<String, String> {
                self.inner.decide(req)
            }
            fn phone_home(&self) -> Option<PathBuf> {
                self.inner.phone_home()
            }
            fn supervisor(&self) -> Option<&Supervisor> {
                self.inner.supervisor()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let clock: Arc<dyn Fn() -> SystemTime + Send + Sync> = Arc::new(SystemTime::now);
        let server = Server::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            OsIssuer,
            BlockingBackend {
                inner: backend_with_cwd(&project_dir),
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            },
            clock,
        )
        .unwrap();
        let port = server.local_addr().port();

        let connect_ws = || {
            let ticket = server.issue_code(Duration::from_secs(30));
            let ticket = server.redeem(&ticket).unwrap();
            let mut request = format!("ws://127.0.0.1:{port}/")
                .into_client_request()
                .unwrap();
            let mut auth = HeaderValue::from_str(&format!("Bearer {}", ticket.as_wire())).unwrap();
            auth.set_sensitive(true);
            request.headers_mut().insert(AUTHORIZATION, auth);
            tungstenite::connect(request).unwrap().0
        };

        // Block the single Loopback worker inside sessions.list.
        let mut s1 = connect_ws();
        let blocker = std::thread::spawn(move || {
            let r = req("block-1", "sessions.list", json!({}));
            s1.send(Message::text(serde_json::to_string(&r).unwrap())).unwrap();
            let _ = s1.read().unwrap();
        });
        entered.wait();

        // While Loopback is blocked, lsp.install runs directly on connection thread and responds immediately.
        let mut s2 = connect_ws();
        let start = Instant::now();
        let r = req(
            "par-1",
            "lsp.install",
            json!({ "serverId": "missing-id", "action": "install" }),
        );
        s2.send(Message::text(serde_json::to_string(&r).unwrap())).unwrap();
        let msg = s2.read().unwrap();
        let Message::Text(text) = msg else { panic!("expected text") };
        let resp: crate::RpcResponse = serde_json::from_str(text.as_str()).unwrap();
        assert_eq!(resp.id, "par-1");
        assert!(resp.error.is_some());
        assert!(start.elapsed() < Duration::from_secs(1));

        release.wait();
        blocker.join().unwrap();
    }
}
