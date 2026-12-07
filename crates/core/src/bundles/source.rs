use super::{Error, Result, MAX_BYTES, MAX_FILES};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Debug)]
pub(super) struct File {
    pub bytes: Vec<u8>,
    pub execute: u32,
}

pub(super) type Files = BTreeMap<PathBuf, File>;
type Loaded = (String, Files, Option<PathBuf>);

pub(super) fn load(input: &str) -> Result<Loaded> {
    let input = input.trim();
    if input.is_empty() {
        return Err(Error::Source);
    }
    if let Some(url) = url::Url::parse(input)
        .ok()
        .filter(|url| matches!(url.scheme(), "https" | "http" | "file" | "ssh" | "git"))
    {
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return Err(Error::Source);
        }
        let name = url
            .path_segments()
            .and_then(Iterator::last)
            .filter(|s| !s.is_empty())
            .unwrap_or("bundle")
            .to_owned();
        let files = if name.ends_with(".tar") || name.ends_with(".tar.gz") || name.ends_with(".tgz")
        {
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() < 5
                        && attempt.url().scheme() == "https"
                        && attempt.url().username().is_empty()
                        && attempt.url().password().is_none()
                    {
                        attempt.follow()
                    } else {
                        attempt.stop()
                    }
                }))
                .build()
                .map_err(|_| Error::Source)?;
            let response = client
                .get(url)
                .send()
                .and_then(|r| r.error_for_status())
                .map_err(|_| Error::Source)?;
            archive(bounded(response, MAX_BYTES)?)?
        } else {
            git(url.as_str())?
        };
        return Ok((name.trim_end_matches(".git").into(), files, None));
    }

    let path = Path::new(input);
    let meta = fs::symlink_metadata(path).map_err(|_| Error::Source)?;
    if super::edit::linked(&meta) {
        return Err(Error::UnsafePath);
    }
    let (dir, manifest) = if meta.is_dir() {
        (path, None)
    } else if meta.is_file() {
        let leaf = path
            .file_name()
            .and_then(|p| p.to_str())
            .ok_or(Error::Source)?;
        if leaf.ends_with(".tar") || leaf.ends_with(".tar.gz") || leaf.ends_with(".tgz") {
            return Ok((
                leaf.into(),
                archive(bounded(
                    fs::File::open(path).map_err(|_| Error::Source)?,
                    MAX_BYTES,
                )?)?,
                None,
            ));
        }
        if !leaf.ends_with(".json") {
            return Err(Error::InvalidBundle);
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if parent.file_name().is_some_and(|p| {
            matches!(
                p.to_str(),
                Some(".claude-plugin" | ".cursor-plugin" | ".codex-plugin")
            )
        }) {
            (
                parent
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
                Some(PathBuf::from(parent.file_name().unwrap()).join(leaf)),
            )
        } else {
            (parent, Some(PathBuf::from(leaf)))
        }
    } else {
        return Err(Error::UnsafePath);
    };
    let metadata = fs::symlink_metadata(dir).map_err(|_| Error::Source)?;
    if super::edit::linked(&metadata) || !metadata.is_dir() {
        return Err(Error::UnsafePath);
    }
    let dir = fs::canonicalize(dir).map_err(|_| Error::Source)?;
    let name = dir
        .file_name()
        .and_then(|p| p.to_str())
        .unwrap_or("bundle")
        .to_owned();
    let mut files = Collector::default();
    for result in walkdir::WalkDir::new(&dir)
        .max_depth(64)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != ".git")
    {
        let entry = result.map_err(|_| Error::Read)?;
        if entry.depth() == 0 {
            continue;
        }
        let name = entry.path().strip_prefix(&dir).unwrap();
        let path = portable(name)?;
        let metadata = fs::symlink_metadata(entry.path()).map_err(|_| Error::Read)?;
        if super::edit::linked(&metadata) {
            return Err(Error::UnsafePath);
        }
        if metadata.is_file() {
            let bytes = bounded(
                fs::File::open(entry.path()).map_err(|_| Error::Read)?,
                MAX_BYTES - files.bytes,
            )?;
            #[cfg(unix)]
            let execute = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o111
            };
            #[cfg(not(unix))]
            let execute = 0;
            files.add(path, bytes, execute)?;
        } else if !metadata.is_dir() {
            return Err(Error::UnsafePath);
        }
    }
    Ok((name, files.files, manifest))
}

fn git(url: &str) -> Result<Files> {
    let temp = tempfile::tempdir().map_err(|_| Error::Write)?;
    let repository = temp.path().join("repo");
    let empty = temp.path().join("gitconfig");
    fs::write(&empty, []).map_err(|_| Error::Write)?;
    let mut command = crate::sys::cmd("git");
    command
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| {
            !key.to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
        }))
        .env("GIT_CONFIG_GLOBAL", &empty)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "http.followRedirects=false",
            "-c",
            "http.lowSpeedLimit=1024",
            "-c",
            "http.lowSpeedTime=15",
            "clone",
            "--template=",
            "--no-checkout",
            "--depth=1",
            "--",
            url,
        ])
        .arg(&repository);
    run_clone(
        &mut command,
        &repository,
        Duration::from_secs(30),
        MAX_BYTES,
    )?;
    let mut command = crate::sys::cmd("git");
    command
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| {
            !key.to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
        }))
        .env("GIT_CONFIG_GLOBAL", &empty)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(repository)
        .args(["archive", "--format=tar", "HEAD"]);
    archive(read_command(command)?)
}

