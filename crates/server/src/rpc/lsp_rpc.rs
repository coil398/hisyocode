//! リモート読み取り専用 LSP RPC。

use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

use serde::{Deserialize, Serialize};

use hisyocode_core::agent::location::{self, HostOs, Location};
use hisyocode_core::dlog;
use hisyocode_core::lsp::{
    self, LspError, LspHover, LspLocation, LspPool, LspPoolConfig, LspSymbol, ServerAction,
    ServerDetection, ServerSpec, ServerStatusSnapshot,
};
use hisyocode_core::project::project_files;
use hisyocode_core::terminal::ProjectDirectory;
use hisyocode_core::text::file_view;
use hisyocode_core::ui_prefs;

use crate::rpc::agent_rpc::RemoteDirectory;
use crate::{fail, json_ok, RpcResponse};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DefinitionBody {
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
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
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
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
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
    path: String,
    line: u32,
    character: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SymbolsBody {
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
    path: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusBody {
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
    #[serde(default)]
    include_versions: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControlBody {
    cwd: PathBuf,
    #[serde(default)]
    location: Location,
    server_id: String,
    action: ControlAction,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ControlAction {
    Start,
    Restart,
    Stop,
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

fn resolve_project(cwd: PathBuf, location: Location) -> Result<(ProjectDirectory, PathBuf), String> {
    let project = RemoteDirectory { cwd, location }.resolve()?;
    let root = project_files::filesystem_root(&project)?
        .canonicalize()
        .map_err(|_| "作業フォルダが見つかりません".to_owned())?;
    Ok((project, root))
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
    root: &Path,
    location: &Location,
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
    let mut saw_disabled = false;
    for spec in candidates {
        if prefs.lsp.disabled_servers.iter().any(|id| id == &spec.id) {
            saw_disabled = true;
            continue;
        }
        let resolved = lsp::resolve_binary(&spec, Some(root), home, location);
        if resolved.path.is_some() {
            let lang = override_language_id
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
                .unwrap_or_else(|| "plaintext".to_owned());
            return Ok((spec, lang));
        }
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
        LspError::NotFound(_) | LspError::NotRunning(_) | LspError::Disabled(_) | LspError::Timeout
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
    root: &Path,
    location: &Location,
    symbol: Option<&str>,
    err: LspError,
) -> Result<LocationsResponse, String> {
    if should_fallback(&err) {
        if let Some(sym) = symbol.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(LocationsResponse {
                locations: lsp::fallback_symbol_search(root, sym, location),
                fallback: true,
            });
        }
    }
    Err(err.to_string())
}

fn definition(
    pool: &OnceLock<LspPool>,
    home: &Path,
    req: DefinitionBody,
) -> Result<LocationsResponse, String> {
    let (project, root) = resolve_project(req.cwd, req.location)?;
    let target = resolve_file_in_project(&project, &root, &req.path)?;
    let (spec, lang) = match select_server(
        home,
        &root,
        &project.location,
        &target,
        req.language_id.as_deref(),
    ) {
        Ok(pair) => pair,
        Err(err) => {
            return fallback_if_allowed(&root, &project.location, req.symbol.as_deref(), err);
        }
    };
    let text = load_source_text(&target)?;
    let pool = get_or_init_pool(pool, home);
    if let Err(err) = block_on(pool.ensure_open(&root, &project.location, &spec.id, &target, &text, &lang)) {
        return fallback_if_allowed(&root, &project.location, req.symbol.as_deref(), err);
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
            locations,
            fallback: false,
        }),
        Err(err) => fallback_if_allowed(&root, &project.location, req.symbol.as_deref(), err),
    }
}

fn references(
    pool: &OnceLock<LspPool>,
    home: &Path,
    req: ReferencesBody,
) -> Result<LocationsResponse, String> {
    let (project, root) = resolve_project(req.cwd, req.location)?;
    let target = resolve_file_in_project(&project, &root, &req.path)?;
    let (spec, lang) = match select_server(home, &root, &project.location, &target, None) {
        Ok(pair) => pair,
        Err(err) => {
            return fallback_if_allowed(&root, &project.location, req.symbol.as_deref(), err);
        }
    };
    let text = load_source_text(&target)?;
    let pool = get_or_init_pool(pool, home);
    if let Err(err) = block_on(pool.ensure_open(&root, &project.location, &spec.id, &target, &text, &lang)) {
        return fallback_if_allowed(&root, &project.location, req.symbol.as_deref(), err);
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
            locations,
            fallback: false,
        }),
        Err(err) => fallback_if_allowed(&root, &project.location, req.symbol.as_deref(), err),
    }
}

fn hover(
    pool: &OnceLock<LspPool>,
    home: &Path,
    req: HoverBody,
) -> Result<HoverResponse, String> {
    let (project, root) = resolve_project(req.cwd, req.location)?;
    let target = resolve_file_in_project(&project, &root, &req.path)?;
    let (spec, lang) = select_server(home, &root, &project.location, &target, None)
        .map_err(|err| err.to_string())?;
    let text = load_source_text(&target)?;
    let pool = get_or_init_pool(pool, home);
    block_on(pool.ensure_open(&root, &project.location, &spec.id, &target, &text, &lang))
        .map_err(|err| err.to_string())?;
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
    req: SymbolsBody,
) -> Result<SymbolsResponse, String> {
    let (project, root) = resolve_project(req.cwd, req.location)?;
    let target = resolve_file_in_project(&project, &root, &req.path)?;
    let (spec, lang) = select_server(home, &root, &project.location, &target, None)
        .map_err(|err| err.to_string())?;
    let text = load_source_text(&target)?;
    let pool = get_or_init_pool(pool, home);
    block_on(pool.ensure_open(&root, &project.location, &spec.id, &target, &text, &lang))
        .map_err(|err| err.to_string())?;
    let symbols = block_on(pool.document_symbol(&root, &project.location, &spec.id, &target, None))
        .map_err(|err| err.to_string())?;
    Ok(SymbolsResponse { symbols })
}

fn status(
    pool: &OnceLock<LspPool>,
    home: &Path,
    req: StatusBody,
) -> Result<StatusResponse, String> {
    let (project, root) = resolve_project(req.cwd, req.location)?;
    let prefs = ui_prefs::load(home);
    let detected = if req.include_versions {
        lsp::detect_servers_with_versions(home, Some(&root), &project.location, &prefs.lsp.disabled_servers)
    } else {
        lsp::detect_servers(home, Some(&root), &project.location, &prefs.lsp.disabled_servers)
    };
    let servers = pool
        .get()
        .map(|p| p.status_for_project(&root, &project.location))
        .unwrap_or_default();
    Ok(StatusResponse { servers, detected })
}

fn control(
    pool: &OnceLock<LspPool>,
    home: &Path,
    req: ControlBody,
) -> Result<ControlResponse, String> {
    if req.server_id.trim().is_empty() {
        return Err("サーバーIDを指定".into());
    }
    let (project, root) = resolve_project(req.cwd, req.location)?;
    let action = match req.action {
        ControlAction::Start => ServerAction::Start,
        ControlAction::Restart => ServerAction::Restart,
        ControlAction::Stop => ServerAction::Stop,
    };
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

fn install(home: &Path, req: InstallBody) -> Result<InstallResponse, String> {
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
            let path = lsp::update_server(server_id, home, &req.location)
                .map_err(|err| err.to_string())?;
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
    id: String,
    method: &str,
    body: serde_json::Value,
) -> RpcResponse {
    let _span = dlog::slow("lsp.rpc");
    let result = match method {
        "lsp.definition" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| definition(pool, home, req))
            .and_then(encode),
        "lsp.references" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| references(pool, home, req))
            .and_then(encode),
        "lsp.hover" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| hover(pool, home, req))
            .and_then(encode),
        "lsp.symbols" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| symbols(pool, home, req))
            .and_then(encode),
        "lsp.status" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| status(pool, home, req))
            .and_then(encode),
        "lsp.control" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| control(pool, home, req))
            .and_then(encode),
        "lsp.install" => serde_json::from_value(body)
            .map_err(|_| "invalid request".to_owned())
            .and_then(|req| install(home, req))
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
    fn path_traversal_is_rejected_for_existing_and_missing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("proj");
        fs::create_dir_all(&project_dir).unwrap();
        let outside = tmp.path().join("secret.rs");
        fs::write(&outside, "fn secret() {}\n").unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let pool = OnceLock::new();

        // Existing file outside project via relative ..
        let res = dispatch(
            &pool,
            &home,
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

        let status_res = dispatch(
            &pool,
            &home,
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

        // Missing required fields
        let res = dispatch(&pool, &home, "e1".into(), "lsp.definition", json!({ "cwd": project_dir }));
        assert_eq!(res.error.as_deref(), Some("invalid request"));

        // Invalid control action
        let res = dispatch(
            &pool,
            &home,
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

        // Relative cwd is rejected
        let res = dispatch(
            &pool,
            &home,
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
        let mut loopback = Loopback::new(MemoryBackend::new());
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
            MemoryBackend::new(),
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
}
