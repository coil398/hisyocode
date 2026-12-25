//! Snapshots and guarded writes for provider configuration edited in the app.

use std::{
    fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
};

use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Boundary,
    Changed,
    Busy,
    Read,
    Write,
    Format,
    Event,
    Action,
    Timeout,
}

#[derive(Clone, Debug)]
pub struct Target {
    anchor: PathBuf,
    path: PathBuf,
    global: bool,
}

impl Target {
    pub(crate) fn new(anchor: &Path, path: PathBuf) -> Self {
        Self {
            anchor: anchor.to_owned(),
            path,
            global: false,
        }
    }

    pub(crate) fn global(anchor: &Path, path: PathBuf) -> Self {
        Self { global: true, ..Self::new(anchor, path) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn checked(&self) -> Result<PathBuf, Error> {
        self.checked_with(|path| crate::session::session_hooks::wsl_link_target(path))
    }

    fn checked_with(&self, fallback: impl Fn(&Path) -> Option<PathBuf>) -> Result<PathBuf, Error> {
        let relative = self
            .path
            .strip_prefix(&self.anchor)
            .map_err(|_| Error::Boundary)?;
        if !self.anchor.is_absolute() || relative.as_os_str().is_empty() {
            return Err(Error::Boundary);
        }
        let anchor = self.anchor.canonicalize().map_err(|_| Error::Boundary)?;
        let mut resolved = anchor.clone();
        let mut original = self.anchor.clone();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(Error::Boundary);
            };
            resolved.push(name);
            original.push(name);
            match fs::symlink_metadata(&original) {
                Ok(meta) => {
                    let is_file_target = original == self.path;
                    let mut via_fallback = false;
                    resolved = match original.canonicalize() {
                        Ok(path) => path,
                        Err(_) => {
                            via_fallback = true;
                            fallback(&original)
                                .and_then(|target| target.canonicalize().ok())
                                .ok_or(Error::Boundary)?
                        }
                    };
                    if !(resolved.starts_with(&anchor)
                        || self.global && is_file_target && (meta.is_symlink() || via_fallback))
                    {
                        return Err(Error::Boundary);
                    }
                    if is_file_target && !resolved.is_file() {
                        return Err(Error::Read);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(Error::Boundary),
            }
        }
        Ok(resolved)
    }

    pub fn open(&self) -> Result<Snapshot, Error> {
        let resolved = self.checked()?;
        let original = read(&resolved)?;
        Ok(Snapshot {
            target: self.clone(),
            resolved,
            original,
        })
    }
}

fn read(path: &Path) -> Result<Option<String>, Error> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Error::Read),
    }
}

#[derive(Debug)]
pub struct Snapshot {
    target: Target,
    resolved: PathBuf,
    original: Option<String>,
}

impl Snapshot {
    pub fn text(&self) -> Option<&str> {
        self.original.as_deref()
    }

    pub fn save(&self, home: &Path, text: &str) -> Result<(), Error> {
        let _span = crate::dlog::slow("config_edit.save");
        let result = self.write(home, text);
        crate::dlog::kv(
            "config_edit.save",
            &[
                ("path", &self.target.path.display().to_string()),
                ("result", &format!("{result:?}")),
            ],
        );
        result
    }

    fn write(&self, home: &Path, text: &str) -> Result<(), Error> {
        let key = Sha256::digest(self.resolved.as_os_str().as_encoded_bytes());
        let path = home
            .join(".hisyocode/config-edits")
            .join(format!("{key:x}.lease"));
        // Keep the inode so every process locks the same file.
        let lease = crate::automation::schedule::try_store_lease(&path)
            .map_err(|_| Error::Write)?
            .ok_or(Error::Busy)?;
        let result = self.write_locked(text);
        // A concurrently forked child can briefly retain the open file description.
        let unlocked = lease.unlock().map_err(|_| Error::Write);
        result.and(unlocked)
    }