fn run_clone(
    command: &mut Command,
    directory: &Path,
    timeout: Duration,
    limit: usize,
) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Error::Source)?;
    let started = Instant::now();
    let error = loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return check_clone_size(directory, limit),
            Ok(Some(_)) => return Err(Error::Source),
            Err(_) => break Error::Source,
            Ok(None) => {}
        }
        if started.elapsed() >= timeout {
            break Error::Source;
        }
        if let Err(error) = check_clone_size(directory, limit) {
            break error;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let pid = child.id();
    #[cfg(unix)]
    // Git spawns helpers that can keep receiving data after the main process exits.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
    #[cfg(windows)]
    let _ = crate::sys::cmd("taskkill.exe")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    child.wait().map_err(|_| Error::Source)?;
    crate::dlog::kv(
        "bundles.clone.stopped",
        &[
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
            ("reason", error.label()),
        ],
    );
    Err(error)
}

fn check_clone_size(directory: &Path, limit: usize) -> Result<()> {
    let mut bytes = 0u64;
    for (index, entry) in walkdir::WalkDir::new(directory).into_iter().enumerate() {
        if index > MAX_FILES {
            return Err(Error::TooLarge);
        }
        let metadata = match entry.and_then(|entry| entry.metadata()) {
            Ok(metadata) => metadata,
            // Git renames temporary pack files while the clone runs.
            Err(error)
                if error
                    .io_error()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                continue
            }
            Err(_) => return Err(Error::Read),
        };
        if metadata.is_file() {
            bytes += metadata.len();
            if bytes > limit as u64 {
                return Err(Error::TooLarge);
            }
        }
    }
    Ok(())
}

fn read_command(mut command: std::process::Command) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Error::Source)?;
    let output = bounded(child.stdout.take().unwrap(), MAX_BYTES);
    if output.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|_| Error::Source)?;
    if output.is_ok() && !status.success() {
        return Err(Error::Source);
    }
    output
}

fn bounded(reader: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Read)?;
    if bytes.len() > limit {
        return Err(Error::TooLarge);
    }
    Ok(bytes)
}

fn archive(bytes: Vec<u8>) -> Result<Files> {
    let bytes = if bytes.starts_with(&[0x1f, 0x8b]) {
        bounded(
            flate2::read::MultiGzDecoder::new(bytes.as_slice()),
            MAX_BYTES,
        )?
    } else {
        bytes
    };
    let mut offset = 0;
    let mut files = Collector::default();
    while let Some(header) = bytes.get(offset..offset + 512) {
        if header.iter().all(|n| *n == 0) {
            let mut files = files.files;
            let wrapped = files
                .keys()
                .next()
                .and_then(|first| first.components().next())
                .map(|part| PathBuf::from(part.as_os_str()))
                .filter(|first| {
                    !matches!(
                        first.to_str(),
                        Some(
                            "skills"
                                | "hooks"
                                | "rules"
                                | ".claude-plugin"
                                | ".cursor-plugin"
                                | ".codex-plugin"
                        )
                    ) && files
                        .keys()
                        .all(|path| path.starts_with(first) && path != first)
                });
            if let Some(wrapped) = wrapped {
                files = files
                    .into_iter()
                    .map(|(path, bytes)| (path.strip_prefix(&wrapped).unwrap().to_owned(), bytes))
                    .collect();
            }
            return Ok(files);
        }
        let size = octal(&header[124..136])?;
        let checksum = header
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    *b as usize
                }
            })
            .sum::<usize>();
        if octal(&header[148..156])? != checksum || size > MAX_BYTES {
            return Err(Error::InvalidBundle);
        }
        let data = bytes
            .get(offset + 512..offset + 512 + size)
            .ok_or(Error::InvalidBundle)?;
        offset += 512 + size.div_ceil(512) * 512;
        if header[156] == b'g' {
            // Git archives include a global PAX record with the commit comment.
            if !pax_comment_only(data) {
                return Err(Error::InvalidBundle);
            }
            continue;
        }
        let name = field(&header[..100])?;
        let prefix = field(&header[345..500])?;
        let name = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        match header[156] {
            b'5' if size == 0 => {
                if !matches!(name.as_str(), "." | "./") {
                    relative(name.trim_end_matches('/'))?;
                }
            }
            b'0' | 0 => files.add(
                relative(&name)?,
                data.to_vec(),
                octal(&header[100..108])? as u32 & 0o111,
            )?,
            _ => return Err(Error::UnsafePath),
        }
    }
    Err(Error::InvalidBundle)
}

fn pax_comment_only(mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let Some(space) = data.iter().position(|byte| *byte == b' ') else {
            return false;
        };
        let Some(len) = std::str::from_utf8(&data[..space])
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        else {
            return false;
        };
        if len <= space || len > data.len() || !data[space + 1..len].starts_with(b"comment=") {
            return false;
        }
        data = &data[len..];
    }
    true
}

