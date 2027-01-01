//! Single language-server instance state machine and read-only JSON-RPC client.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use lsp_types::{
    DidChangeWatchedFilesParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DocumentSymbolParams, DocumentSymbolResponse, FileChangeType, FileEvent,
    GotoDefinitionParams, GotoDefinitionResponse, Hover, HoverParams, InitializeParams,
    InitializeResult, InitializedParams, LocationLink, NumberOrString, Position, ProgressParams,
    ProgressParamsValue, ReferenceContext, ReferenceParams, SymbolInformation,
    TextDocumentIdentifier, TextDocumentItem, TextDocumentPositionParams, Uri,
    WorkDoneProgress, WorkspaceFolder, WorkspaceSymbolParams,
    request::GotoTypeDefinitionParams,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::agent::location::Location;
use crate::desktop::resources;
use crate::text::file_view;

use super::LspError;
use super::protocol::{
    LspHover, LspLocation, LspRange, LspSymbol, PositionEncoding, ServerSourceKind, ServerState,
    ServerStatusSnapshot, byte_to_lsp_col, client_capabilities, hover_contents_to_markdown,
    lsp_col_to_byte, path_to_uri, symbol_kind_label, uri_to_path,
};
use super::transport::{LspProcess, SpawnSpec, StderrBuffer, read_message, write_message};

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_millis(1500);
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const EXIT_WAIT: Duration = Duration::from_millis(500);

#[derive(Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

#[derive(Default)]
struct ClientStateInner {
    state: ServerState,
    progress_title: Option<String>,
    progress_percent: Option<u32>,
    active_tokens: HashSet<String>,
    last_error: Option<String>,
}

struct OpenDoc {
    uri: Uri,
    language_id: String,
    version: i32,
    text: String,
    mtime: Option<SystemTime>,
    len: u64,
}

type PendingMap = HashMap<i64, oneshot::Sender<Result<Value, LspError>>>;

pub struct LspClient {
    server_id: String,
    display_name: String,
    root: PathBuf,
    location: Location,
    resolved_path: Option<PathBuf>,
    source_kind: ServerSourceKind,
    request_timeout: Duration,
    position_encoding: PositionEncoding,
    next_id: AtomicI64,
    writer_tx: mpsc::UnboundedSender<Value>,
    pending: Arc<Mutex<PendingMap>>,
    state: Arc<Mutex<ClientStateInner>>,
    open_docs: Mutex<HashMap<PathBuf, OpenDoc>>,
    stderr: StderrBuffer,
    shutting_down: Arc<AtomicBool>,
    process: tokio::sync::Mutex<Option<LspProcess>>,
    native_pid: Option<u32>,
}

pub struct ClientStartArgs {
    pub server_id: String,
    pub display_name: String,
    pub root: PathBuf,
    pub location: Location,
    pub resolved_path: Option<PathBuf>,
    pub source_kind: ServerSourceKind,
    pub spawn: SpawnSpec,
    pub initialization_options: Option<Value>,
    pub request_timeout: Duration,
}

