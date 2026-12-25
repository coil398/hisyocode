use std::path::{Path, PathBuf};

use hisyocode_core::agent::location::{
    to_location_path, unc_linux, windows_view, HostOs, Location, WslPathCfg,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Web(String),
    File { path: String, line: Option<usize> },
}

impl Target {
    pub(crate) fn parse(raw: &str, explicit: bool) -> Option<Self> {
        let scheme = raw.split_once("://");
        if let Some((scheme, rest)) = scheme {
            if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
                return (!rest.is_empty()
                    && !raw.chars().any(|c| c.is_whitespace() || c.is_control()))
                .then(|| Self::Web(raw.to_owned()));
            }
            if !scheme.eq_ignore_ascii_case("file") {
                return None;
            }
        }

        let path = if let Some((_, uri)) = scheme {
            if uri.starts_with('/') || drive_path(uri) {
                uri.to_owned()
            } else if let Some((host, tail)) = uri.split_once('/') {
                if host.eq_ignore_ascii_case("localhost") {
                    format!("/{tail}")
                } else if host.eq_ignore_ascii_case("wsl.localhost")
                    || host.eq_ignore_ascii_case("wsl$")
                {
                    format!("//{uri}")
                } else {
                    return None;
                }
            } else {
                return None;
            }
        } else {
            raw.to_owned()
        };
        let (path, line) = split_line(&path);
        if path.is_empty()
            || path.starts_with('#')
            || (path.contains(':') && !drive_path(path) && !path.starts_with('/'))
            || (!explicit && scheme.is_none() && !looks_like_path(path, line))
        {
            return None;
        }
        let path = if explicit || scheme.is_some() {
            percent_decode(path)?
        } else {
            path.to_owned()
        };
        let path = path
            .strip_prefix('/')
            .filter(|s| drive_path(s))
            .unwrap_or(&path);
        if path.chars().any(char::is_control) {
            return None;
        }
        Some(Self::File {
            path: path.into(),
            line,
        })
    }

    pub(crate) fn label(&self, authored: &str) -> String {
        match self {
            Self::Web(url) if authored.is_empty() => url.clone(),
            Self::Web(_) => authored.to_owned(),
            Self::File { path, line } => {
                let name = if drive_path(path) || unc_linux(path).is_some() {
                    path.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or(path)
                } else {
                    Path::new(path).file_name().and_then(|name| name.to_str()).unwrap_or(path)
                };
                with_line(name, *line)
            }
        }
    }

    pub(crate) fn tooltip(&self) -> String {
        match self {
            Self::Web(url) => url.clone(),
            Self::File { path, line } => with_line(path, *line),
        }
    }
}

fn with_line(path: &str, line: Option<usize>) -> String {
    line.map_or_else(|| path.to_owned(), |line| format!("{path}:{line}"))
}

fn split_line(path: &str) -> (&str, Option<usize>) {
    if let Some((base, anchor)) = path.rsplit_once('#') {
        let line = anchor
            .strip_prefix(['L', 'l'])
            .unwrap_or(anchor)
            .split('-')
            .next()
            .and_then(line_number);
        if line.is_some() {
            return (base, line);
        }
    }
    if let Some((base, last)) = path.rsplit_once(':') {
        if let Some(line) = line_number(last) {
            if let Some((base, first)) = base.rsplit_once(':') {
                if let Some(line) = line_number(first) {
                    return (base, Some(line));
                }
            }
            return (base, Some(line));
        }
    }
    (path, None)
}

fn line_number(text: &str) -> Option<usize> {
    text.parse::<usize>().ok().filter(|&line| line > 0)
}

fn drive_path(path: &str) -> bool {
    matches!(path.as_bytes(), [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic())
}

fn normalize_windows_prefix(path: String, host: HostOs) -> Result<(String, bool), String> {
    if host != HostOs::Windows {
        return Ok((path, false));
    }
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        Ok((format!(r"\\{unc}"), true))
    } else if let Some(path) = path.strip_prefix(r"\\?\") {
        if drive_path(path) {
            Ok((path.to_owned(), true))
        } else {
            Err("ファイルの場所を特定できません".into())
        }
    } else {
        Ok((path, false))
    }
}

