//! LSP protocol DTOs, capability builder, UTF-8/UTF-16 column conversion, and URI mapping.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use lsp_types::{
    ClientCapabilities, DidChangeWatchedFilesClientCapabilities, DocumentSymbolClientCapabilities,
    GotoCapability, HoverClientCapabilities, MarkupKind, PositionEncodingKind,
    ReferenceClientCapabilities, TextDocumentClientCapabilities, Uri, WindowClientCapabilities,
    WorkspaceClientCapabilities,
};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};

use crate::agent::location::{self, HostOs, Location, WslPathCfg};

use super::LspError;
use super::manager::{InstallProgress, LspProvenance};

/// Percent-encoding set for individual URI path segments (RFC 3986 unreserved preserved).
const SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}')
    .add(b':');

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionEncoding {
    Utf8,
    #[default]
    Utf16,
}

impl PositionEncoding {
    pub fn from_lsp(kind: Option<&PositionEncodingKind>) -> Self {
        match kind {
            Some(k) if k == &PositionEncodingKind::UTF8 => Self::Utf8,
            _ => Self::Utf16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspRange {
    pub start_line: u32,
    pub start_character: u32,
    pub end_line: u32,
    pub end_character: u32,
}

/// Public location DTO. `character` / `end_character` are UTF-8 byte offsets within the line
/// when the target line is readable (and raw server columns otherwise).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspLocation {
    pub path: PathBuf,
    pub line: u32,
    pub character: u32,
    pub end_line: u32,
    pub end_character: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspHover {
    pub markdown: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<LspRange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspSymbol {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub kind: String,
    pub line: u32,
    pub character: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<LspSymbol>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    #[default]
    Stopped,
    Installing,
    Starting,
    Indexing,
    Ready,
    Failed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerSourceKind {
    ProjectLocal,
    SystemPath,
    Managed,
    #[default]
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStatusSnapshot {
    pub server_id: String,
    pub display_name: String,
    pub root: PathBuf,
    pub location: Location,
    pub state: ServerState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<PathBuf>,
    pub source_kind: ServerSourceKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stderr_tail: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_progress: Option<InstallProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<LspProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(default)]
    pub project_command_unapproved: bool,
}

/// Minimal read-only client capabilities. Completion, semantic tokens, code actions,
/// and publishDiagnostics are intentionally left disabled.
pub fn client_capabilities() -> ClientCapabilities {
    ClientCapabilities {
        general: Some(lsp_types::GeneralClientCapabilities {
            position_encodings: Some(vec![
                PositionEncodingKind::UTF8,
                PositionEncodingKind::UTF16,
            ]),
            ..Default::default()
        }),
        window: Some(WindowClientCapabilities {
            work_done_progress: Some(true),
            ..Default::default()
        }),
        workspace: Some(WorkspaceClientCapabilities {
            did_change_watched_files: Some(DidChangeWatchedFilesClientCapabilities {
                dynamic_registration: Some(false),
                relative_pattern_support: Some(false),
            }),
            ..Default::default()
        }),
        text_document: Some(TextDocumentClientCapabilities {
            definition: Some(GotoCapability {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            type_definition: Some(GotoCapability {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            implementation: Some(GotoCapability {
                dynamic_registration: Some(false),
                link_support: Some(true),
            }),
            references: Some(ReferenceClientCapabilities {
                dynamic_registration: Some(false),
            }),
            hover: Some(HoverClientCapabilities {
                dynamic_registration: Some(false),
                content_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
            }),
            document_symbol: Some(DocumentSymbolClientCapabilities {
                dynamic_registration: Some(false),
                hierarchical_document_symbol_support: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Convert a UTF-8 byte offset within `line` into a UTF-16 code unit offset (O(line_len)).
pub fn utf8_byte_to_utf16_col(line: &str, byte_offset: usize) -> u32 {
    let clamped = byte_offset.min(line.len());
    let mut units = 0u32;
    for (idx, ch) in line.char_indices() {
        if idx >= clamped {
            break;
        }
        units = units.saturating_add(ch.len_utf16() as u32);
    }
    units
}

/// Convert a UTF-16 code unit offset within `line` into a UTF-8 byte offset (O(line_len)).
/// If `utf16_col` lands inside a surrogate pair, returns the start byte of that character.
pub fn utf16_col_to_utf8_byte(line: &str, utf16_col: u32) -> usize {
    let mut units = 0u32;
    for (idx, ch) in line.char_indices() {
        if units == utf16_col {
            return idx;
        }
        let next = units.saturating_add(ch.len_utf16() as u32);
        if next > utf16_col {
            return idx;
        }
        units = next;
    }
    line.len()
}

/// Convert a UTF-8 byte offset within `line` into the column expected by `encoding`.
pub fn byte_to_lsp_col(line: &str, byte_offset: usize, encoding: PositionEncoding) -> u32 {
    match encoding {
        PositionEncoding::Utf8 => {
            let mut clamped = byte_offset.min(line.len());
            while clamped > 0 && !line.is_char_boundary(clamped) {
                clamped -= 1;
            }
            clamped as u32
        }
        PositionEncoding::Utf16 => utf8_byte_to_utf16_col(line, byte_offset),
    }
}

/// Convert an LSP column in `encoding` into a UTF-8 byte offset within `line`.
pub fn lsp_col_to_byte(line: &str, lsp_col: u32, encoding: PositionEncoding) -> usize {
    match encoding {
        PositionEncoding::Utf8 => {
            let mut clamped = (lsp_col as usize).min(line.len());
            while clamped > 0 && !line.is_char_boundary(clamped) {
                clamped -= 1;
            }
            clamped
        }
        PositionEncoding::Utf16 => utf16_col_to_utf8_byte(line, lsp_col),
    }
}

fn encode_segments(segments: impl Iterator<Item = impl AsRef<str>>) -> String {
    let mut out = String::new();
    for seg in segments {
        let seg = seg.as_ref();
        if seg.is_empty() {
            continue;
        }
        out.push('/');
        out.push_str(&utf8_percent_encode(seg, SEGMENT_ENCODE_SET).to_string());
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

pub fn path_to_uri(path: &Path, location: &Location) -> Result<Uri, LspError> {
    path_str_to_uri_on(&path.to_string_lossy(), location, HostOs::current())
}

pub(crate) fn path_str_to_uri_on(
    raw: &str,
    location: &Location,
    host: HostOs,
) -> Result<Uri, LspError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(LspError::InvalidUri(raw.to_owned()));
    }
    let uri_string = match location {
        Location::Wsl { .. } => {
            let linux = if raw.starts_with('/') {
                normalize_slash_path(raw)
            } else {
                location::to_location_path(raw, location, HostOs::Windows, &WslPathCfg::default())
                    .map_err(|err| LspError::InvalidUri(err.to_string()))?
            };
            format!("file://{}", encode_segments(linux.split('/')))
        }
        Location::Native => {
            let bytes = raw.as_bytes();
            let is_drive = bytes.len() >= 2
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && (bytes.len() == 2 || matches!(bytes[2], b'/' | b'\\'));
            let is_unc = raw.starts_with(r"\\") || raw.starts_with("//");
            if is_drive {
                let letter = (bytes[0] as char).to_ascii_uppercase();
                let rest = if bytes.len() > 2 { &raw[2..] } else { "" };
                let encoded = encode_segments(rest.split(['/', '\\']));
                format!("file:///{letter}:{encoded}")
            } else if is_unc {
                let mut parts = raw.split(['/', '\\']).filter(|p| !p.is_empty());
                let server = parts
                    .next()
                    .ok_or_else(|| LspError::InvalidUri(raw.to_owned()))?;
                let encoded = encode_segments(parts);
                format!("file://{server}{encoded}")
            } else if raw.starts_with('/') {
                if host == HostOs::Windows {
                    let linux = normalize_slash_path(raw);
                    format!("file://{}", encode_segments(linux.split('/')))
                } else {
                    format!("file://{}", encode_segments(raw.split('/')))
                }
            } else {
                return Err(LspError::InvalidUri(format!("相対パスです: {raw}")));
            }
        }
    };
    Uri::from_str(&uri_string).map_err(|err| LspError::InvalidUri(err.to_string()))
}

fn normalize_slash_path(raw: &str) -> String {
    let mut parts = Vec::new();
    for part in raw.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop();
        } else {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        "/".into()
    } else {
        format!("/{}", parts.join("/"))
    }
}

pub fn uri_to_path(uri: &Uri, location: &Location) -> Result<PathBuf, LspError> {
    Ok(PathBuf::from(uri_to_path_string_on(
        uri.as_str(),
        location,
        HostOs::current(),
    )?))
}

pub(crate) fn uri_to_path_string_on(
    raw_uri: &str,
    location: &Location,
    host: HostOs,
) -> Result<String, LspError> {
    let rest = raw_uri
        .strip_prefix("file://")
        .or_else(|| raw_uri.strip_prefix("FILE://"))
        .ok_or_else(|| LspError::InvalidUri(raw_uri.to_owned()))?;
    // Drop query and fragment if present.
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (authority, raw_path) = if let Some(idx) = rest.find('/') {
        (&rest[..idx], &rest[idx..])
    } else {
        (rest, "/")
    };
    let decoded = percent_decode_str(raw_path)
        .decode_utf8()
        .map_err(|err| LspError::InvalidUri(err.to_string()))?;
    let path_str = decoded.into_owned();
    if path_str.contains('\0') {
        return Err(LspError::InvalidUri(raw_uri.to_owned()));
    }

    match location {
        Location::Wsl { distro } => {
            let linux = if is_uri_drive_path(&path_str) {
                let win = format_uri_drive_as_windows(&path_str);
                location::to_location_path(&win, location, HostOs::Windows, &WslPathCfg::default())
                    .map_err(|err| LspError::InvalidUri(err.to_string()))?
            } else {
                path_str
            };
            if host == HostOs::Windows {
                location::windows_view(&linux, distro)
                    .map_err(|err| LspError::InvalidUri(err.to_string()))
            } else {
                Ok(linux)
            }
        }
        Location::Native => {
            if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
                let segments: Vec<&str> = path_str.split('/').filter(|s| !s.is_empty()).collect();
                if host == HostOs::Windows {
                    let mut out = format!(r"\\{authority}");
                    for seg in segments {
                        out.push('\\');
                        out.push_str(seg);
                    }
                    return Ok(out);
                }
                return Ok(format!("//{authority}{path_str}"));
            }
            if is_uri_drive_path(&path_str) {
                Ok(format_uri_drive_as_windows(&path_str))
            } else {
                Ok(path_str)
            }
        }
    }
}

fn is_uri_drive_path(decoded_path: &str) -> bool {
    let bytes = decoded_path.as_bytes();
    bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/')
}

fn format_uri_drive_as_windows(decoded_path: &str) -> String {
    let letter = (decoded_path.as_bytes()[1] as char).to_ascii_uppercase();
    let rest = if decoded_path.len() > 3 {
        &decoded_path[3..]
    } else {
        ""
    };
    if rest.is_empty() {
        format!("{letter}:\\")
    } else {
        format!("{letter}:{}", rest.replace('/', "\\"))
    }
}

pub(crate) fn symbol_kind_label(kind: lsp_types::SymbolKind) -> &'static str {
    use lsp_types::SymbolKind;
    match kind {
        SymbolKind::FILE => "file",
        SymbolKind::MODULE => "module",
        SymbolKind::NAMESPACE => "namespace",
        SymbolKind::PACKAGE => "package",
        SymbolKind::CLASS => "class",
        SymbolKind::METHOD => "method",
        SymbolKind::PROPERTY => "property",
        SymbolKind::FIELD => "field",
        SymbolKind::CONSTRUCTOR => "constructor",
        SymbolKind::ENUM => "enum",
        SymbolKind::INTERFACE => "interface",
        SymbolKind::FUNCTION => "function",
        SymbolKind::VARIABLE => "variable",
        SymbolKind::CONSTANT => "constant",
        SymbolKind::STRING => "string",
        SymbolKind::NUMBER => "number",
        SymbolKind::BOOLEAN => "boolean",
        SymbolKind::ARRAY => "array",
        SymbolKind::OBJECT => "object",
        SymbolKind::KEY => "key",
        SymbolKind::NULL => "null",
        SymbolKind::ENUM_MEMBER => "enum_member",
        SymbolKind::STRUCT => "struct",
        SymbolKind::EVENT => "event",
        SymbolKind::OPERATOR => "operator",
        SymbolKind::TYPE_PARAMETER => "type_parameter",
        _ => "symbol",
    }
}

pub(crate) fn hover_contents_to_markdown(contents: lsp_types::HoverContents) -> String {
    use lsp_types::HoverContents;
    match contents {
        HoverContents::Scalar(item) => marked_string_to_markdown(item),
        HoverContents::Array(items) => items
            .into_iter()
            .map(marked_string_to_markdown)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        HoverContents::Markup(markup) => markup.value,
    }
}

fn marked_string_to_markdown(item: lsp_types::MarkedString) -> String {
    match item {
        lsp_types::MarkedString::String(s) => s,
        lsp_types::MarkedString::LanguageString(ls) => {
            format!("```{}\n{}\n```", ls.language, ls.value)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_and_utf16_column_conversion_handles_japanese_and_surrogate_pairs() {
        let line = "let 🚀名前 = \"hi\";";
        // Byte offsets:
        // "let " = 4, "🚀" = 4 (8), "名" = 3 (11), "前" = 3 (14), " = " = 3 (17)
        // UTF-16 code units:
        // "let " = 4, "🚀" = 2 (6), "名" = 1 (7), "前" = 1 (8), " = " = 3 (11)
        assert_eq!(utf8_byte_to_utf16_col(line, 0), 0);
        assert_eq!(utf8_byte_to_utf16_col(line, 4), 4);
        assert_eq!(utf8_byte_to_utf16_col(line, 8), 6);
        assert_eq!(utf8_byte_to_utf16_col(line, 11), 7);
        assert_eq!(utf8_byte_to_utf16_col(line, 14), 8);
        assert_eq!(utf8_byte_to_utf16_col(line, 17), 11);
        assert_eq!(utf8_byte_to_utf16_col(line, 999), utf8_byte_to_utf16_col(line, line.len()));

        assert_eq!(utf16_col_to_utf8_byte(line, 0), 0);
        assert_eq!(utf16_col_to_utf8_byte(line, 4), 4);
        // Mid surrogate pair snaps back to emoji start.
        assert_eq!(utf16_col_to_utf8_byte(line, 5), 4);
        assert_eq!(utf16_col_to_utf8_byte(line, 6), 8);
        assert_eq!(utf16_col_to_utf8_byte(line, 7), 11);
        assert_eq!(utf16_col_to_utf8_byte(line, 8), 14);
        assert_eq!(utf16_col_to_utf8_byte(line, 11), 17);
        assert_eq!(utf16_col_to_utf8_byte(line, 999), line.len());

        // UTF-8 encoding clamps and snaps to char boundary.
        assert_eq!(byte_to_lsp_col(line, 6, PositionEncoding::Utf8), 4);
        assert_eq!(lsp_col_to_byte(line, 10, PositionEncoding::Utf8), 8);
    }

    #[test]
    fn file_uri_round_trips_for_unix_windows_and_wsl() {
        let unix_path = "/home/user/my project/日本語.rs";
        let uri = path_str_to_uri_on(unix_path, &Location::Native, HostOs::Unix).unwrap();
        assert_eq!(
            uri.as_str(),
            "file:///home/user/my%20project/%E6%97%A5%E6%9C%AC%E8%AA%9E.rs"
        );
        assert_eq!(
            uri_to_path_string_on(uri.as_str(), &Location::Native, HostOs::Unix).unwrap(),
            unix_path
        );

        let win_path = r"C:\Users\me\my repo\lib.rs";
        let win_uri = path_str_to_uri_on(win_path, &Location::Native, HostOs::Windows).unwrap();
        assert_eq!(win_uri.as_str(), "file:///C:/Users/me/my%20repo/lib.rs");
        assert_eq!(
            uri_to_path_string_on(win_uri.as_str(), &Location::Native, HostOs::Windows).unwrap(),
            win_path
        );
        // Percent-encoded drive colon (VS Code style).
        assert_eq!(
            uri_to_path_string_on("file:///c%3A/foo/bar%20baz.ts", &Location::Native, HostOs::Windows).unwrap(),
            r"C:\foo\bar baz.ts"
        );

        let wsl = Location::Wsl { distro: "Ubuntu".into() };
        let wsl_uri = path_str_to_uri_on(r"\\wsl.localhost\Ubuntu\home\me\app\main.rs", &wsl, HostOs::Windows).unwrap();
        assert_eq!(wsl_uri.as_str(), "file:///home/me/app/main.rs");
        assert_eq!(
            uri_to_path_string_on(wsl_uri.as_str(), &wsl, HostOs::Windows).unwrap(),
            r"\\wsl.localhost\Ubuntu\home\me\app\main.rs"
        );
        assert_eq!(
            uri_to_path_string_on(wsl_uri.as_str(), &wsl, HostOs::Unix).unwrap(),
            "/home/me/app/main.rs"
        );
        // /mnt/c maps back to C:\ on Windows host.
        assert_eq!(
            uri_to_path_string_on("file:///mnt/c/work/main.rs", &wsl, HostOs::Windows).unwrap(),
            r"C:\work\main.rs"
        );
    }

    #[test]
    fn capabilities_are_strictly_read_only() {
        let caps = client_capabilities();
        let td = caps.text_document.unwrap();
        assert!(td.definition.is_some());
        assert!(td.type_definition.is_some());
        assert!(td.implementation.is_some());
        assert!(td.references.is_some());
        assert!(td.hover.is_some());
        assert!(td.document_symbol.is_some());
        assert!(td.completion.is_none());
        assert!(td.semantic_tokens.is_none());
        assert!(td.code_action.is_none());
        assert!(td.publish_diagnostics.is_none());
        assert_eq!(
            caps.window.unwrap().work_done_progress,
            Some(true)
        );
        assert_eq!(
            caps.general.unwrap().position_encodings,
            Some(vec![PositionEncodingKind::UTF8, PositionEncodingKind::UTF16])
        );
    }
}