fn field(bytes: &[u8]) -> Result<&str> {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).map_err(|_| Error::InvalidBundle)
}

fn octal(bytes: &[u8]) -> Result<usize> {
    usize::from_str_radix(field(bytes)?.trim(), 8).map_err(|_| Error::InvalidBundle)
}

#[derive(Default)]
struct Collector {
    files: Files,
    paths: BTreeSet<String>,
    bytes: usize,
}

impl Collector {
    fn add(&mut self, path: PathBuf, bytes: Vec<u8>, execute: u32) -> Result<()> {
        self.bytes += bytes.len();
        if self.bytes > MAX_BYTES || self.files.len() >= MAX_FILES {
            return Err(Error::TooLarge);
        }
        if !self.paths.insert(path.to_string_lossy().to_lowercase()) {
            return Err(Error::UnsafePath);
        }
        self.files.insert(path, File { bytes, execute });
        Ok(())
    }
}

pub(super) fn portable(path: &Path) -> Result<PathBuf> {
    let mut output = PathBuf::new();
    for part in path.components() {
        let std::path::Component::Normal(part) = part else {
            return Err(Error::UnsafePath);
        };
        let part = part.to_str().ok_or(Error::UnsafePath)?;
        if !segment(part) {
            return Err(Error::UnsafePath);
        }
        output.push(part);
    }
    if output.as_os_str().is_empty() {
        return Err(Error::UnsafePath);
    }
    Ok(output)
}

pub(super) fn relative(path: &str) -> Result<PathBuf> {
    let path = path.strip_prefix("./").unwrap_or(path);
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut output = PathBuf::new();
    for part in path.split('/') {
        if !segment(part) {
            return Err(Error::UnsafePath);
        }
        output.push(part);
    }
    Ok(output)
}

fn segment(part: &str) -> bool {
    if part.is_empty()
        || part.ends_with(['.', ' '])
        || part.eq_ignore_ascii_case(".git")
        || part
            .chars()
            .any(|c| c.is_control() || "/\\:<>|\"?*".contains(c))
    {
        return false;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(suffix, "¹" | "²" | "³")
                || suffix.as_bytes().len() == 1 && suffix.as_bytes()[0].is_ascii_digit()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_nonportable_paths() {
        for path in [
            "../a",
            "/a",
            "C:/a",
            "x/../a",
            "x/.git/config",
            "x\\..\\y",
            "x/NUL.txt",
            "a//b",
        ] {
            assert_eq!(relative(path), Err(Error::UnsafePath), "{path}");
        }
        assert_eq!(
            relative("./hooks/a.json").unwrap(),
            Path::new("hooks/a.json")
        );
    }

    #[cfg(unix)]
    #[test]
    fn clone_stops_on_timeout_and_on_repository_size() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let mut stalled = Command::new("sh");
        stalled.args(["-c", "sleep 30"]);
        let start = Instant::now();
        assert_eq!(
            run_clone(&mut stalled, &repo, Duration::from_millis(100), 1024),
            Err(Error::Source)
        );
        assert!(start.elapsed() < Duration::from_secs(5));

        fs::create_dir(&repo).unwrap();
        let mut growing = Command::new("sh");
        growing
            .current_dir(&repo)
            .args(["-c", "printf 'too large' > pack; sleep 30"]);
        assert_eq!(
            run_clone(&mut growing, &repo, Duration::from_secs(5), 4),
            Err(Error::TooLarge)
        );

        fs::remove_file(repo.join("pack")).unwrap();
        let mut quick = Command::new("sh");
        quick
            .current_dir(&repo)
            .args(["-c", "printf 'too large' > pack"]);
        assert_eq!(
            run_clone(&mut quick, &repo, Duration::from_secs(5), 4),
            Err(Error::TooLarge)
        );
    }

    #[test]
    fn reads_git_archive_and_gzip_without_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let output = crate::sys::cmd("git")
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output.stderr);
            output.stdout
        };
        run(&["init", "--template="]);
        fs::write(dir.path().join("plugin.json"), "{}").unwrap();
        run(&["add", "plugin.json"]);
        run(&["update-index", "--chmod=+x", "plugin.json"]);
        run(&[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "test",
        ]);
        let tar = run(&["archive", "--format=tar", "HEAD"]);
        let files = archive(tar.clone()).unwrap();
        assert_eq!(files[Path::new("plugin.json")].bytes, b"{}");
        assert_eq!(files[Path::new("plugin.json")].execute, 0o111);
        use std::io::Write;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&tar).unwrap();
        let gzip = gzip.finish().unwrap();
        for name in ["bundle.tgz", "bundle.tar.gz"] {
            let path = dir.path().join(name);
            fs::write(&path, &gzip).unwrap();
            let (_, files, _) = load(path.to_str().unwrap()).unwrap();
            assert_eq!(files[Path::new("plugin.json")].bytes, b"{}");
            assert_eq!(files[Path::new("plugin.json")].execute, 0o111);
        }
    }
}
