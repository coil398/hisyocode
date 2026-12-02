//! 作業フォルダの内外を問わずファイルを開く。
//! HTML はタグを除いたテキスト。画像はアプリで表示し、PDF は外部ビューアに渡す。

use std::fs;
use std::path::{Path, PathBuf};

pub const MAX_BYTES: u64 = 1_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Html,
    Image,
    Pdf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextFile {
    pub path: PathBuf,
    pub text: String,
    pub kind: Kind,
}

pub fn is_image(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str())
        .is_some_and(|ext| is_image_extension(&ext.to_ascii_lowercase()))
}

fn is_image_extension(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico")
}

pub fn load(path: &Path) -> Result<TextFile, String> {
    load_limited(path, MAX_BYTES)
}

pub fn load_limited(path: &Path, max_bytes: u64) -> Result<TextFile, String> {
    if path.is_dir() {
        return Err("ファイルではありません".into());
    }
    let meta = fs::metadata(path).map_err(|_| "ファイルがありません".to_string())?;
    if !meta.is_file() {
        return Err("ファイルではありません".into());
    }
    if meta.len() > max_bytes {
        return Err("ファイルが大きすぎます".into());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "pdf" {
        return Ok(TextFile {
            path: path.to_path_buf(),
            text: format!("外部ビューアで開く: {}", path.display()),
            kind: Kind::Pdf,
        });
    }
    if is_image_extension(&ext) {
        return Ok(TextFile { path: path.to_path_buf(), text: String::new(), kind: Kind::Image });
    }
    let bytes = fs::read(path).map_err(|_| "ファイルが読めません".to_string())?;
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return Err("テキストとして開けません".into());
    }
    let raw = String::from_utf8(bytes).map_err(|_| "テキストとして開けません".to_string())?;
    if matches!(ext.as_str(), "html" | "htm") {
        return Ok(TextFile {
            path: path.to_path_buf(),
            text: sanitize_html(&raw),
            kind: Kind::Html,
        });
    }
    Ok(TextFile {
        path: path.to_path_buf(),
        text: raw,
        kind: Kind::Text,
    })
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
                if let Some(rel) = find_close(rest, close) {
                    i += rel;
                    continue;
                }
            }
        }
        if rest.starts_with("<!--") {
            if let Some(rel) = find_close(rest, "-->") {
                i += rel;
                continue;
            }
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
        if let Some(end) = rest.find(';') {
            let ent = &rest[..=end];
            let decoded = match ent {
                "&amp;" => "&",
                "&lt;" => "<",
                "&gt;" => ">",
                "&quot;" => "\"",
                "&apos;" | "&#39;" => "'",
                "&nbsp;" => " ",
                _ => "",
            };
            if decoded.is_empty() {
                out.push('&');
                rest = &rest[1..];
            } else {
                out.push_str(decoded);
                rest = &rest[end + 1..];
            }
        } else {
            out.push_str(rest);
            return out;
        }
    }
    out.push_str(rest);
    out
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
    if !path.exists() {
        return Err("ファイルがありません".into());
    }
    let bin = Some(chosen.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var("HISYOCODE_EDITOR").ok().map(|value| value.trim().to_string()))
        .filter(|value| !value.is_empty())
        .ok_or("エディタが設定されていません")?;
    let program = crate::provider_login::program_path(&bin).unwrap_or_else(|| PathBuf::from(&bin));
    match crate::sys::cmd(&program)
        .arg(path)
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
    fn sanitizes_html_and_drops_scripts() {
        let path = temp_file(
            "page.html",
            br#"<html><head><style>body{color:red}</style><script>alert(1)</script></head>
            <body><h1>Hello</h1><p>a &amp; b</p><script>document.cookie</script></body></html>"#,
        );
        let file = load(&path).unwrap();
        assert_eq!(file.kind, Kind::Html);
        assert_eq!(file.text, "Hello\na & b");
        assert!(!file.text.contains("alert"));
        assert!(!file.text.contains("cookie"));
        assert!(!file.text.contains("color:red"));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn pdf_is_marked_for_external_viewer_without_reading_bytes() {
        let path = temp_file("doc.pdf", b"%PDF-1.4\n\x00");
        let file = load(&path).unwrap();
        assert_eq!(file.kind, Kind::Pdf);
        assert!(file.text.contains("外部ビューア"));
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
}
