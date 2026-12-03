//! Local project files, addressed by paths relative to the project terminal's directory.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::agent::location::{self, HostOs, Location};
use crate::terminal::ProjectDirectory;

const SEARCH_LIMIT: usize = 20_000;
const HIDDEN_DIRS: [&str; 5] = ["node_modules", "target", ".venv", "dist", "build"];

pub fn filesystem_root(project: &ProjectDirectory) -> Result<PathBuf, String> {
    filesystem_root_on(project, HostOs::current())
}

fn filesystem_root_on(project: &ProjectDirectory, host: HostOs) -> Result<PathBuf, String> {
    if let Location::Wsl { distro } = &project.location {
        if host == HostOs::Windows {
            return wsl_path(&project.cwd.to_string_lossy(), distro);
        }
        if !std::env::var("WSL_DISTRO_NAME").is_ok_and(|local| local.eq_ignore_ascii_case(distro)) {
            return Err(format!("この PC から WSL の {distro} を開けません"));
        }
    }
    Ok(project.cwd.clone())
}

fn wsl_path(linux: &str, distro: &str) -> Result<PathBuf, String> {
    location::wsl_unc(linux, distro)
        .map(PathBuf::from)
        .map_err(|err| err.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub directory: bool,
}

impl Entry {
    pub fn name(&self) -> std::borrow::Cow<'_, str> {
        self.path.file_name().unwrap_or_default().to_string_lossy()
    }
}

fn hidden(name: &str, directory: bool) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with('.') || (directory && HIDDEN_DIRS.contains(&name.as_str()))
}

