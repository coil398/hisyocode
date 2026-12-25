//! Non-destructive working tree and conversation transfer.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};

use crate::agent::{delegate, location::Location, SessionStatus, StartParams, Supervisor};
use crate::project::project_files::{filesystem_root, git_path, parse_porcelain, relative_label, GitStatus};
use crate::git::project_git::{self, git, git_limited, git_with_index, git_with_stdin};
use crate::session::Session;
use crate::terminal::ProjectDirectory;

pub const MAX_TRANSFER_BYTES: usize = 16 * 1024 * 1024;
const MAX_TRANSFER_JSON_BYTES: usize = 28 * 1024 * 1024;
const JSON_TOO_LARGE: &str = "未コミット変更の転送データが大きすぎます（上限 28 MiB）";
const TOO_LARGE: &str = "未コミット変更が大きすぎるため引き継げませんでした（上限 16 MB）";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TransferFile {
    pub path: String,
    pub bytes_base64: String,
    pub executable: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WorkingTreeChanges {
    pub staged_patch_base64: String,
    pub unstaged_patch_base64: String,
    pub tracked_files: Vec<String>,
    pub untracked_files: Vec<TransferFile>,
    #[serde(default)]
    pub skipped_entries: Vec<String>,
    pub base_branch: Option<String>,
    pub base_head: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WorkingTreeSummary {
    pub tracked_count: usize,
    pub untracked_count: usize,
    #[serde(default)]
    pub skipped_entries: Vec<String>,
    pub base_branch: Option<String>,
    pub base_head: Option<String>,
}

impl WorkingTreeChanges {
    pub fn is_empty(&self) -> bool {
        self.staged_patch_base64.is_empty()
            && self.unstaged_patch_base64.is_empty()
            && self.untracked_files.is_empty()
    }

    pub fn check_json_size(&self) -> Result<(), String> {
        struct Budget(usize);
        impl Write for Budget {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self
                    .0
                    .checked_sub(bytes.len())
                    .ok_or_else(|| std::io::Error::other(JSON_TOO_LARGE))?;
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        serde_json::to_writer(Budget(MAX_TRANSFER_JSON_BYTES), self)
            .map_err(|error| error.to_string())
    }

    pub fn total_files(&self) -> usize {
        self.tracked_files.len() + self.untracked_files.len()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyChangesReport {
    pub applied_tracked: usize,
    pub applied_untracked: usize,
    pub used_three_way: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_cwd: Option<PathBuf>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub worktree_root: PathBuf,
    pub cwd: PathBuf,
    pub branch: String,
    pub created: bool,
    #[serde(default)]
    pub branch_created: bool,
    #[serde(default)]
    pub relative_subdir: Option<String>,
}

pub(crate) fn join_location_path(base: &Path, relative: &str, location: &Location) -> PathBuf {
    if relative.is_empty() {
        return base.to_path_buf();
    }
    match location {
        Location::Native => base.join(relative),
        Location::Wsl { .. } => PathBuf::from(format!(
            "{}/{}",
            base.to_string_lossy().trim_end_matches('/'),
            relative.replace('\\', "/").trim_start_matches('/')
        )),
    }
}

fn checked_path(path: &str) -> Result<&Path, String> {
    let relative = Path::new(path);
    if path.split('/').any(|part| {
        part.is_empty()
            || part == "."
            || part == ".."
            || part.eq_ignore_ascii_case(".git")
            || part.contains('\0')
            || (cfg!(windows) && (part.contains([':', '\\']) || part.ends_with(['.', ' '])))
    }) || !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(format!("ファイルのパスを確認できませんでした: {path}"));
    }
    Ok(relative)
}

fn read_limited(path: &Path, remaining: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(remaining as u64 + 1).read_to_end(&mut bytes))
        .map_err(|error| format!("ファイルを読めませんでした: {} ({error})", path.display()))?;
    if bytes.len() > remaining {
        return Err(TOO_LARGE.into());
    }
    Ok(bytes)
}

fn decode(encoded: &str, remaining: usize) -> Result<Vec<u8>, String> {
    if encoded.len() > remaining.div_ceil(3) * 4 {
        return Err(TOO_LARGE.into());
    }
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| "未コミット変更を読み取れませんでした")?;
    if bytes.len() > remaining {
        return Err(TOO_LARGE.into());
    }
    Ok(bytes)
}

fn git_string(repo: &ProjectDirectory, args: &[&str]) -> Result<String, String> {
    Ok(String::from_utf8_lossy(&git(repo, args)?).trim().to_owned())
}

pub fn same_working_tree(
    left: &ProjectDirectory,
    right: &ProjectDirectory,
) -> Result<bool, String> {
    if left.location != right.location {
        return Ok(false);
    }
    let canonical = |project: &ProjectDirectory| {
        let directory = match project_git::branches(project)? {
            Some(branches) => ProjectDirectory::new(&branches.root, project.location.clone())?,
            None => project.clone(),
        };
        filesystem_root(&directory)?
            .canonicalize()
            .map_err(|error| error.to_string())
    };
    Ok(canonical(left)? == canonical(right)?)
}

struct WorkingTreeEntries {
    tracked: Vec<String>,
    untracked: Vec<(String, fs::Metadata)>,
    skipped: Vec<String>,
}

fn working_tree_entries(
    repo: &ProjectDirectory,
    root: &Path,
) -> Result<WorkingTreeEntries, String> {
    let status = git(
        repo,
        &["status", "--porcelain", "-z", "-uno", "--no-renames"],
    )?;
    let mut tracked: Vec<_> = parse_porcelain(&status, b"")
        .into_iter()
        .filter(|(_, status)| *status != GitStatus::Untracked)
        .map(|(path, _)| relative_label(&path))
        .collect();
    tracked.sort();
    let listed = git(repo, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut untracked = Vec::new();
    let mut skipped = Vec::new();
    for raw in listed
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let path =
            std::str::from_utf8(raw).map_err(|_| "未追跡ファイルの名前を読み取れませんでした")?;
        if path.ends_with('/') {
            skipped.push(path.to_owned());
            continue;
        }
        let file = root.join(checked_path(path)?);
        let metadata = fs::symlink_metadata(&file).map_err(|error| error.to_string())?;
        if metadata.is_file() {
            untracked.push((path.to_owned(), metadata));
        } else {
            skipped.push(path.to_owned());
        }
    }
    Ok(WorkingTreeEntries {
        tracked,
        untracked,
        skipped,
    })
}

pub fn summarize_working_tree_changes(
    project: &ProjectDirectory,
) -> Result<Option<WorkingTreeSummary>, String> {
    let _span = crate::dlog::slow("transfer.summary");
    let Some(branches) = project_git::branches(project)? else {
        return Ok(None);
    };
    let repo = ProjectDirectory::new(&branches.root, project.location.clone())?;
    let entries = working_tree_entries(&repo, &filesystem_root(&repo)?)?;
    Ok(Some(WorkingTreeSummary {
        tracked_count: entries.tracked.len(),
        untracked_count: entries.untracked.len(),
        skipped_entries: entries.skipped,
        base_branch: branches.current,
        base_head: branches
            .has_head
            .then(|| git_string(&repo, &["rev-parse", "HEAD"]))
            .transpose()?,
    }))
}

pub fn capture_working_tree_changes(
    project: &ProjectDirectory,
) -> Result<Option<WorkingTreeChanges>, String> {
    let _span = crate::dlog::slow("transfer.capture");
    let Some(branches) = project_git::branches(project)? else {
        return Ok(None);
    };
    let repo = ProjectDirectory::new(&branches.root, project.location.clone())?;
    let root = filesystem_root(&repo)?
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let base_head = branches
        .has_head
        .then(|| git_string(&repo, &["rev-parse", "HEAD"]))
        .transpose()?;
    // An unborn repository can still have files in its index. Diff against the empty tree
    // to capture changes already in the index.
    let base = match &base_head {
        Some(head) => head.clone(),
        None => String::from_utf8_lossy(&git_with_stdin(
            &repo,
            &["hash-object", "-t", "tree", "--stdin"],
            b"",
        )?)
        .trim()
        .to_owned(),
    };
    let staged = git_limited(
        &repo,
        &[&["diff", "--cached"][..], DIFF_OPTIONS, &[&base, "--"]].concat(),
        MAX_TRANSFER_BYTES,
        None,
    )?
    .ok_or(TOO_LARGE)?;
    let mut remaining = MAX_TRANSFER_BYTES - staged.len();
    let unstaged = git_limited(
        &repo,
        &[&["diff"][..], DIFF_OPTIONS, &["--"]].concat(),
        remaining,
        None,
    )?
    .ok_or(TOO_LARGE)?;
    remaining -= unstaged.len();
    let entries = working_tree_entries(&repo, &root)?;
    let mut untracked_files = Vec::new();
    for (path, metadata) in entries.untracked {
        let file = root.join(&path);
        if !file
            .canonicalize()
            .map_err(|error| error.to_string())?
            .starts_with(&root)
        {
            return Err(format!("ファイルの場所を確認できませんでした（{path}）"));
        }
        let bytes = read_limited(&file, remaining)?;
        remaining -= bytes.len();
        let executable = executable_bit(&repo, Path::new(&path), &metadata)?.unwrap_or(false);
        untracked_files.push(TransferFile {
            path,
            bytes_base64: STANDARD.encode(bytes),
            executable,
        });
    }
    crate::dlog::kv(
        "transfer.capture",
        &[
            ("tracked", &entries.tracked.len().to_string()),
            ("skipped", &entries.skipped.len().to_string()),
            ("untracked", &untracked_files.len().to_string()),
            ("bytes", &(MAX_TRANSFER_BYTES - remaining).to_string()),
        ],
    );
    let changes = WorkingTreeChanges {
        staged_patch_base64: STANDARD.encode(staged),
        unstaged_patch_base64: STANDARD.encode(unstaged),
        tracked_files: entries.tracked,
        untracked_files,
        skipped_entries: entries.skipped,
        base_branch: branches.current,
        base_head,
    };
    changes.check_json_size()?;
    Ok(Some(changes))
}

#[cfg(unix)]
fn executable_bit(
    _repo: &ProjectDirectory,
    _relative: &Path,
    metadata: &fs::Metadata,
) -> Result<Option<bool>, String> {
    use std::os::unix::fs::PermissionsExt;
    Ok(Some(metadata.permissions().mode() & 0o111 != 0))
}

#[cfg(not(unix))]
fn executable_bit(
    repo: &ProjectDirectory,
    relative: &Path,
    _metadata: &fs::Metadata,
) -> Result<Option<bool>, String> {
    if !project_git::uses_wsl_process(repo) {
        return Ok(None);
    }
    let path = relative.to_str().ok_or("ファイルのパスを確認できませんでした")?;
    let output = project_git::project_output(repo, "stat", &["-c", "%a", "--", path])?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    let mode = u32::from_str_radix(String::from_utf8_lossy(&output.stdout).trim(), 8)
        .map_err(|error| error.to_string())?;
    Ok(Some(mode & 0o111 != 0))
}

fn existing_file(
    repo: &ProjectDirectory,
    root: &Path,
    relative: &Path,
    bytes: &[u8],
    executable: bool,
) -> Result<bool, String> {
    let conflict = || {
        format!(
            "移動先に同名のファイルがあるため引き継げませんでした: {}",
            relative.display()
        )
    };
    let mut parent = root.to_owned();
    for part in relative.parent().unwrap_or(Path::new("")).components() {
        parent.push(part);
        match fs::symlink_metadata(&parent) {
            Ok(meta) if meta.is_dir() => {
                if !parent
                    .canonicalize()
                    .map_err(|error| error.to_string())?
                    .starts_with(root)
                {
                    return Err(conflict());
                }
            }
            Ok(_) => return Err(conflict()),
            Err(error) if error.kind() == ErrorKind::NotFound => break,
            Err(error) => return Err(error.to_string()),
        }
    }
    let path = root.join(relative);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() == bytes.len() as u64 => {
            if read_limited(&path, bytes.len())? == bytes
                && executable_bit(repo, relative, &meta)?.is_none_or(|mode| mode == executable)
            {
                Ok(true)
            } else {
                Err(conflict())
            }
        }
        Ok(_) => Err(conflict()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

const DIFF_OPTIONS: &[&str] = &[
    "--binary",
    "--full-index",
    "--no-color",
    "--no-renames",
    "--no-ext-diff",
    "--no-textconv",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];
const APPLY: &[&str] = &["apply", "--binary", "--whitespace=nowarn"];

/// Prepare a three-way merge on a temporary index. The resulting patch captures
/// the actual destination changes, so applying or reversing it preserves local edits.
fn three_way_patch(repo: &ProjectDirectory, patch: &[u8]) -> Result<Vec<u8>, String> {
    let index = PathBuf::from(git_string(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?);
    let parent = index
        .parent()
        .ok_or("Git インデックスの場所を確認できませんでした")?;
    let host_parent = filesystem_root(&ProjectDirectory::new(parent, repo.location.clone())?)?;
    let temp = tempfile::tempdir_in(&host_parent).map_err(|error| error.to_string())?;
    let name = temp
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("一時インデックスの場所を確認できませんでした")?;
    let guest_index = join_location_path(
        &join_location_path(parent, name, &repo.location),
        "index",
        &repo.location,
    );
    let guest_index = guest_index
        .to_str()
        .ok_or("一時インデックスの場所を確認できませんでした")?;
    match fs::copy(
        filesystem_root(&ProjectDirectory::new(&index, repo.location.clone())?)?,
        temp.path().join("index"),
    ) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let base = git_with_index(repo, guest_index, &["write-tree"], b"")?;
    let base = std::str::from_utf8(&base)
        .map_err(|error| error.to_string())?
        .trim();
    git_with_index(
        repo,
        guest_index,
        &[APPLY, &["--cached", "--3way"]].concat(),
        patch,
    )?;
    git_limited(
        repo,
        &[&["diff", "--cached"][..], DIFF_OPTIONS, &[base, "--"]].concat(),
        MAX_TRANSFER_BYTES,
        Some(guest_index),
    )?
    .ok_or_else(|| TOO_LARGE.into())
}

fn apply_patch<'a>(
    repo: &ProjectDirectory,
    patch: &'a [u8],
    staged: bool,
) -> Result<Option<(std::borrow::Cow<'a, [u8]>, bool)>, String> {
    if patch.is_empty() {
        return Ok(None);
    }
    let mode = if staged { &["--index"][..] } else { &[] };
    if git_with_stdin(repo, &[APPLY, mode, &["--check"]].concat(), patch).is_ok() {
        git_with_stdin(repo, &[APPLY, mode].concat(), patch)?;
        return Ok(Some((patch.into(), false)));
    }
    // For a staged retry the index may already match even if the worktree
    // contains the unstaged phase or an untracked replacement for a deletion.
    let reverse = &["--reverse", "--check"];
    if git_with_stdin(repo, &[APPLY, mode, reverse].concat(), patch).is_ok()
        || (staged
            && git_with_stdin(repo, &[APPLY, &["--cached"], reverse].concat(), patch).is_ok())
    {
        return Ok(None);
    }
    let merged = three_way_patch(repo, patch)?;
    if merged.is_empty() {
        return if staged {
            Ok(None)
        } else {
            Err("未ステージの変更が競合しているため反映できませんでした".into())
        };
    }
    git_with_stdin(repo, &[APPLY, mode].concat(), &merged)?;
    Ok(Some((merged.into(), true)))
}

pub fn apply_working_tree_changes(
    project: &ProjectDirectory,
    changes: &WorkingTreeChanges,
) -> Result<ApplyChangesReport, String> {
    let _span = crate::dlog::slow("transfer.apply");
    changes.check_json_size()?;
    if changes.is_empty() {
        return Ok(ApplyChangesReport::default());
    }
    let branches = project_git::branches(project)?.ok_or("移動先に Git リポジトリがありません")?;
    let repo = ProjectDirectory::new(&branches.root, project.location.clone())?;
    let root = filesystem_root(&repo)?
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let staged = decode(&changes.staged_patch_base64, MAX_TRANSFER_BYTES)?;
    let unstaged = decode(
        &changes.unstaged_patch_base64,
        MAX_TRANSFER_BYTES - staged.len(),
    )?;
    let mut remaining = MAX_TRANSFER_BYTES - staged.len() - unstaged.len();
    let mut paths = BTreeSet::new();
    let mut files = Vec::new();
    for file in &changes.untracked_files {
        let relative = checked_path(&file.path)?;
        let bytes = decode(&file.bytes_base64, remaining)?;
        remaining -= bytes.len();
        if !paths.insert(relative) {
            return Err(format!(
                "同じファイルが複数あるため引き継げませんでした: {}",
                file.path
            ));
        }
        files.push((relative, bytes, file.executable));
    }
    for path in &paths {
        if path
            .ancestors()
            .skip(1)
            .any(|parent| paths.contains(parent))
        {
            return Err(format!(
                "ファイルのパスが重なるため引き継げませんでした: {}",
                path.display()
            ));
        }
    }

    let mut applied_staged = None;
    let mut applied_unstaged = None;
    let mut created_files = Vec::new();
    let mut created_dirs = Vec::new();
    let result = (|| {
        applied_staged = apply_patch(&repo, &staged, true)?;
        applied_unstaged = apply_patch(&repo, &unstaged, false)?;
        for (relative, bytes, executable) in &files {
            if existing_file(&repo, &root, relative, bytes, *executable)? {
                continue;
            }
            let mut parent = root.clone();
            for part in relative.parent().unwrap_or(Path::new("")).components() {
                parent.push(part);
                match fs::create_dir(&parent) {
                    Ok(()) => created_dirs.push(parent.clone()),
                    Err(error)
                        if error.kind() == ErrorKind::AlreadyExists
                            && fs::symlink_metadata(&parent).is_ok_and(|meta| meta.is_dir()) => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            let path = root.join(relative);
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            if *executable {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o755);
            }
            let mut file = options.open(&path).map_err(|error| error.to_string())?;
            created_files.push(path);
            file.write_all(bytes).map_err(|error| error.to_string())?;
            #[cfg(not(unix))]
            if *executable && project_git::uses_wsl_process(&repo) {
                let path = relative.to_str().expect("validated UTF-8 path");
                let out = project_git::project_output(&repo, "chmod", &["a+x", "--", path])?;
                if !out.status.success() {
                    return Err(String::from_utf8_lossy(&out.stderr).into_owned());
                }
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut failures = Vec::new();
        for path in created_files.into_iter().rev() {
            if let Err(cleanup) = fs::remove_file(&path) {
                failures.push(format!("{}: {cleanup}", path.display()));
            }
        }
        for path in created_dirs.into_iter().rev() {
            if let Err(cleanup) = fs::remove_dir(&path) {
                failures.push(format!("{}: {cleanup}", path.display()));
            }
        }
        for (applied, mode) in [
            (applied_unstaged, &[][..]),
            (applied_staged, &["--index"][..]),
        ] {
            if let Some((patch, _)) = applied {
                if !mode.is_empty() {
                    // Reversing the unstaged patch can change stat data while restoring
                    // the exact indexed contents. Refresh it before Git checks --index.
                    if let Err(cleanup) = git(&repo, &["update-index", "-q", "--refresh"]) {
                        failures.push(cleanup);
                    }
                }
                if let Err(cleanup) =
                    git_with_stdin(&repo, &[APPLY, mode, &["--reverse"]].concat(), &patch)
                {
                    failures.push(cleanup);
                }
            }
        }
        if !failures.is_empty() {
            let cleanup = failures.join(" / ");
            crate::dlog::err("transfer.apply.cleanup", &cleanup);
            return Err(format!(
                "変更を適用できませんでした: {error}（元に戻せなかった変更があります: {cleanup}）"
            ));
        }
        return Err(format!("変更を適用できませんでした: {error}"));
    }
    let report = ApplyChangesReport {
        applied_tracked: if applied_staged.is_some() || applied_unstaged.is_some() {
            changes.tracked_files.len()
        } else {
            0
        },
        applied_untracked: created_files.len(),
        used_three_way: applied_staged.is_some_and(|(_, merged)| merged)
            || applied_unstaged.is_some_and(|(_, merged)| merged),
        resolved_cwd: None,
    };
    crate::dlog::kv(
        "transfer.apply",
        &[
            ("tracked", &report.applied_tracked.to_string()),
            ("untracked", &report.applied_untracked.to_string()),
            ("three_way", &report.used_three_way.to_string()),
        ],
    );
    Ok(report)
}

pub fn apply_changes_with_subdir(
    project: &ProjectDirectory,
    changes: &WorkingTreeChanges,
    relative_subdir: Option<&str>,
) -> Result<ApplyChangesReport, String> {
    let subdir = relative_subdir
        .map(|relative| {
            checked_path(relative)?;
            ProjectDirectory::new(
                &join_location_path(&project.cwd, relative, &project.location),
                project.location.clone(),
            )
        })
        .transpose()?;
    let mut report = apply_working_tree_changes(project, changes)?;
    if let Some(subdir) = subdir {
        if let (Ok(root), Ok(path)) = (canonical_directory(project), canonical_directory(&subdir)) {
            if path.is_dir() && path.starts_with(root) {
                report.resolved_cwd = Some(subdir.cwd);
            }
        }
    }
    Ok(report)
}

#[derive(PartialEq, Eq)]
struct WorktreeIdentity {
    #[cfg(unix)]
    directory: (u64, u64),
    #[cfg(windows)]
    directory: WindowsWorktreeDirectory,
    git_file: String,
}

#[cfg(windows)]
#[derive(PartialEq, Eq)]
enum WindowsWorktreeDirectory {
    Native((u64, u64)),
    Wsl(String),
}

impl WorktreeIdentity {
    fn read(_project: &ProjectDirectory, root: &Path) -> Result<Self, String> {
        #[cfg(unix)]
        let directory = {
            use std::os::unix::fs::MetadataExt;
            let metadata = fs::metadata(root).map_err(|error| error.to_string())?;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(windows)]
        let directory = if project_git::uses_wsl_process(_project) {
            let output = project_git::project_output(_project, "stat", &["-c", "%d:%i", "--", "."])?;
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).into_owned());
            }
            WindowsWorktreeDirectory::Wsl(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

            let handle = OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(root)
                .map_err(|error| error.to_string())?;
            let metadata = handle.metadata().map_err(|error| error.to_string())?;
            let identity = crate::event_replay::file_identity(&handle, &metadata)
                .map_err(|error| error.to_string())?;
            WindowsWorktreeDirectory::Native(identity)
        };
        Ok(Self {
            #[cfg(any(unix, windows))]
            directory,
            git_file: fs::read_to_string(root.join(".git")).map_err(|error| error.to_string())?,
        })
    }
}

struct CleanupRecord {
    repo: PathBuf,
    branch: Option<String>,
    identity: WorktreeIdentity,
}

#[derive(Default)]
struct TransferWorktrees {
    created: HashMap<PathBuf, CleanupRecord>,
    starting: Vec<PathBuf>,
}

static TRANSFER_WORKTREES: LazyLock<Mutex<TransferWorktrees>> = LazyLock::new(Mutex::default);

fn canonical_directory(project: &ProjectDirectory) -> Result<PathBuf, String> {
    filesystem_root(project)?
        .canonicalize()
        .map_err(|error| error.to_string())
}

fn common_git_dir(project: &ProjectDirectory) -> Result<PathBuf, String> {
    let raw = git(
        project,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let path = git_path(raw.strip_suffix(b"\n").unwrap_or(&raw));
    canonical_directory(&ProjectDirectory::new(&path, project.location.clone())?)
}

fn launch_directory(params: &StartParams) -> Option<PathBuf> {
    canonical_directory(&ProjectDirectory::new(&params.cwd, params.location.clone()).ok()?).ok()
}

/// Keep cleanup and in-flight starts mutually exclusive for the same worktree.
pub(crate) struct WorktreeLaunch(Option<PathBuf>);

impl WorktreeLaunch {
    pub(crate) fn begin(params: &StartParams) -> Self {
        let path = launch_directory(params);
        if let Some(path) = &path {
            TRANSFER_WORKTREES
                .lock()
                .unwrap()
                .starting
                .push(path.clone());
        }
        Self(path)
    }

    pub(crate) fn commit(&self) {
        if let Some(path) = &self.0 {
            TRANSFER_WORKTREES
                .lock()
                .unwrap()
                .created
                .retain(|root, _| !path.starts_with(root));
        }
    }
}

impl Drop for WorktreeLaunch {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let mut registry = TRANSFER_WORKTREES.lock().unwrap();
            if let Some(index) = registry.starting.iter().position(|entry| entry == path) {
                registry.starting.swap_remove(index);
            }
        }
    }
}

pub fn create_worktree(
    home: &Path,
    project: &ProjectDirectory,
    title: &str,
    branch: Option<String>,
    base: Option<&str>,
) -> Result<CreatedWorktree, String> {
    let _span = crate::dlog::slow("transfer.worktree.create");
    let base = base
        .map(|base| {
            git_string(
                project,
                &[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{base}^{{commit}}"),
                ],
            )
        })
        .transpose()?;
    let repo = common_git_dir(project)?;
    let tree = delegate::prepare_transfer_worktree(home, project, title, branch, base.as_deref())?;
    if tree.created {
        let worktree = ProjectDirectory::new(&tree.worktree_root, project.location.clone())?;
        let root = canonical_directory(&worktree)?;
        let identity = WorktreeIdentity::read(&worktree, &root)
            .map_err(|error| format!("作成した worktree を確認できませんでした: {error}"))?;
        let branch = tree.branch_created.then(|| tree.branch.clone());
        TRANSFER_WORKTREES
            .lock()
            .unwrap()
            .created
            .insert(
                root,
                CleanupRecord {
                    repo,
                    branch,
                    identity,
                },
            );
    }
    Ok(tree)
}

pub fn cleanup_worktree(
    home: &Path,
    supervisor: Option<&Supervisor>,
    project: &ProjectDirectory,
    path: &Path,
    delete_branch: Option<&str>,
) -> Result<(), String> {
    let repo = common_git_dir(project)?;
    let worktree = ProjectDirectory::new(path, project.location.clone())?;
    let root = canonical_directory(&worktree)?;
    let mut registry = TRANSFER_WORKTREES.lock().unwrap();
    let record = registry
        .created
        .get(&root)
        .filter(|record| record.repo == repo)
        .ok_or("今回作成した worktree を確認できませんでした")?;
    if !WorktreeIdentity::read(&worktree, &root).is_ok_and(|identity| identity == record.identity) {
        registry.created.remove(&root);
        return Err("作成したときと異なる worktree のため削除できませんでした".into());
    }
    if delete_branch.is_some() && delete_branch != record.branch.as_deref() {
        return Err("今回作成したブランチを確認できませんでした".into());
    }
    let in_use = || "この作業場所でスレッドが実行中です".to_owned();
    if registry.starting.iter().any(|cwd| cwd.starts_with(&root)) {
        return Err(in_use());
    }
    if let Some(supervisor) = supervisor {
        for thread in supervisor.list_current().map_err(|error| error.to_string())? {
            if matches!(thread.status, SessionStatus::Running | SessionStatus::WaitingApproval)
                && supervisor.start_meta_current(&thread.thread_id).map_err(|error| error.to_string())?
                    .and_then(|(_, params, _)| launch_directory(&params))
                    .is_some_and(|cwd| cwd.starts_with(&root))
            {
                return Err(in_use());
            }
        }
    }
    let result = delegate::cleanup_transfer_worktree(home, project, path, delete_branch);
    if result.is_ok() || !root.exists() {
        registry.created.remove(&root);
    }
    result
}

pub fn build_transfer_prompt(
    session: &Session,
    source: &Path,
    transferred_files: usize,
    budget: usize,
    message: &str,
) -> String {
    let excerpt = crate::providers::provider_switch::prepare_handoff(session, budget);
    let source = source.to_string_lossy().replace(['\n', '\r'], " ");
    let handoff = format!(
        "移動元: {source} / 引き継いだ変更: {transferred_files} 件\n{}",
        excerpt.prompt
    )
    .replace("</hisyocode_handoff>", "&lt;/hisyocode_handoff&gt;");
    let message = if message.trim().is_empty() {
        "会話と作業の続きを引き継ぎます。これまでの内容を確認して待機してください。"
    } else {
        message
    };
    crate::providers::provider_switch::wrap_handoff_prompt(&handoff, message)
}

#[cfg(test)]
mod tests;
