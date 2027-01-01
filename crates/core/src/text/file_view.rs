//! 作業フォルダの内外を問わずファイルを開く。

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

mod archive;
pub use archive::Archive;
mod html;
pub use html::{HtmlBlock, HtmlBlockKind, HtmlCell, html_blocks};
mod pdf;
pub use pdf::{PDF_PAGES, PdfPage, pdf_pages};

pub const MAX_BYTES: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Html,
    Table,
    Archive,
    Image,
    Pdf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextFile {
    pub path: PathBuf,
    pub text: String,
    pub kind: Kind,
    pub raw_text: Option<String>,
}

impl TextFile {
    pub fn from_source(path: PathBuf, kind: Kind, source: String) -> Self {
        let (text, raw_text) = if kind == Kind::Html {
            (sanitize_html(&source), Some(source))
        } else {
            (source, None)
        };
        Self { path, text, kind, raw_text }
    }

    pub fn source_text(&self) -> &str {
        self.raw_text.as_deref().unwrap_or(&self.text)
    }
}

pub fn is_image(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str())
        .is_some_and(|ext| is_image_extension(&ext.to_ascii_lowercase()))
}

fn is_image_extension(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico")
}

pub fn load(path: &Path) -> Result<TextFile, String> {
    let limit = if matches!(kind_for(path), Kind::Pdf | Kind::Image) { u64::MAX } else { MAX_BYTES };
    load_limited(path, limit)
}

pub fn load_limited(path: &Path, max_bytes: u64) -> Result<TextFile, String> {
    let meta = fs::metadata(path).map_err(|_| "ファイルがありません".to_string())?;
    if !meta.is_file() {
        return Err("ファイルではありません".into());
    }
    if meta.len() > max_bytes {
        return Err("ファイルが大きすぎます".into());
    }
    let kind = kind_for(path);
    let text = if kind.editable() {
        decode_text(read_limited(path, max_bytes)?)?
    } else {
        String::new()
    };
    Ok(TextFile::from_source(path.to_owned(), kind, text))
}

pub fn kind_for(path: &Path) -> Kind {
    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    match ext.to_ascii_lowercase().as_str() {
        "html" | "htm" => Kind::Html,
        "csv" | "tsv" => Kind::Table,
        "zip" => Kind::Archive,
        "pdf" => Kind::Pdf,
        ext if is_image_extension(ext) => Kind::Image,
        _ => Kind::Text,
    }
}

fn opens_in_default_app(path: &Path) -> bool {
    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    matches!(ext.to_ascii_lowercase().as_str(),
        "m4a" | "mp3" | "wav" | "aac" | "flac" | "ogg" | "oga" | "opus" | "aif" | "aiff"
        | "mp4" | "m4v" | "mov" | "webm" | "mkv" | "avi"
        | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp"
        | "pages" | "numbers" | "epub" | "heic" | "heif" | "tif" | "tiff" | "avif")
}

pub fn needs_external(path: &Path) -> bool {
    if kind_for(path) != Kind::Text {
        return false;
    }
    let mut bytes = Vec::new();
    let Ok(file) = fs::File::open(path) else { return false };
    if file.take(8192).read_to_end(&mut bytes).is_err() {
        return false;
    }
    opens_in_default_app(path) || bytes.contains(&0)
}

impl Kind {
    pub fn editable(self) -> bool {
        matches!(self, Self::Text | Self::Table | Self::Html)
    }
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    fs::File::open(path).and_then(|file| file.take(limit.saturating_add(1)).read_to_end(&mut bytes))
        .map_err(|_| "ファイルが読めません".to_string())?;
    if bytes.len() as u64 > limit {
        return Err("ファイルが大きすぎます".into());
    }
    Ok(bytes)
}