impl LspClient {
    pub async fn start(args: ClientStartArgs) -> Result<Self, LspError> {
        let mut proc = LspProcess::spawn(&args.spawn)?;
        let native_pid = proc.pid();
        let stderr = proc.stderr.clone();
        let (mut reader, mut writer) = proc.take_io()?;

        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<Value>();
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let state = Arc::new(Mutex::new(ClientStateInner {
            state: ServerState::Starting,
            ..Default::default()
        }));
        let shutting_down = Arc::new(AtomicBool::new(false));

        tokio::spawn(async move {
            while let Some(msg) = writer_rx.recv().await {
                if let Err(err) = write_message(&mut writer, &msg).await {
                    crate::dlog::kv("lsp.write_err", &[("err", &err.to_string())]);
                    break;
                }
            }
        });

        let reader_pending = Arc::clone(&pending);
        let reader_state = Arc::clone(&state);
        let reader_writer = writer_tx.clone();
        let reader_shutting_down = Arc::clone(&shutting_down);
        let server_id_log = args.server_id.clone();
        tokio::spawn(async move {
            loop {
                match read_message(&mut reader).await {
                    Ok(Some(msg)) => {
                        handle_incoming_message(
                            msg,
                            &reader_pending,
                            &reader_state,
                            &reader_writer,
                        );
                    }
                    Ok(None) => {
                        if !reader_shutting_down.load(Ordering::Acquire) {
                            mark_failed(&reader_state, &reader_pending, "プロセスが終了しました");
                        }
                        break;
                    }
                    Err(err) => {
                        if !reader_shutting_down.load(Ordering::Acquire) {
                            crate::dlog::kv(
                                "lsp.read_err",
                                &[("server", &server_id_log), ("err", &err.to_string())],
                            );
                            mark_failed(&reader_state, &reader_pending, &err.to_string());
                        }
                        break;
                    }
                }
            }
        });

        let mut client = Self {
            server_id: args.server_id,
            display_name: args.display_name,
            root: args.root,
            location: args.location,
            resolved_path: args.resolved_path,
            source_kind: args.source_kind,
            request_timeout: args.request_timeout,
            position_encoding: PositionEncoding::Utf16,
            next_id: AtomicI64::new(1),
            writer_tx,
            pending,
            state,
            open_docs: Mutex::new(HashMap::new()),
            stderr,
            shutting_down,
            process: tokio::sync::Mutex::new(Some(proc)),
            native_pid,
        };

        let root_uri = path_to_uri(&client.root, &client.location)?;
        let folder_name = client
            .root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| client.root.to_string_lossy().into_owned());
        #[allow(deprecated)]
        let init_params = InitializeParams {
            process_id: Some(std::process::id()),
            root_uri: Some(root_uri.clone()),
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root_uri,
                name: folder_name,
            }]),
            capabilities: client_capabilities(),
            initialization_options: args.initialization_options,
            ..Default::default()
        };

        let init_res: InitializeResult = match client
            .request("initialize", init_params, INITIALIZE_TIMEOUT, None)
            .await
        {
            Ok(res) => res,
            Err(err) => {
                mark_failed(&client.state, &client.pending, &err.to_string());
                client.shutdown().await;
                return Err(err);
            }
        };

        client.position_encoding =
            PositionEncoding::from_lsp(init_res.capabilities.position_encoding.as_ref());
        client.notify("initialized", InitializedParams {})?;

        {
            let mut st = client.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.state == ServerState::Starting {
                st.state = if st.active_tokens.is_empty() {
                    ServerState::Ready
                } else {
                    ServerState::Indexing
                };
            }
        }

        Ok(client)
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn location(&self) -> &Location {
        &self.location
    }

    pub fn position_encoding(&self) -> PositionEncoding {
        self.position_encoding
    }

    pub fn pid(&self) -> Option<u32> {
        self.native_pid
    }

    pub fn linux_pid(&self) -> Option<u32> {
        self.stderr.linux_pid()
    }

    pub fn state(&self) -> ServerState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).state
    }

    pub fn fetch_rss_bytes(&self) -> Option<u64> {
        match &self.location {
            Location::Native => self.native_pid.and_then(resources::process_rss_bytes),
            Location::Wsl { distro } => self
                .linux_pid()
                .and_then(|pid| resources::wsl_process_rss_bytes(distro, pid)),
        }
    }

    pub fn status_snapshot(&self, cached_wsl_rss: Option<u64>) -> ServerStatusSnapshot {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let rss_bytes = match &self.location {
            Location::Native => None,
            Location::Wsl { .. } => cached_wsl_rss,
        };
        ServerStatusSnapshot {
            server_id: self.server_id.clone(),
            display_name: self.display_name.clone(),
            root: self.root.clone(),
            location: self.location.clone(),
            state: st.state,
            progress_title: st.progress_title.clone(),
            progress_percent: st.progress_percent,
            rss_bytes,
            resolved_path: self.resolved_path.clone(),
            source_kind: self.source_kind,
            stderr_tail: self.stderr.tail(),
            last_error: st.last_error.clone(),
            install_progress: None,
            provenance: None,
            skip_reason: None,
            project_command_unapproved: false,
        }
    }

    pub fn open_paths(&self) -> Vec<(PathBuf, String, Option<SystemTime>, u64)> {
        self.open_docs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(path, doc)| (path.clone(), doc.language_id.clone(), doc.mtime, doc.len))
            .collect()
    }

    pub fn is_open(&self, path: &Path) -> bool {
        self.open_docs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(path)
    }

    pub fn ensure_open(&self, path: &Path, text: &str, language_id: &str) -> Result<(), LspError> {
        let uri = path_to_uri(path, &self.location)?;
        let (mtime, len) = file_stamp(path, text.len() as u64);
        {
            let mut docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
            if docs.contains_key(path) {
                return Ok(());
            }
            docs.insert(
                path.to_path_buf(),
                OpenDoc {
                    uri: uri.clone(),
                    language_id: language_id.to_owned(),
                    version: 1,
                    text: text.to_owned(),
                    mtime,
                    len,
                },
            );
        }
        self.notify(
            "textDocument/didOpen",
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri,
                    language_id: language_id.to_owned(),
                    version: 1,
                    text: text.to_owned(),
                },
            },
        )
    }

    pub fn reload_open(&self, path: &Path, text: &str, language_id: &str) -> Result<(), LspError> {
        let (uri, next_version) = {
            let mut docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
            let Some(doc) = docs.get_mut(path) else {
                drop(docs);
                return self.ensure_open(path, text, language_id);
            };
            let uri = doc.uri.clone();
            doc.version = doc.version.saturating_add(1);
            let version = doc.version;
            doc.language_id = language_id.to_owned();
            doc.text = text.to_owned();
            let (mtime, len) = file_stamp(path, text.len() as u64);
            doc.mtime = mtime;
            doc.len = len;
            (uri, version)
        };
        self.notify(
            "textDocument/didClose",
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )?;
        self.notify(
            "textDocument/didOpen",
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri,
                    language_id: language_id.to_owned(),
                    version: next_version,
                    text: text.to_owned(),
                },
            },
        )
    }

    pub fn close_document(&self, path: &Path) -> Result<(), LspError> {
        let removed = self
            .open_docs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
        let Some(doc) = removed else {
            return Ok(());
        };
        self.notify(
            "textDocument/didClose",
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: doc.uri },
            },
        )
    }

    pub fn did_change_watched_files(&self, paths: &[PathBuf]) -> Result<(), LspError> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut changes = Vec::with_capacity(paths.len());
        for path in paths {
            let Ok(uri) = path_to_uri(path, &self.location) else {
                continue;
            };
            let typ = if path.exists() {
                FileChangeType::CHANGED
            } else {
                FileChangeType::DELETED
            };
            changes.push(FileEvent { uri, typ });
        }
        if changes.is_empty() {
            return Ok(());
        }
        self.notify(
            "workspace/didChangeWatchedFiles",
            DidChangeWatchedFilesParams { changes },
        )
    }

    pub async fn definition(
        &self,
        path: &Path,
        line: u32,
        byte_col: u32,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspLocation>, LspError> {
        let params = self.text_document_position_params(path, line, byte_col)?;
        let res: Option<GotoDefinitionResponse> = self
            .request(
                "textDocument/definition",
                GotoDefinitionParams {
                    text_document_position_params: params,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
                self.request_timeout,
                cancel,
            )
            .await?;
        Ok(self.convert_goto_response(res))
    }

    pub async fn type_definition(
        &self,
        path: &Path,
        line: u32,
        byte_col: u32,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspLocation>, LspError> {
        let params = self.text_document_position_params(path, line, byte_col)?;
        let res: Option<GotoDefinitionResponse> = self
            .request(
                "textDocument/typeDefinition",
                GotoTypeDefinitionParams {
                    text_document_position_params: params,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
                self.request_timeout,
                cancel,
            )
            .await?;
        Ok(self.convert_goto_response(res))
    }

    pub async fn implementation(
        &self,
        path: &Path,
        line: u32,
        byte_col: u32,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspLocation>, LspError> {
        let params = self.text_document_position_params(path, line, byte_col)?;
        let res: Option<GotoDefinitionResponse> = self
            .request(
                "textDocument/implementation",
                GotoTypeDefinitionParams {
                    text_document_position_params: params,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
                self.request_timeout,
                cancel,
            )
            .await?;
        Ok(self.convert_goto_response(res))
    }

    pub async fn references(
        &self,
        path: &Path,
        line: u32,
        byte_col: u32,
        include_declaration: bool,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspLocation>, LspError> {
        let params = self.text_document_position_params(path, line, byte_col)?;
        let res: Option<Vec<lsp_types::Location>> = self
            .request(
                "textDocument/references",
                ReferenceParams {
                    text_document_position: params,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: ReferenceContext {
                        include_declaration,
                    },
                },
                self.request_timeout,
                cancel,
            )
            .await?;
        let mut cache = HashMap::new();
        Ok(res
            .unwrap_or_default()
            .into_iter()
            .filter_map(|loc| self.convert_lsp_location(&loc.uri, loc.range, &mut cache))
            .collect())
    }

    pub async fn hover(
        &self,
        path: &Path,
        line: u32,
        byte_col: u32,
        cancel: Option<CancelToken>,
    ) -> Result<Option<LspHover>, LspError> {
        let params = self.text_document_position_params(path, line, byte_col)?;
        let res: Option<Hover> = self
            .request(
                "textDocument/hover",
                HoverParams {
                    text_document_position_params: params,
                    work_done_progress_params: Default::default(),
                },
                self.request_timeout,
                cancel,
            )
            .await?;
        Ok(res.map(|hover| {
            let range = hover.range.map(|r| {
                let start_char = self.lsp_col_to_doc_byte(path, r.start.line, r.start.character);
                let end_char = self.lsp_col_to_doc_byte(path, r.end.line, r.end.character);
                LspRange {
                    start_line: r.start.line,
                    start_character: start_char,
                    end_line: r.end.line,
                    end_character: end_char,
                }
            });
            LspHover {
                markdown: hover_contents_to_markdown(hover.contents),
                range,
            }
        }))
    }

    pub async fn document_symbol(
        &self,
        path: &Path,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspSymbol>, LspError> {
        let uri = path_to_uri(path, &self.location)?;
        let res: Option<DocumentSymbolResponse> = self
            .request(
                "textDocument/documentSymbol",
                DocumentSymbolParams {
                    text_document: TextDocumentIdentifier { uri },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
                self.request_timeout,
                cancel,
            )
            .await?;
        Ok(match res {
            Some(DocumentSymbolResponse::Nested(items)) => items
                .into_iter()
                .map(|sym| self.convert_doc_symbol(path, sym))
                .collect(),
            Some(DocumentSymbolResponse::Flat(items)) => items
                .into_iter()
                .map(|sym| self.convert_symbol_info(sym))
                .collect(),
            None => Vec::new(),
        })
    }

    pub async fn workspace_symbol(
        &self,
        query: &str,
        cancel: Option<CancelToken>,
    ) -> Result<Vec<LspLocation>, LspError> {
        let res: Option<Vec<SymbolInformation>> = self
            .request(
                "workspace/symbol",
                WorkspaceSymbolParams {
                    query: query.to_owned(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
                self.request_timeout,
                cancel,
            )
            .await?;
        let mut cache = HashMap::new();
        Ok(res
            .unwrap_or_default()
            .into_iter()
            .filter_map(|info| {
                let mut loc =
                    self.convert_lsp_location(&info.location.uri, info.location.range, &mut cache)?;
                loc.preview = Some(format!("{} ({})", info.name, symbol_kind_label(info.kind)));
                Some(loc)
            })
            .collect())
    }

    pub async fn shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self
            .request::<Value, Value>("shutdown", Value::Null, SHUTDOWN_TIMEOUT, None)
            .await;
        let _ = self.notify("exit", Value::Null);

        if let Some(mut proc) = self.process.lock().await.take() {
            if !proc.wait_exit(EXIT_WAIT).await {
                proc.terminate(Duration::from_millis(200)).await;
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.state = ServerState::Stopped;
        st.progress_title = None;
        st.progress_percent = None;
        st.active_tokens.clear();
        drop(st);
        fail_all_pending(&self.pending, LspError::Closed);
    }

    fn text_document_position_params(
        &self,
        path: &Path,
        line: u32,
        byte_col: u32,
    ) -> Result<TextDocumentPositionParams, LspError> {
        let uri = path_to_uri(path, &self.location)?;
        let character = self.doc_byte_to_lsp_col(path, line, byte_col);
        Ok(TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri },
            position: Position { line, character },
        })
    }

    fn doc_byte_to_lsp_col(&self, path: &Path, line: u32, byte_col: u32) -> u32 {
        let docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(doc) = docs.get(path) else {
            return byte_col;
        };
        let Some(line_text) = doc.text.lines().nth(line as usize) else {
            return byte_col;
        };
        byte_to_lsp_col(line_text, byte_col as usize, self.position_encoding)
    }

    fn lsp_col_to_doc_byte(&self, path: &Path, line: u32, lsp_col: u32) -> u32 {
        let docs = self.open_docs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(doc) = docs.get(path) else {
            return lsp_col;
        };
        let Some(line_text) = doc.text.lines().nth(line as usize) else {
            return lsp_col;
        };
        lsp_col_to_byte(line_text, lsp_col, self.position_encoding) as u32
    }

    fn convert_goto_response(&self, res: Option<GotoDefinitionResponse>) -> Vec<LspLocation> {
        let mut cache = HashMap::new();
        match res {
            None => Vec::new(),
            Some(GotoDefinitionResponse::Scalar(loc)) => self
                .convert_lsp_location(&loc.uri, loc.range, &mut cache)
                .into_iter()
                .collect(),
            Some(GotoDefinitionResponse::Array(items)) => items
                .into_iter()
                .filter_map(|loc| self.convert_lsp_location(&loc.uri, loc.range, &mut cache))
                .collect(),
            Some(GotoDefinitionResponse::Link(links)) => links
                .into_iter()
                .filter_map(|link: LocationLink| {
                    self.convert_lsp_location(
                        &link.target_uri,
                        link.target_selection_range,
                        &mut cache,
                    )
                })
                .collect(),
        }
    }

    fn convert_lsp_location(
        &self,
        uri: &Uri,
        range: lsp_types::Range,
        file_cache: &mut HashMap<PathBuf, Option<String>>,
    ) -> Option<LspLocation> {
        let path = uri_to_path(uri, &self.location).ok()?;
        let source = self.cached_text(&path, file_cache);
        let (character, preview) = match source.as_deref().and_then(|s| s.lines().nth(range.start.line as usize)) {
            Some(line_text) => (
                lsp_col_to_byte(line_text, range.start.character, self.position_encoding) as u32,
                Some(line_text.trim().to_owned()),
            ),
            None => (range.start.character, None),
        };
        let end_character = match source.as_deref().and_then(|s| s.lines().nth(range.end.line as usize)) {
            Some(line_text) => {
                lsp_col_to_byte(line_text, range.end.character, self.position_encoding) as u32
            }
            None => range.end.character,
        };
        Some(LspLocation {
            path,
            line: range.start.line,
            character,
            end_line: range.end.line,
            end_character,
            preview,
        })
    }

    fn cached_text(
        &self,
        path: &Path,
        file_cache: &mut HashMap<PathBuf, Option<String>>,
    ) -> Option<String> {
        if let Some(cached) = file_cache.get(path) {
            return cached.clone();
        }
        let from_open = self
            .open_docs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .map(|doc| doc.text.clone());
        let text = from_open.or_else(|| {
            file_view::load_limited(path, file_view::MAX_BYTES)
                .ok()
                .map(|file| file.text)
        });
        file_cache.insert(path.to_path_buf(), text.clone());
        text
    }

    fn convert_doc_symbol(&self, path: &Path, sym: lsp_types::DocumentSymbol) -> LspSymbol {
        let character = self.lsp_col_to_doc_byte(
            path,
            sym.selection_range.start.line,
            sym.selection_range.start.character,
        );
        LspSymbol {
            name: sym.name,
            detail: sym.detail,
            kind: symbol_kind_label(sym.kind).to_owned(),
            line: sym.selection_range.start.line,
            character,
            children: sym
                .children
                .unwrap_or_default()
                .into_iter()
                .map(|child| self.convert_doc_symbol(path, child))
                .collect(),
        }
    }

    fn convert_symbol_info(&self, sym: SymbolInformation) -> LspSymbol {
        let path = uri_to_path(&sym.location.uri, &self.location).ok();
        let character = path
            .as_deref()
            .map(|p| self.lsp_col_to_doc_byte(p, sym.location.range.start.line, sym.location.range.start.character))
            .unwrap_or(sym.location.range.start.character);
        LspSymbol {
            name: sym.name,
            detail: sym.container_name,
            kind: symbol_kind_label(sym.kind).to_owned(),
            line: sym.location.range.start.line,
            character,
            children: Vec::new(),
        }
    }

    async fn request<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: P,
        timeout: Duration,
        cancel: Option<CancelToken>,
    ) -> Result<R, LspError> {
        let params_val =
            serde_json::to_value(params).map_err(|err| LspError::Protocol(err.to_string()))?;
        let raw = self.request_raw(method, params_val, timeout, cancel).await?;
        serde_json::from_value(raw).map_err(|err| LspError::Protocol(format!("{method}: {err}")))
    }

    async fn request_raw(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<CancelToken>,
    ) -> Result<Value, LspError> {
        if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(LspError::Cancelled);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if self.writer_tx.send(payload).is_err() {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(LspError::Closed);
        }

        let cancel_fut = async {
            match &cancel {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            res = rx => res.unwrap_or(Err(LspError::Closed)),
            _ = tokio::time::sleep(timeout) => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                Err(LspError::Timeout)
            }
            _ = cancel_fut => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                let _ = self.notify("$/cancelRequest", json!({ "id": id }));
                Err(LspError::Cancelled)
            }
        }
    }

    fn notify<P: Serialize>(&self, method: &str, params: P) -> Result<(), LspError> {
        let params_val =
            serde_json::to_value(params).map_err(|err| LspError::Protocol(err.to_string()))?;
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params_val,
        });
        self.writer_tx.send(payload).map_err(|_| LspError::Closed)
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        fail_all_pending(&self.pending, LspError::Closed);
    }
}

fn handle_incoming_message(
    msg: Value,
    pending: &Mutex<PendingMap>,
    state: &Mutex<ClientStateInner>,
    writer_tx: &mpsc::UnboundedSender<Value>,
) {
    let has_method = msg.get("method").and_then(Value::as_str);
    let id = msg.get("id");

    match (id, has_method) {
        // Server request (both id and method).
        (Some(req_id), Some(method)) => {
            let reply = match method {
                "window/workDoneProgress/create"
                | "client/registerCapability"
                | "client/unregisterCapability" => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": Value::Null,
                }),
                "workspace/configuration" => {
                    let count = msg
                        .get("params")
                        .and_then(|p| p.get("items"))
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": vec![Value::Null; count],
                    })
                }
                _ => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": -32601,
                        "message": format!("unsupported method: {method}"),
                    },
                }),
            };
            let _ = writer_tx.send(reply);
        }
        // Response (id without method).
        (Some(resp_id), None) => {
            let Some(num_id) = resp_id.as_i64() else {
                return;
            };
            let sender = pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&num_id);
            let Some(sender) = sender else {
                return;
            };
            let outcome = if let Some(err) = msg.get("error") {
                let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_owned();
                Err(LspError::Rpc { code, message })
            } else {
                Ok(msg.get("result").cloned().unwrap_or(Value::Null))
            };
            let _ = sender.send(outcome);
        }
        // Notification (method without id).
        (None, Some(method)) => match method {
            "$/progress" => {
                if let Some(params) = msg.get("params") {
                    if let Ok(progress) = serde_json::from_value::<ProgressParams>(params.clone()) {
                        apply_progress(state, progress);
                    }
                }
            }
            "window/logMessage" => {
                if let Some(text) = msg
                    .get("params")
                    .and_then(|p| p.get("message"))
                    .and_then(Value::as_str)
                {
                    let trimmed: String = text.chars().take(240).collect();
                    crate::dlog::kv("lsp.log", &[("msg", &trimmed)]);
                }
            }
            _ => {}
        },
        (None, None) => {}
    }
}

