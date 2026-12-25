//! プロバイダー実行ファイルの場所と版を調べる。所有インストーラーではない。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub id: String,
    pub program: String,
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    /// Windows ホストから WSL ディストロの中で見つかったとき、その名前。
    pub wsl_distro: Option<String>,
    /// このアプリはインストーラーを持たない。常に false。
    pub owned_installer: bool,
}

pub fn known() -> &'static [(&'static str, &'static str)] {
    &[
        ("codex", "codex"),
        ("claude", "claude"),
        ("agy", "agy"),
        ("opencode", "opencode"),
        ("grok", "grok"),
        ("sakana", "sakana"),
    ]
}

pub fn probe_all() -> Vec<Probe> {
    known()
        .iter()
        .map(|(id, program)| probe(id, program))
        .collect()
}

pub fn probe(id: &str, program: &str) -> Probe {
    if let Some(path) = resolve(program) {
        let version = cached_version(&path, &[], || version_of(&path).ok_or_else(String::new)).ok();
        return Probe {
            id: id.to_string(),
            program: program.to_string(),
            path: Some(path),
            version,
            wsl_distro: None,
            owned_installer: false,
        };
    }
    if let Some(found) = crate::agent::location::find_program_in_wsl(program) {
        return Probe {
            id: id.to_string(),
            program: program.to_string(),
            path: Some(PathBuf::from(&found.linux_path)),
            version: Some(found.availability_version()),
            wsl_distro: Some(found.distro),
            owned_installer: false,
        };
    }
    Probe {
        id: id.to_string(),
        program: program.to_string(),
        path: None,
        version: None,
        wsl_distro: None,
        owned_installer: false,
    }
}

pub fn summary(probes: &[Probe]) -> String {
    if probes.is_empty() {
        return "プロバイダーは未検出".into();
    }
    probes
        .iter()
        .map(|item| {
            let ver = item.version.as_deref().unwrap_or("—");
            let place = match (&item.wsl_distro, &item.path) {
                (Some(distro), Some(path)) => format!("wsl:{distro} {}", path.display()),
                (_, Some(path)) => path.display().to_string(),
                _ => "見つかりません".into(),
            };
            format!(
                "{}: {}（{}、手動導入）",
                item.id, ver, place
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn resolve(program: &str) -> Option<PathBuf> {
    if program.is_empty() || program.contains('/') || program.contains('\\') {
        let path = PathBuf::from(program);
        return path.exists().then_some(path);
    }
    #[cfg(windows)]
    {
        return crate::providers::provider_login::program_path(program);
    }
    #[cfg(not(windows))]
    {
        let paths = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }
}

type FileStamp = (PathBuf, Option<SystemTime>, u64);

/// Run a version command only when the installed program changed since its last answer.
/// `prefix` can name the script that the program runs.
pub(crate) fn cached_version(
    program: &Path, prefix: &[String], run: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    type Known = HashMap<(PathBuf, Vec<String>), (Vec<FileStamp>, String)>;
    static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);

    let files: Vec<FileStamp> = std::iter::once(program).chain(prefix.iter().map(Path::new))
        .filter_map(|path| {
            let target = path.canonicalize().ok()?;
            let meta = target.metadata().ok()?;
            Some((target, meta.modified().ok(), meta.len()))
        }).collect();
    let key = (program.to_owned(), prefix.to_vec());
    let known = || KNOWN.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, version)) = known().get(&key).filter(|(before, _)| *before == files) {
        return Ok(version.clone());
    }
    let version = run()?;
    known().insert(key, (files, version.clone()));
    Ok(version)
}

fn read_pipe(pipe: Option<impl std::io::Read>) -> String {
    let mut text = String::new();
    if let Some(mut pipe) = pipe {
        let _ = std::io::Read::read_to_string(&mut pipe, &mut text);
    }
    text
}

fn version_of(path: &Path) -> Option<String> {
    let mut child = crate::sys::cmd(path)
        .arg("--version")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || read_pipe(stdout));
    let err_reader = std::thread::spawn(move || read_pipe(stderr));
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() > Duration::from_secs(2) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let stdout_text = out_reader.join().ok()?;
    let stderr_text = err_reader.join().ok()?;
    let text = if status.success() {
        stdout_text
    } else {
        stderr_text
    };
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut s = line.to_string();
    if s.chars().count() > 80 {
        s = s.chars().take(80).collect();
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_version_command_runs_again_only_after_the_program_changes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let (program, runs) = (dir.path().join("tool"), dir.path().join("runs"));
        let install = |version: &str| {
            std::fs::write(&program, format!("#!/bin/sh\necho run >> '{}'\necho '{version}'\n", runs.display())).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // A child that another test is starting can briefly hold the new file open, and then it cannot run.
        let probe = || (0..50).find_map(|_| {
            let version = probe("tool", program.to_str().unwrap()).version;
            if version.is_none() { std::thread::sleep(Duration::from_millis(20)); }
            version
        });
        let count = || std::fs::read_to_string(&runs).unwrap().lines().count();
        install("tool 1.0");
        assert_eq!(probe().as_deref(), Some("tool 1.0"));
        assert_eq!(probe().as_deref(), Some("tool 1.0"));
        assert_eq!(count(), 1);
        install("tool 1.0.1");
        assert_eq!(probe().as_deref(), Some("tool 1.0.1"));
        assert_eq!(count(), 2);
    }

    #[test]
    fn missing_program_is_not_owned() {
        let got = probe("missing", "hisyocode-no-such-bin-xyz");
        assert!(got.path.is_none());
        assert!(got.version.is_none());
        assert!(got.wsl_distro.is_none());
        assert!(!got.owned_installer);
        assert!(summary(&[got]).contains("手動導入"));
    }

    #[test]
    fn summary_names_a_wsl_distro_when_the_binary_is_there() {
        let item = Probe {
            id: "codex".into(),
            program: "codex".into(),
            path: Some(PathBuf::from("/home/me/.local/bin/codex")),
            version: Some("wsl:Ubuntu".into()),
            wsl_distro: Some("Ubuntu".into()),
            owned_installer: false,
        };
        let text = summary(&[item]);
        assert!(text.contains("wsl:Ubuntu /home/me/.local/bin/codex"), "{text}");
        assert!(text.contains("手動導入"));
    }

    #[test]
    fn probes_sh_when_present() {
        let got = probe("sh", "sh");
        if got.path.is_some() {
            assert!(!got.owned_installer);
        }
    }
}