pub fn decode_text(bytes: Vec<u8>) -> Result<String, String> {
    if bytes.contains(&0) {
        return Err("テキストとして開けません".into());
    }
    String::from_utf8(bytes).map_err(|_| "テキストとして開けません".to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveError {
    Conflict,
    TooLarge,
    Failed,
}

impl SaveError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Conflict => "ファイルが外部で変わったため保存できませんでした",
            Self::TooLarge => "ファイルが大きすぎるため保存できませんでした",
            Self::Failed => "ファイルを保存できませんでした",
        }
    }
}

/// Replace the local file only while its bytes still match the opened version.
pub fn save_text(path: &Path, baseline: &str, text: &str) -> Result<(), SaveError> {
    save_text_before_rename(&crate::sys::home_dir(), path, baseline, text, || {})
}

fn path_key(path: &Path) -> String {
    use sha2::{Digest, Sha256};

    format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))
}

fn save_text_before_rename(
    home: &Path,
    path: &Path,
    baseline: &str,
    text: &str,
    before_rename: impl FnOnce(),
) -> Result<(), SaveError> {
    if !kind_for(path).editable() || text.contains('\0') {
        return Err(SaveError::Failed);
    }
    if text.len() as u64 > MAX_BYTES {
        return Err(SaveError::TooLarge);
    }
    let identity = path.canonicalize().map_err(|_| SaveError::Conflict)?;
    let lease_dir = home.join(".hisyocode/file-save-leases");
    crate::events::ensure_dir(&lease_dir).map_err(|_| SaveError::Failed)?;
    let lease = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(lease_dir.join(format!("{}.lease", path_key(&identity))))
        .map_err(|_| SaveError::Failed)?;
    lease.lock().map_err(|_| SaveError::Failed)?;

    let current = || -> Result<fs::Metadata, SaveError> {
        let metadata = fs::symlink_metadata(path).map_err(|_| SaveError::Conflict)?;
        if !metadata.is_file() || metadata.len() != baseline.len() as u64 {
            return Err(SaveError::Conflict);
        }
        let bytes = read_limited(path, baseline.len() as u64).map_err(|_| SaveError::Conflict)?;
        if bytes != baseline.as_bytes() {
            return Err(SaveError::Conflict);
        }
        Ok(metadata)
    };
    let metadata = current()?;
    if metadata.permissions().readonly() {
        return Err(SaveError::Failed);
    }
    if text == baseline {
        return Ok(());
    }
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut pending = tempfile::NamedTempFile::new_in(parent).map_err(|_| SaveError::Failed)?;
    (|| -> io::Result<()> {
        pending.write_all(text.as_bytes())?;
        pending.as_file().set_permissions(metadata.permissions())?;
        pending.as_file().sync_all()
    })().map_err(|_| SaveError::Failed)?;
    before_rename();
    current()?;
    pending.persist(path).map_err(|_| SaveError::Failed)?;
    Ok(())
}

/// A file draft retains the original bytes used for conflict detection.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub struct FileDraft {
    pub original: String,
    pub text: String,
}

impl FileDraft {
    fn path(home: &Path, scope: &str, file: &Path) -> PathBuf {
        home.join(".hisyocode/file-drafts")
            .join(path_key(Path::new(scope)))
            .join(format!("{}.json", path_key(file)))
    }

    pub fn load(home: &Path, scope: &str, file: &Path) -> Result<Option<Self>, String> {
        match fs::read(Self::path(home, scope, file)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|error| error.to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    pub fn store(home: &Path, scope: &str, file: &Path, draft: Option<&Self>) -> Result<(), String> {
        let dest = Self::path(home, scope, file);
        if let Some(draft) = draft {
            let dir = dest.parent().expect("file draft directory");
            crate::events::ensure_dir(dir).map_err(str::to_owned)?;
            let bytes = serde_json::to_vec(draft).map_err(|error| error.to_string())?;
            crate::events::save_atomic(dir, &dest, &bytes).map_err(str::to_owned)
        } else {
            match fs::remove_file(dest) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.to_string()),
            }
        }
    }
}