fn apply_progress(state: &Mutex<ClientStateInner>, progress: ProgressParams) {
    let token = match progress.token {
        NumberOrString::Number(n) => n.to_string(),
        NumberOrString::String(s) => s,
    };
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(st.state, ServerState::Failed | ServerState::Stopped) {
        return;
    }
    let ProgressParamsValue::WorkDone(work) = progress.value;
    match work {
        WorkDoneProgress::Begin(begin) => {
            st.active_tokens.insert(token);
            st.state = ServerState::Indexing;
            st.progress_title = Some(begin.title);
            st.progress_percent = begin.percentage;
        }
        WorkDoneProgress::Report(report) => {
            st.active_tokens.insert(token);
            if st.state == ServerState::Ready {
                st.state = ServerState::Indexing;
            }
            if let Some(pct) = report.percentage {
                st.progress_percent = Some(pct);
            }
            if let Some(msg) = report.message {
                if st.progress_title.is_none() {
                    st.progress_title = Some(msg);
                }
            }
        }
        WorkDoneProgress::End(_) => {
            st.active_tokens.remove(&token);
            if st.active_tokens.is_empty() {
                st.progress_title = None;
                st.progress_percent = None;
                if st.state == ServerState::Indexing {
                    st.state = ServerState::Ready;
                }
            }
        }
    }
}

fn mark_failed(state: &Mutex<ClientStateInner>, pending: &Mutex<PendingMap>, message: &str) {
    {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.state = ServerState::Failed;
        st.last_error = Some(message.to_owned());
        st.progress_title = None;
        st.progress_percent = None;
        st.active_tokens.clear();
    }
    fail_all_pending(pending, LspError::Closed);
}

fn fail_all_pending(pending: &Mutex<PendingMap>, err: LspError) {
    let entries: Vec<_> = pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain()
        .collect();
    for (_, tx) in entries {
        let _ = tx.send(Err(err.clone()));
    }
}

fn file_stamp(path: &Path, fallback_len: u64) -> (Option<SystemTime>, u64) {
    match std::fs::metadata(path) {
        Ok(meta) => (meta.modified().ok(), meta.len()),
        Err(_) => (None, fallback_len),
    }
}