/// `show_excluded` が true なら `.` で始まる名前と除外フォルダも並べる。
pub fn list(root: &Path, directory: &Path, show_excluded: bool) -> std::io::Result<Vec<Entry>> {
    let mut rows = Vec::new();
    for item in fs::read_dir(root.join(directory))? {
        let item = item?;
        let name = item.file_name();
        let kind = item.file_type()?;
        if !show_excluded && hidden(&name.to_string_lossy(), kind.is_dir()) {
            continue;
        }
        // A directory symlink can lead back into the same tree.
        if kind.is_dir() || kind.is_file() || (kind.is_symlink() && item.path().is_file()) {
            rows.push((
                name.to_string_lossy().to_lowercase(),
                Entry {
                    path: directory.join(name),
                    directory: kind.is_dir(),
                },
            ));
        }
    }
    rows.sort_unstable_by(|(left_name, left), (right_name, right)| {
        right
            .directory
            .cmp(&left.directory)
            .then_with(|| left_name.cmp(right_name))
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(rows.into_iter().map(|(_, entry)| entry).collect())
}

#[derive(Default)]
pub struct SearchIndex {
    pub files: Vec<PathBuf>,
    pub directories: Vec<PathBuf>,
    pub capped: bool,
}

pub fn index(root: &Path, show_excluded: bool) -> SearchIndex {
    let mut index = SearchIndex::default();
    let mut walker = walkdir::WalkDir::new(root).min_depth(1).into_iter();
    for _ in 0..SEARCH_LIMIT {
        let Some(result) = walker.next() else {
            return index;
        };
        let entry = match result {
            Ok(entry) => entry,
            Err(err) => {
                crate::dlog::err("project_files.index.entry", &err.to_string());
                continue;
            }
        };
        let kind = entry.file_type();
        if !show_excluded && hidden(&entry.file_name().to_string_lossy(), kind.is_dir()) {
            if kind.is_dir() {
                walker.skip_current_dir();
            }
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .expect("entry under walk root");
        if kind.is_dir() {
            index.directories.push(relative.to_owned());
        } else if kind.is_file() || (kind.is_symlink() && entry.path().is_file()) {
            index.files.push(relative.to_owned());
        }
    }
    index.capped = walker.next().is_some();
    index
}

pub fn relative_label(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

pub fn ranked_paths<'a>(files: impl IntoIterator<Item = &'a PathBuf>, query: &str) -> Vec<PathBuf> {
    let query = query.trim().to_lowercase();
    let mut matches: Vec<_> = files
        .into_iter()
        .filter_map(|path| {
            let label = relative_label(path).to_lowercase();
            let name = path.file_name()?.to_string_lossy().to_lowercase();
            Some((rank(&label, &name, &query)?, label, path))
        })
        .collect();
    matches.sort_unstable();
    matches.dedup_by(|left, right| left.2 == right.2);
    matches
        .into_iter()
        .map(|(_, _, path)| path.clone())
        .collect()
}

fn rank(path: &str, name: &str, query: &str) -> Option<(u8, usize, usize)> {
    let length = path.chars().count();
    for (matched, rank) in [
        (name == query || path == query, 0),
        (name.starts_with(query), 1),
        (name.contains(query), 2),
        (path.contains(query), 3),
    ] {
        if matched {
            return Some((rank, 0, length));
        }
    }
    let mut remaining = path.chars();
    let mut gaps = 0;
    for ch in query.chars() {
        gaps += remaining.by_ref().position(|candidate| candidate == ch)?;
    }
    Some((4, gaps, length))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitStatus {
    Modified,
    Added,
    Untracked,
}

#[derive(Default)]
pub struct GitFiles {
    pub statuses: HashMap<PathBuf, GitStatus>,
    pub directory: Option<PathBuf>,
}

pub fn git_files(project: &ProjectDirectory) -> GitFiles {
    let host = HostOs::current();
    let run = |args: &[&str]| crate::project_git::git(project, args);
    let info = match run(&["rev-parse", "--show-prefix", "--absolute-git-dir"]) {
        Ok(info) => info,
        Err(err) => {
            // A folder needn't belong to a Git repository.
            if !err.contains("not a git repository") {
                crate::dlog::err("project_files.git.root", &err);
            }
            return GitFiles::default();
        }
    };
    let mut lines = info.splitn(2, |byte| *byte == b'\n');
    let prefix = lines.next().unwrap_or_default();
    let prefix = prefix.strip_suffix(b"\r").unwrap_or(prefix);
    let directory = lines.next().and_then(|path| {
        let path = path.strip_suffix(b"\n").unwrap_or(path);
        let path = path.strip_suffix(b"\r").unwrap_or(path);
        match (&project.location, host) {
            (Location::Wsl { distro }, HostOs::Windows) => {
                wsl_path(&String::from_utf8_lossy(path), distro).ok()
            }
            _ => Some(git_path(path)),
        }
    });
    let excluded = HIDDEN_DIRS.map(|name| format!(":(exclude,glob,icase)**/{name}/**"));
    let mut args = vec!["status", "--porcelain", "-z", "-uall", "--", "."];
    args.extend(excluded.iter().map(String::as_str));
    let statuses = match run(&args) {
        Ok(bytes) => parse_porcelain(&bytes, prefix),
        Err(err) => {
            crate::dlog::err("project_files.git.status", &err);
            HashMap::new()
        }
    };
    GitFiles {
        statuses,
        directory,
    }
}

pub(crate) fn git_path(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).as_ref())
    }
}

pub(crate) fn parse_porcelain(bytes: &[u8], prefix: &[u8]) -> HashMap<PathBuf, GitStatus> {
    let mut entries = bytes.split(|byte| *byte == 0);
    let mut statuses = HashMap::new();
    while let Some(record) = entries.next() {
        let [index, worktree, b' ', path @ ..] = record else {
            continue;
        };
        let codes = [*index, *worktree];
        if codes.contains(&b'R') || codes.contains(&b'C') {
            entries.next(); // In -z output the destination comes first.
        }
        let status = if codes == *b"??" {
            GitStatus::Untracked
        } else if codes.contains(&b'A') {
            GitStatus::Added
        } else {
            GitStatus::Modified
        };
        if let Some(path) = path.strip_prefix(prefix).filter(|path| !path.is_empty()) {
            statuses.insert(git_path(path), status);
        }
    }
    statuses
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_listing_orders_folders_first_and_hides_heavy_directories() {
        let root =
            std::env::temp_dir().join(format!("hisyocode-project-files-{}", std::process::id()));
        for dir in [
            "Zoo",
            "alpha",
            ".git",
            "node_modules",
            "target",
            ".venv",
            "dist",
            "build",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("nested.txt"), "").unwrap();
        }
        for file in ["A.txt", "b.txt", "build.txt", ".env"] {
            fs::write(root.join(file), "").unwrap();
        }
        let rows = |root: &Path, directory: &str| {
            list(root, Path::new(directory), false)
                .unwrap()
                .into_iter()
                .map(|row| (relative_label(&row.path), row.directory))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rows(&root, ""),
            [
                ("alpha".into(), true),
                ("Zoo".into(), true),
                ("A.txt".into(), false),
                ("b.txt".into(), false),
                ("build.txt".into(), false),
            ]
        );
        assert_eq!(rows(&root, "alpha"), [("alpha/nested.txt".into(), false)]);
        let all: Vec<_> = list(&root, Path::new(""), true).unwrap().into_iter()
            .map(|row| relative_label(&row.path)).collect();
        for shown in [".git", ".env", "node_modules", "target", ".venv", "dist", "build"] {
            assert!(all.iter().any(|name| name == shown), "{shown}");
        }
        let mut files: Vec<_> = index(&root, false)
            .files
            .iter()
            .map(|path| relative_label(path))
            .collect();
        files.sort();
        assert_eq!(
            files,
            [
                "A.txt",
                "Zoo/nested.txt",
                "alpha/nested.txt",
                "b.txt",
                "build.txt"
            ]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn maps_wsl_projects_to_unc_even_under_drive_mounts() {
        let project = ProjectDirectory::new(
            Path::new(r"\\wsl$\Ubuntu\home\user\my repo"),
            Location::Native,
        )
        .unwrap();
        assert_eq!(project.key(), "wsl:ubuntu:/home/user/my repo");
        assert_eq!(
            filesystem_root_on(&project, HostOs::Windows).unwrap(),
            Path::new(r"\\wsl.localhost\Ubuntu\home\user\my repo")
        );
        let mounted = ProjectDirectory::new(Path::new(r"C:\work"), project.location).unwrap();
        assert_eq!(
            filesystem_root_on(&mounted, HostOs::Windows).unwrap(),
            Path::new(r"\\wsl.localhost\Ubuntu\mnt\c\work")
        );
    }

    #[test]
    fn parses_nul_porcelain_and_strips_project_prefix() {
        let changes = parse_porcelain(
            " M sub/a.txt\0A  sub/added.txt\0 M sibling.txt\0R  sub/new -> 名前.txt\0sub/old.txt\0?? sub/space name.txt\0".as_bytes(),
            b"sub/",
        );
        assert_eq!(
            changes,
            HashMap::from([
                ("a.txt".into(), GitStatus::Modified),
                ("added.txt".into(), GitStatus::Added),
                ("new -> 名前.txt".into(), GitStatus::Modified),
                ("space name.txt".into(), GitStatus::Untracked),
            ])
        );
    }

    #[test]
    fn filter_ranks_exact_and_basename_before_path_and_fuzzy_matches() {
        let files = [
            "src/readme.txt",
            "README",
            "readme/guide.md",
            "r-e-a-d-m-e",
            "notes.md",
            "README",
        ]
        .map(PathBuf::from);
        assert_eq!(
            ranked_paths(&files, " ReAdMe "),
            ["README", "src/readme.txt", "readme/guide.md", "r-e-a-d-m-e",].map(PathBuf::from)
        );
    }
}