const TABLE_ROWS: usize = 500;
const TABLE_COLUMNS: usize = 32;

#[derive(Debug)]
pub struct Table {
    pub header: TableRow,
    pub rows: Vec<TableRow>,
    pub truncated: bool,
}

#[derive(Debug, Default)]
pub struct TableRow {
    pub line: usize,
    pub cells: Vec<String>,
    pub source_range: std::ops::Range<usize>,
}

impl Table {
    pub fn parse(path: &Path, source: &str) -> Result<Self, &'static str> {
        let tab = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("tsv"));
        let delimiter = if tab { '\t' } else { ',' };
        let invalid = "表を読み取れませんでした";
        let mut table = Self { header: TableRow::default(), rows: Vec::new(), truncated: false };
        let mut row = TableRow { line: 1, ..TableRow::default() };
        let mut cell = String::new();
        let mut line = 1;
        let mut quoted = false;
        let mut closed = false;
        let mut chars = source.char_indices().peekable();
        if source.starts_with('\u{feff}') {
            chars.next();
            row.source_range.start = '\u{feff}'.len_utf8();
        }
        while let Some((offset, ch)) = chars.next() {
            if quoted {
                match ch {
                    '"' if chars.next_if(|(_, next)| *next == '"').is_some() => cell.push('"'),
                    '"' => { quoted = false; closed = true; }
                    '\n' => { cell.push(ch); line += 1; }
                    _ => cell.push(ch),
                }
            } else if ch == delimiter || matches!(ch, '\r' | '\n') {
                table.push_cell(&mut row, &mut cell);
                closed = false;
                if ch != delimiter {
                    if ch == '\r' {
                        chars.next_if(|(_, next)| *next == '\n');
                    }
                    row.source_range.end = offset;
                    line += 1;
                    let next = chars.peek().map_or(source.len(), |(offset, _)| *offset);
                    if !table.push_row(std::mem::replace(&mut row, TableRow {
                        line, source_range: next..next, cells: Vec::new(),
                    })) {
                        return Ok(table);
                    }
                }
            } else if !closed && ch == '"' && cell.is_empty() {
                quoted = true;
            } else if closed || ch == '"' {
                return Err(invalid);
            } else {
                cell.push(ch);
            }
        }
        if quoted { return Err(invalid); }
        if !cell.is_empty() || !row.cells.is_empty() || closed {
            table.push_cell(&mut row, &mut cell);
            row.source_range.end = source.len();
            table.push_row(row);
        }
        Ok(table)
    }

    fn push_cell(&mut self, row: &mut TableRow, cell: &mut String) {
        if row.cells.len() < TABLE_COLUMNS {
            row.cells.push(std::mem::take(cell));
        } else {
            self.truncated = true;
            cell.clear();
        }
    }

    fn push_row(&mut self, row: TableRow) -> bool {
        if self.header.line == 0 {
            self.header = row;
        } else if self.rows.len() < TABLE_ROWS {
            self.rows.push(row);
        } else {
            self.truncated = true;
            return false;
        }
        true
    }
}