    fn write_locked(&self, text: &str) -> Result<(), Error> {
        self.check_current()?;
        let text = if self.original.as_deref().is_some_and(|old| {
            old.contains("\r\n")
                && !old
                    .as_bytes()
                    .iter()
                    .enumerate()
                    .any(|(i, &b)| b == b'\n' && (i == 0 || old.as_bytes()[i - 1] != b'\r'))
        }) {
            text.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            text.to_owned()
        };
        if self.text() == Some(&text) {
            return Ok(());
        }
        let parent = self.resolved.parent().ok_or(Error::Boundary)?;
        fs::create_dir_all(parent).map_err(|_| Error::Write)?;
        self.check_current()?;
        let builder = tempfile::Builder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::PermissionsExt;
            let mut builder = builder;
            if self.original.is_none() {
                builder.permissions(fs::Permissions::from_mode(0o666));
            }
            builder
        };
        let mut temporary = builder.tempfile_in(parent).map_err(|_| Error::Write)?;
        if self.original.is_some() {
            let permissions = fs::metadata(&self.resolved)
                .map_err(|_| Error::Changed)?
                .permissions();
            temporary
                .as_file()
                .set_permissions(permissions)
                .map_err(|_| Error::Write)?;
        }
        temporary
            .write_all(text.as_bytes())
            .map_err(|_| Error::Write)?;
        temporary.as_file().sync_all().map_err(|_| Error::Write)?;
        self.check_current()?;
        if self.original.is_some() {
            temporary
                .persist(&self.resolved)
                .map_err(|_| Error::Write)?;
        } else {
            temporary
                .persist_noclobber(&self.resolved)
                .map_err(|error| {
                    if error.error.kind() == io::ErrorKind::AlreadyExists {
                        Error::Changed
                    } else {
                        Error::Write
                    }
                })?;
        }
        Ok(())
    }

    fn check_current(&self) -> Result<(), Error> {
        if self.target.checked()? != self.resolved {
            return Err(Error::Boundary);
        }
        if read(&self.resolved)? != self.original {
            return Err(Error::Changed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;

    use super::*;

    #[test]
    fn creates_and_replaces_files_without_overwriting_external_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let target = Target::new(root, root.join("sub/AGENTS.md"));
        let first = target.open().unwrap();
        let concurrent = target.open().unwrap();
        assert!(first.text().is_none());
        first.save(root, "# Instructions\r\nBefore\r\n").unwrap();
        assert_eq!(concurrent.save(root, "lost"), Err(Error::Changed));
        let snapshot = target.open().unwrap();
        snapshot.save(root, "# Instructions\nAfter\n").unwrap();
        assert_eq!(
            fs::read_to_string(target.path()).unwrap(),
            "# Instructions\r\nAfter\r\n"
        );
        let active = target.open().unwrap();
        fs::write(target.path(), "external").unwrap();
        assert_eq!(active.save(root, "lost"), Err(Error::Changed));
        assert_eq!(fs::read_to_string(target.path()).unwrap(), "external");
        let lease = fs::read_dir(root.join(".hisyocode/config-edits"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(lease.path().extension().unwrap(), "lease");
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .open(lease.path())
            .unwrap();
        lease.try_lock().unwrap();
        assert_eq!(
            target.open().unwrap().save(root, "locked"),
            Err(Error::Busy)
        );
        lease.unlock().unwrap();
        target.open().unwrap().save(root, "after release").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn edits_project_and_global_file_links_in_place() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let project = home.join("project");
        let dotfiles = temp.path().join("dotfiles");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir(&project).unwrap();
        fs::create_dir(&dotfiles).unwrap();

        let agents = project.join("AGENTS.md");
        let claude = project.join("CLAUDE.md");
        fs::write(&agents, "project instructions").unwrap();
        symlink("AGENTS.md", &claude).unwrap();
        let snapshot = Target::new(&project, claude.clone()).open().unwrap();
        assert_eq!(snapshot.text(), Some("project instructions"));
        snapshot.save(&home, "edited project").unwrap();
        assert_eq!(fs::read_link(claude).unwrap(), Path::new("AGENTS.md"));
        assert_eq!(fs::read_to_string(agents).unwrap(), "edited project");

        let settings = dotfiles.join("settings.json");
        let global = home.join(".claude/settings.json");
        fs::write(&settings, "{}").unwrap();
        symlink(&settings, &global).unwrap();
        let target = Target::global(&home, global.clone());
        let snapshot = target.open().unwrap();
        assert_eq!(snapshot.text(), Some("{}"));
        snapshot.save(&home, "{\"hooks\":{}}").unwrap();
        assert_eq!(fs::read_link(global).unwrap(), settings);
        assert_eq!(fs::read_to_string(&settings).unwrap(), "{\"hooks\":{}}");
        fs::remove_file(&settings).unwrap();
        assert_eq!(target.open().unwrap_err(), Error::Boundary);
    }

    #[cfg(unix)]
    #[test]
    fn new_files_use_normal_creation_permissions_and_updates_preserve_mode() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let ordinary = root.join("ordinary.md");
        fs::write(&ordinary, "").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode();
        let target = Target::new(root, root.join("AGENTS.md"));
        target.open().unwrap().save(root, "new").unwrap();
        assert_eq!(mode(target.path()), mode(&ordinary));

        fs::set_permissions(target.path(), fs::Permissions::from_mode(0o640)).unwrap();
        target.open().unwrap().save(root, "edited").unwrap();
        assert_eq!(mode(target.path()) & 0o777, 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn denies_a_link_escape_on_open_and_after_open() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let outside = temp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("AGENTS.md"), "outside").unwrap();
        symlink(outside.join("AGENTS.md"), root.join("AGENTS.md")).unwrap();
        let file = Target::new(&root, root.join("AGENTS.md"));
        assert_eq!(file.open().unwrap_err(), Error::Boundary);
        let rule = Target::new(&root, root.join("sub/AGENTS.md"));
        let snapshot = rule.open().unwrap();
        symlink(&outside, root.join("sub")).unwrap();
        assert_eq!(rule.open().unwrap_err(), Error::Boundary);
        assert_eq!(snapshot.save(temp.path(), "escape"), Err(Error::Boundary));
        assert_eq!(
            fs::read_to_string(outside.join("AGENTS.md")).unwrap(),
            "outside"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wsl_fallback_resolves_global_link_and_still_blocks_project_escape() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let dotfiles = temp.path().join("dotfiles");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(&dotfiles).unwrap();
        let real = dotfiles.join("CLAUDE.md");
        fs::write(&real, "from dotfiles").unwrap();
        // Simulate a link whose direct canonicalize() fails (as on Windows 9P for Linux absolute symlinks).
        let link = home.join(".claude/CLAUDE.md");
        symlink("/nonexistent/linux/target", &link).unwrap();

        let global = Target::global(&home, link.clone());
        assert_eq!(global.checked_with(|_| None), Err(Error::Boundary));
        let resolved = global
            .checked_with(|path| (path == link).then(|| real.clone()))
            .unwrap();
        assert_eq!(resolved, real.canonicalize().unwrap());

        let project = Target::new(&home, link.clone());
        assert_eq!(
            project.checked_with(|path| (path == link).then(|| real.clone())),
            Err(Error::Boundary)
        );
    }
}
