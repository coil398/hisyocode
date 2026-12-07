use std::{
    collections::HashSet,
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
};

use sha2::{Digest, Sha256};

static HELD: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
static AVAILABLE: Condvar = Condvar::new();

struct ProcessGuard(PathBuf);

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        HELD.lock().unwrap().as_mut().unwrap().remove(&self.0);
        AVAILABLE.notify_all();
    }
}

pub(crate) struct Lease {
    _file: fs::File,
    _process: ProcessGuard,
}

/// Resolve even a new file below an existing symlinked directory.
pub(crate) fn destination(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(_) => path.canonicalize(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let name = path.file_name().ok_or(error)?;
            Ok(destination(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn lease(home: &Path, path: &Path) -> io::Result<Lease> {
    let path = destination(path)?;
    let hash = Sha256::digest(path.as_os_str().as_encoded_bytes());
    named_lease(&home.join(".hisyocode").join(format!("codex-config-{hash:x}")))
}

pub(crate) fn named_lease(path: &Path) -> io::Result<Lease> {
    let path = destination(path)?.with_extension("lease");
    let mut held = HELD.lock().unwrap();
    while !held.get_or_insert_with(HashSet::new).insert(path.clone()) {
        held = AVAILABLE.wait(held).unwrap();
    }
    drop(held);
    let process = ProcessGuard(path.clone());
    fs::create_dir_all(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    file.lock()?;
    Ok(Lease { _file: file, _process: process })
}

pub(crate) fn stage(path: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    #[cfg(not(windows))]
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(windows)]
    let mut file = {
        let canonical = dir.to_string_lossy();
        let share = canonical.strip_prefix(r"\\?\UNC\").map(|tail| format!(r"\\{tail}"));
        let directory = share.as_deref().unwrap_or(&canonical);
        if let Some((distro, linux)) = crate::agent::location::unc_linux(directory) {
            crate::mcp_selection::wsl_mcp_tempfile(&distro, &linux)?
        } else {
            let file = tempfile::NamedTempFile::new_in(dir)?;
            crate::mcp_selection::restrict_windows_file(file.path())?;
            file
        }
    };
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    Ok(file)
}

pub(crate) fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    persist(path, stage(path, bytes)?)
}

pub(crate) fn persist(path: &Path, staged: tempfile::NamedTempFile) -> io::Result<()> {
    staged.persist(path).map_err(|error| error.error)?;
    sync_parent(path)
}

pub(crate) fn sync_parent(_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(_path.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()?;
    Ok(())
}