pub fn sanitize_html(raw: &str) -> String {
    let without_blocks = strip_blocks(raw);
    let mut out = String::new();
    let mut chars = without_blocks.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '<' {
            let mut tag = String::new();
            while let Some(next) = chars.next() {
                if next == '>' {
                    break;
                }
                tag.push(next);
            }
            let name = tag
                .trim()
                .trim_start_matches('/')
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(name.as_str(), "br" | "p" | "div" | "tr" | "li" | "h1" | "h2" | "h3" | "hr") {
                out.push('\n');
            }
            continue;
        }
        out.push(ch);
    }
    decode_entities(&out)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_blocks(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let mut out = String::new();
    let mut i = 0;
    while i < raw.len() {
        let rest = &lower[i..];
        if let Some((open_len, close)) = starts_block(rest) {
            if rest.as_bytes().get(open_len).map(|b| b.is_ascii_whitespace() || *b == b'>').unwrap_or(false)
            {
                let Some(rel) = find_close(rest, close) else { break };
                i += rel;
                continue;
            }
        }
        if rest.starts_with("<!--") {
            let Some(rel) = find_close(rest, "-->") else { break };
            i += rel;
            continue;
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn starts_block(low: &str) -> Option<(usize, &'static str)> {
    for (open, close) in [
        ("<script", "</script>"),
        ("<style", "</style>"),
        ("<noscript", "</noscript>"),
        ("<iframe", "</iframe>"),
    ] {
        if low.starts_with(open) {
            return Some((open.len(), close));
        }
    }
    None
}

fn find_close(low: &str, close: &str) -> Option<usize> {
    low.find(close).map(|pos| pos + close.len())
}

fn decode_entities(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let decoded = rest.as_bytes().iter().take(16).position(|&b| b == b';')
            .and_then(|end| {
                let ent = rest.get(1..end)?;
                let ch = match ent {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    "nbsp" => ' ',
                    _ => {
                        let number = ent.strip_prefix('#')?;
                        let value = if let Some(hex) = number.strip_prefix(['x', 'X']) {
                            u32::from_str_radix(hex, 16).ok()?
                        } else {
                            number.parse().ok()?
                        };
                        char::from_u32(value)?
                    }
                };
                Some((ch, end))
            });
        if let Some((ch, end)) = decoded {
            out.push(ch);
            rest = &rest[end + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

pub fn html_file_url(path: &Path) -> Result<url::Url, String> {
    url::Url::from_file_path(path).map_err(|_| "ブラウザで開けませんでした".to_string())
}

pub fn open_html_in_browser(path: &Path) -> Result<(), String> {
    let url = html_file_url(path)?;
    crate::sys::open_url(url.as_str()).map_err(|error| format!("ブラウザで開けませんでした: {error}"))
}

pub fn open_outside(path: &Path) -> Result<(), String> {
    if opens_in_default_app(path) {
        #[cfg(target_os = "macos")]
        let opened = crate::sys::opener(path.as_os_str())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        #[cfg(not(target_os = "macos"))]
        let opened = open_external(path).is_ok();
        if opened {
            return Ok(());
        }
    }
    // 不明なバイナリは実行ファイルの可能性があるため、場所だけ表示する。
    crate::sys::reveal(path)
}

/// PDF を OS のビューアで開く。認証ファイルは読まない。
pub fn open_external(path: &Path) -> Result<String, String> {
    if !path.is_file() {
        return Err("ファイルがありません".into());
    }
    let opened = format!("外部ビューアで開きました: {}", path.display());
    let mut cmd = if let Some(bin) = std::env::var_os("HISYOCODE_OPEN") {
        let mut cmd = crate::sys::cmd(bin);
        cmd.arg(path);
        cmd
    } else {
        #[cfg(unix)]
        {
            crate::sys::opener(path.as_os_str())
        }
        #[cfg(windows)]
        {
            crate::sys::open_path(path)?;
            return Ok(opened);
        }
    };
    match cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err("外部ビューアがありません".into()),
        Err(err) => Err(err.to_string()),
        Ok(_) => Ok(opened),
    }
}


/// 選んだエディタで開く。選んでいなければ `HISYOCODE_EDITOR` を使う。
pub fn open_in_editor(path: &Path, chosen: &str) -> Result<String, String> {
    open_in_editor_at(path, None, None, chosen)
}

/// 選んだエディタで指定した行・列を開く。選んでいなければ `HISYOCODE_EDITOR` を使う。
pub fn open_in_editor_at(
    path: &Path,
    line: Option<usize>,
    col: Option<usize>,
    chosen: &str,
) -> Result<String, String> {
    if !path.exists() {
        return Err("ファイルがありません".into());
    }
    let bin = Some(chosen.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var("HISYOCODE_EDITOR").ok().map(|value| value.trim().to_string()))
        .filter(|value| !value.is_empty())
        .ok_or("エディタが設定されていません")?;
    let program = crate::providers::provider_login::program_path(&bin).unwrap_or_else(|| PathBuf::from(&bin));
    let args = editor_args(&bin, path, line, col);
    match crate::sys::cmd(&program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err("エディタがありません".into()),
        Err(err) => Err(err.to_string()),
        Ok(_) => Ok(format!("エディタで開きました: {}", path.display())),
    }
}

fn editor_basename(program: &str) -> String {
    let base = program
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(program)
        .to_ascii_lowercase();
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".cmd"))
        .unwrap_or(&base)
        .to_owned()
}

fn format_path_location(path: &Path, line: usize, col: Option<usize>) -> std::ffi::OsString {
    match col.filter(|&c| c > 0) {
        Some(col) => format!("{}:{line}:{col}", path.display()).into(),
        None => format!("{}:{line}", path.display()).into(),
    }
}

fn editor_args(
    program: &str,
    path: &Path,
    line: Option<usize>,
    col: Option<usize>,
) -> Vec<std::ffi::OsString> {
    let Some(line) = line.filter(|&l| l > 0) else {
        return vec![path.as_os_str().to_owned()];
    };
    match editor_basename(program).as_str() {
        "nvim" | "vim" | "vi" | "gvim" | "mvim" => {
            vec![format!("+{line}").into(), path.as_os_str().to_owned()]
        }
        "code" | "code-insiders" | "codium" | "cursor" | "windsurf" | "antigravity" => {
            vec!["--goto".into(), format_path_location(path, line, col)]
        }
        "zed" => vec![format_path_location(path, line, col)],
        _ => vec![path.as_os_str().to_owned()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, body: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-fview-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::write(&path, body).unwrap();
        path
    }

    #[cfg(windows)]
    #[test]
    fn opens_a_cmd_editor_found_through_pathext() {
        let dir = std::env::temp_dir().join(format!("hisyocode-editor-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("fake-editor.cmd"), "@exit /b 0\r\n").unwrap();
        let file = temp_file("open.txt", b"x");
        let original = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![dir.clone()];
        paths.extend(std::env::split_paths(&original));
        std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
        let result = open_in_editor(&file, "fake-editor");
        std::env::set_var("PATH", original);
        assert!(result.is_ok(), "{result:?}");
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_file(&file);
    }

    #[test]
    fn loads_utf8_outside_any_workspace() {
        let path = temp_file("note.txt", "hello 外".as_bytes());
        let file = load(&path).unwrap();
        assert_eq!(file.text, "hello 外");
        assert_eq!(file.kind, Kind::Text);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn routes_external_files_without_changing_preview_kinds() {
        let audio = temp_file("audio.M4A", b"audio");
        let binary = temp_file("binary.dat", b"\0binary");
        fs::OpenOptions::new().write(true).open(&binary).unwrap().set_len(MAX_BYTES + 1).unwrap();
        assert!(needs_external(&audio));
        assert!(needs_external(&binary));
        for name in ["note.txt", "code.ts", "document.pdf", "image.png", "server.key"] {
            let path = temp_file(name, b"text");
            assert!(!needs_external(&path), "{}", path.display());
            fs::remove_file(path).unwrap();
        }
        fs::remove_file(audio).unwrap();
        fs::remove_file(binary).unwrap();
    }

    #[test]
    fn rejects_missing_dir_binary_and_huge() {
        assert_eq!(load(Path::new("/tmp/example-missing-hisyocode-file")).unwrap_err(), "ファイルがありません");
        assert_eq!(load(&std::env::temp_dir()).unwrap_err(), "ファイルではありません");
        let bin = temp_file("bin.dat", b"\x00\x01");
        assert_eq!(load(&bin).unwrap_err(), "テキストとして開けません");
        let huge = temp_file("huge.txt", b"ok");
        assert_eq!(load_limited(&huge, 1).unwrap_err(), "ファイルが大きすぎます");
        let _ = fs::remove_file(&bin);
        let _ = fs::remove_file(&huge);
    }

    #[test]
    fn loads_images_larger_than_the_text_limit() {
        let image = temp_file("large.png", b"");
        let text = temp_file("large.txt", b"");
        fs::OpenOptions::new().write(true).open(&image).unwrap().set_len(MAX_BYTES + 1).unwrap();
        fs::OpenOptions::new().write(true).open(&text).unwrap().set_len(MAX_BYTES + 1).unwrap();

        let loaded = load(&image).unwrap();
        assert_eq!(loaded.kind, Kind::Image);
        assert_eq!(load(&text).unwrap_err(), "ファイルが大きすぎます");

        let _ = fs::remove_file(&image);
        let _ = fs::remove_file(&text);
    }

    #[test]
    fn sanitizes_html_and_drops_scripts() {
        let path = temp_file(
            "page.html",
            br#"<html><head><style>body{color:red}</style><script>alert(1)</script></head>
            <body><h1>Hello</h1><p>a &amp; b</p><script>document.cookie</script></body></html>"#,
        );
        let file = load(&path).unwrap();
        assert_eq!(file.kind, Kind::Html);
        assert!(file.source_text().contains("<h1>Hello</h1>"));
        assert_eq!(file.text, "Hello\na & b");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn parses_csv_and_tsv_with_quoted_fields_and_tracks_source_lines() {
        let csv = Table::parse(Path::new("report.CSV"), "\u{feff}Name,Value,Note\r\n\"a,b\",\"first\r\nsecond\",\"a\"\"b\"\r\nlast,,").unwrap();
        assert_eq!(csv.header.cells, ["Name", "Value", "Note"]);
        assert_eq!(csv.rows[0].cells, ["a,b", "first\r\nsecond", "a\"b"]);
        assert_eq!(csv.rows[0].line, 2);
        assert_eq!(csv.rows[1].line, 4);
        assert_eq!(csv.rows[1].cells, ["last", "", ""]);
        assert!(!csv.truncated);

        let tsv = Table::parse(Path::new("report.tsv"), "kind\tvalue\nquote\t\"x\ty\"\n").unwrap();
        assert_eq!(tsv.header.cells, ["kind", "value"]);
        assert_eq!(tsv.rows[0].cells, ["quote", "x\ty"]);
        assert!(Table::parse(Path::new("report.csv"), "a,b\n\"open").is_err());

        let mut large = "field,".repeat(TABLE_COLUMNS + 1);
        large.push_str(&"value\n".repeat(TABLE_ROWS + 2));
        let table = Table::parse(Path::new("report.csv"), &large).unwrap();
        assert_eq!(table.header.cells.len(), TABLE_COLUMNS);
        assert_eq!(table.rows.len(), TABLE_ROWS);
        assert!(table.truncated);
    }

    #[test]
    fn extracts_html_document_structure() {
        use HtmlBlockKind::*;
        let html = r#"<head><title>Hidden</title></head><h2>Title</h2>
            <p>Text &amp; <a title="1 > 0" href="/guide">guide</a>.</p>
            <ul><li>Item &#x2605;</li></ul><table><tr><th>Year</th><td>2026</td></tr></table>
            <script>ignored()</script><style>ignore</style><!-- hidden -->"#;
        let blocks = html_blocks(html);
        assert_eq!(blocks.iter().map(|block| block.kind).collect::<Vec<_>>(),
            [Heading(2), Paragraph, Item, TableRow]);
        assert_eq!(blocks[0].text, "Title");
        assert_eq!(blocks[1].text, "Text & guide (/guide).");
        assert_eq!(blocks[2].text, "Item ★");
        assert_eq!(blocks[3].cells.iter().map(|cell| (cell.text.as_str(), cell.header)).collect::<Vec<_>>(),
            [("Year", true), ("2026", false)]);
        assert_eq!(html_blocks("<p>Shown</p><script>hidden").len(), 1);
    }

    #[test]
    fn safely_saves_and_protects_same_length_external_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.html");
        fs::write(&path, "<h1>A</h1>\r\n").unwrap();
        let file = load(&path).unwrap();
        save_text_before_rename(dir.path(), &path, file.source_text(), "<h1>B</h1>\r\n", || {}).unwrap();
        assert_eq!(load(&path).unwrap().source_text(), "<h1>B</h1>\r\n");

        fs::write(&path, "<h1>C</h1>\r\n").unwrap();
        assert_eq!(save_text_before_rename(dir.path(), &path, "<h1>B</h1>\r\n", "draft", || {}), Err(SaveError::Conflict));
        assert_eq!(fs::read_to_string(&path).unwrap(), "<h1>C</h1>\r\n");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn save_rechecks_after_sync_and_discards_temporary_file_on_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.csv");
        fs::write(&path, "old").unwrap();
        let result = save_text_before_rename(dir.path(), &path, "old", "new", || {
            fs::write(&path, "ext").unwrap();
        });
        assert_eq!(result, Err(SaveError::Conflict));
        assert_eq!(fs::read(&path).unwrap(), b"ext");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn pdf_is_marked_for_external_viewer_without_reading_bytes() {
        let path = temp_file("doc.pdf", b"%PDF-1.4\n\x00");
        let file = load(&path).unwrap();
        assert_eq!(file.kind, Kind::Pdf);
        assert!(file.text.is_empty());
        let prev = std::env::var_os("HISYOCODE_OPEN");
        unsafe { std::env::set_var("HISYOCODE_OPEN", "/tmp/hisyocode-missing-open") };
        let err = open_external(&path).unwrap_err();
        assert_eq!(err, "外部ビューアがありません");
        match prev {
            Some(value) => unsafe { std::env::set_var("HISYOCODE_OPEN", value) },
            None => unsafe { std::env::remove_var("HISYOCODE_OPEN") },
        }
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn editor_args_format_line_and_column_per_editor() {
        let p = Path::new("/tmp/src/main.rs");
        let s = |v: Vec<std::ffi::OsString>| {
            v.into_iter().map(|x| x.to_string_lossy().into_owned()).collect::<Vec<_>>()
        };
        for bin in ["nvim", "/usr/bin/vim", "vi", "gvim", "mvim", r"C:\tools\NVIM.EXE"] {
            assert_eq!(s(editor_args(bin, p, Some(42), Some(7))), vec!["+42", "/tmp/src/main.rs"]);
            assert_eq!(s(editor_args(bin, p, None, Some(7))), vec!["/tmp/src/main.rs"]);
        }
        for bin in [
            "code",
            "code-insiders",
            "codium",
            "cursor",
            "windsurf",
            "antigravity",
            r"C:\Users\me\Code.cmd",
        ] {
            assert_eq!(
                s(editor_args(bin, p, Some(12), Some(3))),
                vec!["--goto", "/tmp/src/main.rs:12:3"]
            );
            assert_eq!(
                s(editor_args(bin, p, Some(12), None)),
                vec!["--goto", "/tmp/src/main.rs:12"]
            );
            assert_eq!(s(editor_args(bin, p, Some(0), Some(3))), vec!["/tmp/src/main.rs"]);
        }
        assert_eq!(s(editor_args("zed", p, Some(9), Some(4))), vec!["/tmp/src/main.rs:9:4"]);
        assert_eq!(s(editor_args("zed", p, Some(9), None)), vec!["/tmp/src/main.rs:9"]);
        assert_eq!(s(editor_args("subl", p, Some(9), Some(4))), vec!["/tmp/src/main.rs"]);
    }
}
