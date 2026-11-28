//! スクロールバックの保存と再接続時の復元。プロセス自体は復元しない。

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Terminal, TerminalBuffer};

const IO: &str = "terminal file";
const CORRUPT: &str = "corrupt terminal file";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedTerminal {
    pub version: u32,
    pub session_id: String,
    pub cwd: Option<PathBuf>,
    pub shell_id: Option<String>,
    pub lines: Vec<String>,
    #[serde(default)]
    pub truncated: bool,
}

fn sanitize_part(part: &str) -> String {
    part.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

pub fn persist_path(base: &Path, session_id: &str) -> PathBuf {
    let mut dir = base.join(".hisyocode").join("terminals");
    let mut parts: Vec<String> = session_id
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .map(sanitize_part)
        .filter(|part| !part.is_empty() && part != "." && part != "..")
        .collect();
    if parts.is_empty() {
        parts.push("default".to_string());
    }
    let last = parts.pop().unwrap();
    for part in parts {
        dir.push(part);
    }
    dir.join(format!("{last}.json"))
}

pub fn load(base: &Path, session_id: &str) -> Result<Option<SavedTerminal>, &'static str> {
    let path = persist_path(base, session_id);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(CORRUPT),
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let saved: SavedTerminal = serde_json::from_str(&raw).map_err(|_| CORRUPT)?;
    if saved.version != 1 {
        return Err(CORRUPT);
    }
    Ok(Some(saved))
}

pub fn save(base: &Path, saved: &SavedTerminal) -> Result<(), &'static str> {
    let path = persist_path(base, &saved.session_id);
    let Some(dir) = path.parent() else {
        return Err(IO);
    };
    if dir.exists() && !dir.is_dir() {
        return Err(IO);
    }
    fs::create_dir_all(dir).map_err(|_| IO)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let mut body = serde_json::to_vec_pretty(saved).map_err(|_| IO)?;
    body.push(b'\n');
    let tmp = dir.join(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("term")));
    {
        let mut file = File::create(&tmp).map_err(|_| IO)?;
        file.write_all(&body).map_err(|_| IO)?;
        file.sync_all().map_err(|_| IO)?;
    }
    fs::rename(&tmp, &path).map_err(|_| IO)
}

impl Terminal {
    pub fn from_saved(saved: SavedTerminal) -> Self {
        let mut buffer = TerminalBuffer::new();
        for line in &saved.lines {
            buffer.push_str(line);
            buffer.push_str("\n");
        }
        let mut term = Terminal::new(saved.session_id, saved.cwd);
        term.buffer = buffer;
        term.shell_id = saved.shell_id;
        // truncated flag: if saved said truncated, mark by pushing then we lose flag unless we set it.
        term.restore_truncated(saved.truncated);
        term
    }

    pub fn load_from(base: &Path, session_id: &str, cwd: Option<PathBuf>) -> Result<Self, String> {
        match load(base, session_id) {
            Ok(Some(mut saved)) => {
                if saved.cwd.is_none() {
                    saved.cwd = cwd;
                }
                Ok(Self::from_saved(saved))
            }
            Ok(None) => Ok(Self::new(session_id.to_string(), cwd)),
            Err(err) => Err(err.to_string()),
        }
    }

    pub fn saved(&self) -> SavedTerminal {
        let snap = self.snapshot();
        SavedTerminal {
            version: 1,
            session_id: snap.session_id,
            cwd: snap.cwd,
            shell_id: self.shell_id.clone(),
            lines: snap.lines,
            truncated: snap.truncated,
        }
    }

    pub fn save_to(&self, base: &Path) -> Result<(), String> {
        save(base, &self.saved()).map_err(|err| err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::MAX_LINES;

    fn tmp() -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|e| e.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("hisyocode-term-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_and_load_restores_lines_and_shell() {
        let base = tmp();
        let mut term = Terminal::new("s/one", Some(PathBuf::from("example")));
        term.shell_id = Some("bash".into());
        term.feed(b"hello\nworld");
        term.save_to(&base).unwrap();
        let loaded = Terminal::load_from(&base, "s/one", None).unwrap();
        let snap = loaded.snapshot();
        assert_eq!(snap.lines, vec!["hello", "world"]);
        assert_eq!(loaded.shell_id.as_deref(), Some("bash"));
        assert_eq!(snap.cwd.as_ref(), Some(&PathBuf::from("example")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_file_starts_empty() {
        let base = tmp();
        let loaded = Terminal::load_from(&base, "missing", Some(PathBuf::from("cwd"))).unwrap();
        assert!(loaded.snapshot().lines.is_empty());
        let _ = std::fs::remove_dir_all(&base);
        let _ = MAX_LINES;
    }

    #[test]
    fn persist_path_sanitizes_separators_colons_and_keeps_dots() {
        let base = std::path::Path::new("/tmp");
        assert_eq!(
            persist_path(base, "foo.bar")
                .file_name()
                .and_then(|n| n.to_str()),
            Some("foo.bar.json")
        );
        let special = persist_path(base, "a:b/c*d");
        let rendered = special.to_string_lossy();
        assert!(!rendered.contains(':'), "{rendered}");
        assert!(!rendered.contains('*'), "{rendered}");
        for fallback in ["", "../.."] {
            assert_eq!(
                persist_path(base, fallback)
                    .file_name()
                    .and_then(|n| n.to_str()),
                Some("default.json")
            );
        }
    }
}