fn looks_like_path(path: &str, line: Option<usize>) -> bool {
    if path.starts_with('.') && !path.starts_with("./") && !path.starts_with("../") {
        return false;
    }
    let filename = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let has_extension = filename.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty() && !ext.is_empty() && ext.chars().all(|ch| ch.is_ascii_alphanumeric())
    });
    // `/compact` is a slash command, not a root-level file.
    let slash_command = path.starts_with('/') && !path[1..].contains('/') && !has_extension;
    drive_path(path)
        || !slash_command && ["/", "~/", "./", "../", "\\\\"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
        || has_extension && (line.is_some() || path.contains(['/', '\\']))
}

fn percent_decode(text: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut bytes = text.bytes().peekable();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hi = (bytes.next()? as char).to_digit(16)?;
            let lo = (bytes.next()? as char).to_digit(16)?;
            decoded.push((hi * 16 + lo) as u8);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

pub(crate) fn resolve_file(
    path: &str,
    cwd: Option<&Path>,
    location: &Location,
    host: HostOs,
    home: Option<&Path>,
    unix_wsl: Option<&str>,
) -> Result<PathBuf, String> {
    let error = || "ファイルの場所を特定できません".to_owned();
    if host == HostOs::Unix
        && !drive_path(path)
        && !path.starts_with(r"\\")
        && !path.starts_with("//")
        && (path.starts_with('/') || path.starts_with("~/") || cwd.is_some_and(|cwd| {
            let cwd = cwd.to_string_lossy();
            !drive_path(&cwd) && unc_linux(&cwd).is_none()
        }))
    {
        // Unix resolves `..` after following a directory symlink.
        let path = if let Some(relative) = path.strip_prefix("~/") {
            home.ok_or_else(error)?.join(relative)
        } else if path.starts_with('/') {
            PathBuf::from(path)
        } else {
            cwd.ok_or_else(error)?.join(path)
        };
        if !path.to_string_lossy().starts_with('/') || path.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(error());
        }
        return Ok(path);
    }
    let path = if let Some(relative) = path.strip_prefix("~/") {
        if host == HostOs::Windows && matches!(location, Location::Wsl { .. }) {
            // A WSL session's home can be recovered from its Linux working directory.
            let cwd = cwd.ok_or_else(error)?.to_string_lossy();
            let linux = unc_linux(&cwd).map_or_else(|| cwd.into_owned(), |(_, linux)| linux);
            let mut parts = linux.trim_start_matches('/').split('/');
            let base = match (parts.next(), parts.next()) {
                (Some("home"), Some(user)) if !user.is_empty() => format!("/home/{user}"),
                (Some("root"), _) => "/root".into(),
                _ => return Err(error()),
            };
            format!("{base}/{relative}")
        } else {
            home.ok_or_else(error)?
                .join(relative)
                .to_string_lossy()
                .into_owned()
        }
    } else if drive_path(path) || path.starts_with(['/', '\\']) {
        path.to_owned()
    } else {
        let cwd = cwd.ok_or_else(error)?.to_string_lossy();
        format!("{}/{path}", cwd.trim_end_matches(['/', '\\']))
    };
    let (path, verbatim) = normalize_windows_prefix(path, host)?;
    let cfg = WslPathCfg::default();
    let path = match (host, location) {
        (HostOs::Windows, Location::Wsl { distro }) if unc_linux(&path).is_none() => {
            to_location_path(&path, location, host, &cfg)
                .and_then(|linux| windows_view(&linux, distro))
        }
        (HostOs::Unix, _) if drive_path(&path) || unc_linux(&path).is_some() => {
            let location = Location::Wsl {
                distro: unix_wsl.ok_or_else(error)?.to_owned(),
            };
            to_location_path(&path, &location, host, &cfg)
        }
        _ => to_location_path(&path, &Location::Native, host, &cfg),
    }
    .map_err(|_| error())?;
    let path = if verbatim && host == HostOs::Windows && matches!(location, Location::Native) {
        if let Some(drive) = path.strip_prefix("\\\\") {
            format!(r"\\?\UNC\{drive}")
        } else {
            format!(r"\\?\{path}")
        }
    } else {
        path
    };
    Ok(PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_labels_use_the_filename_and_line() {
        for (url, path, line) in [
            ("file:///home/me/a%20b.rs#L38-L42", "/home/me/a b.rs", 38),
            ("file://localhost/home/me/a.rs:10:3", "/home/me/a.rs", 10),
            ("file:///C:/repo/a.rs:7", "C:/repo/a.rs", 7),
            ("src/a.rs:42", "src/a.rs", 42),
        ] {
            let target = Target::parse(url, true).unwrap();
            assert_eq!(
                target,
                Target::File {
                    path: path.into(),
                    line: Some(line)
                }
            );
            assert_eq!(
                target.label("説明"),
                with_line(path.rsplit('/').next().unwrap(), Some(line))
            );
            assert_eq!(target.tooltip(), with_line(path, Some(line)));
        }
        assert!(Target::parse("/compact", false).is_none());
        assert!(Target::parse("/tmp/a", false).is_some());
        assert!(Target::parse("javascript:alert(1)", true).is_none());
        assert!(Target::parse("file://another-host/a.rs", true).is_none());
        assert!(Target::parse("file:///tmp/%00", true).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn unix_preview_resolves_parent_after_the_symlink() {
        use std::{fs, os::unix::fs::symlink};
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("repo");
        let outside = temp.path().join("outside");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir_all(outside.join("nested")).unwrap();
        symlink(outside.join("nested"), cwd.join("link")).unwrap();
        fs::write(cwd.join(r"a\b.txt"), "lexical path").unwrap();
        fs::write(outside.join(r"a\b.txt"), "real path").unwrap();
        let target = Target::parse(r"./link/../a\b.txt:1", true).unwrap();
        assert_eq!(target.label(""), r"a\b.txt:1");
        let Target::File { path, .. } = target else { panic!() };
        let resolved = resolve_file(&path, Some(&cwd), &Location::Native, HostOs::Unix, None, None).unwrap();
        let canonical = resolved.canonicalize().unwrap();
        assert_eq!(canonical, outside.canonicalize().unwrap().join(r"a\b.txt"));
        assert_eq!(hisyocode_core::text::file_view::load(&canonical).unwrap().text, "real path");
        assert!(hisyocode_core::text::file_view::load_limited(&canonical, 1).is_err());
    }

    #[test]
    fn resolves_relative_native_and_wsl_paths() {
        let wsl = Location::Wsl {
            distro: "Ubuntu".into(),
        };
        let native = Location::Native;
        for (path, cwd, location, host, unix_wsl, expected) in [
            (
                "../b.rs",
                Some("/a/src"),
                &native,
                HostOs::Unix,
                None,
                "/a/src/../b.rs",
            ),
            (
                "./b.rs",
                Some(r"C:\a"),
                &native,
                HostOs::Windows,
                None,
                r"C:\a\b.rs",
            ),
            (
                "src/b.rs",
                Some("/home/me/a"),
                &wsl,
                HostOs::Windows,
                None,
                r"\\wsl.localhost\Ubuntu\home\me\a\src\b.rs",
            ),
            ("/mnt/c/a.rs", None, &wsl, HostOs::Windows, None, r"C:\a.rs"),
            (
                r"C:\a.rs",
                None,
                &native,
                HostOs::Unix,
                Some("Ubuntu"),
                "/mnt/c/a.rs",
            ),
            (
                r"\\wsl$\Ubuntu\home\me\a.rs",
                None,
                &native,
                HostOs::Unix,
                Some("Ubuntu"),
                "/home/me/a.rs",
            ),
        ] {
            assert_eq!(
                resolve_file(path, cwd.map(Path::new), location, host, None, unix_wsl).unwrap(),
                PathBuf::from(expected)
            );
        }
        assert!(resolve_file("a.rs", None, &native, HostOs::Unix, None, None).is_err());
    }

    #[test]
    fn resolves_relative_windows_paths_from_an_extended_length_cwd() {
        let cwd = Path::new(r"\\?\C:\Users\me\tmp");
        assert_eq!(
            resolve_file(
                "./source.rs",
                Some(cwd),
                &Location::Native,
                HostOs::Windows,
                None,
                None,
            )
            .unwrap(),
            PathBuf::from(r"\\?\C:\Users\me\tmp\source.rs")
        );
        assert!(resolve_file(
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\secret.txt",
            None,
            &Location::Native,
            HostOs::Windows,
            None,
            None,
        )
        .is_err());
    }
}
