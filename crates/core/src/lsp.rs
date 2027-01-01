//! Read-only LSP engine, server catalog, and managed installation helpers.

pub mod catalog;
pub mod client;
pub mod manager;
pub mod pool;
pub mod protocol;
pub mod transport;

pub use catalog::{
    InstallRecipe, ServerSpec, append_custom_server_to_toml, candidates_for_path,
    find_project_root, is_official_preset, language_id_for_path, load_catalog, load_catalog_toml,
    presets, project_command_approval_key, project_command_override,
    project_command_requires_approval, resolve_project_root,
};
pub use client::{CancelToken, LspClient};
pub use manager::{
    InstallMethod, InstallProgress, InstallStage, LspProvenance, ManagedManifest,
    ManagedManifestEntry, ManagedUpdateInfo, ResolvedBinary, ServerDetection,
    check_managed_updates, detect_servers, detect_servers_with_versions,
    ensure_servers_toml_template, infer_external_manager, install_server,
    install_server_with_progress, load_manifest, managed_dir, probe_server_version,
    remove_managed_server, resolve_binary, resolve_binary_with_provenance, save_manifest,
    servers_toml_path, update_server, update_server_with_progress,
};
pub use pool::{
    LspPool, LspPoolConfig, ServerAction, fallback_symbol_search,
};
pub use protocol::{
    LspHover, LspLocation, LspRange, LspSymbol, PositionEncoding, ServerSourceKind, ServerState,
    ServerStatusSnapshot, byte_to_lsp_col, client_capabilities, lsp_col_to_byte, path_to_uri,
    uri_to_path, utf16_col_to_utf8_byte, utf8_byte_to_utf16_col,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspError {
    NotFound(String),
    NotRunning(String),
    Disabled(String),
    Installing(String),
    ApprovalRequired {
        project_root: std::path::PathBuf,
        server_id: String,
        command: String,
    },
    Timeout,
    Cancelled,
    Closed,
    InvalidUri(String),
    Protocol(String),
    Rpc { code: i64, message: String },
    Spawn(String),
    Io(String),
    Unsupported(String),
}

impl std::fmt::Display for LspError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(msg) => write!(f, "LSP サーバーが見つかりません: {msg}"),
            Self::NotRunning(msg) => write!(f, "LSP サーバーは起動していません: {msg}"),
            Self::Disabled(msg) => write!(f, "LSP サーバーは無効です: {msg}"),
            Self::Installing(msg) => write!(f, "LSP サーバーをインストール中です: {msg}"),
            Self::ApprovalRequired {
                server_id, command, ..
            } => write!(
                f,
                "プロジェクトの LSP コマンド実行には承認が必要です ({server_id}: {command})"
            ),
            Self::Timeout => write!(f, "LSP の応答がタイムアウトしました"),
            Self::Cancelled => write!(f, "LSP の要求を取り消しました"),
            Self::Closed => write!(f, "LSP サーバーとの接続が閉じました"),
            Self::InvalidUri(msg) => write!(f, "URI を変換できませんでした: {msg}"),
            Self::Protocol(msg) => write!(f, "LSP プロトコルエラー: {msg}"),
            Self::Rpc { code, message } => write!(f, "LSP エラー ({code}): {message}"),
            Self::Spawn(msg) => write!(f, "LSP サーバーを起動できませんでした: {msg}"),
            Self::Io(msg) => write!(f, "LSP 入出力エラー: {msg}"),
            Self::Unsupported(msg) => write!(f, "未対応です: {msg}"),
        }
    }
}

impl std::error::Error for LspError {}

impl From<std::io::Error> for LspError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

#[cfg(test)]
mod tests;
