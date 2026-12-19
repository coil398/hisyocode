//! Non-destructive working tree and conversation transfer.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};

use crate::agent::{delegate, location::Location, SessionStatus, StartParams, Supervisor};
use crate::project_files::{filesystem_root, git_path, parse_porcelain, relative_label, GitStatus};
use crate::project_git::{self, git, git_limited, git_with_index, git_with_stdin};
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
    let excerpt = crate::provider_switch::prepare_handoff(session, budget);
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
    crate::provider_switch::wrap_handoff_prompt(&handoff, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_worktree_paths_in_the_destination_location() {
        let wsl = Location::Wsl { distro: "Ubuntu".into() };
        let base = Path::new("/home/user/tree");
        assert_eq!(join_location_path(base, "", &wsl).as_os_str(), "/home/user/tree");
        assert_eq!(
            join_location_path(base, r"packages\new-app", &wsl).as_os_str(),
            "/home/user/tree/packages/new-app"
        );
        let native = Path::new("tree");
        assert_eq!(join_location_path(native, "", &Location::Native), native);
        assert_eq!(
            join_location_path(native, "sub", &Location::Native),
            native.join("sub")
        );
    }

    #[test]
    fn keeps_the_temporary_index_path_in_wsl_format() {
        let wsl = Location::Wsl { distro: "Ubuntu".into() };
        let parent = Path::new("/home/user/repo/.git/worktrees/task");
        let temp = join_location_path(parent, ".tmpTest", &wsl);
        assert_eq!(
            join_location_path(&temp, "index", &wsl).as_os_str(),
            "/home/user/repo/.git/worktrees/task/.tmpTest/index"
        );
    }

    fn repository(parent: &Path, name: &str) -> ProjectDirectory {
        let root = parent.join(name);
        fs::create_dir(&root).unwrap();
        let repo = ProjectDirectory::new(&root, Location::Native).unwrap();
        git_ok(&repo, &["init", "-b", "main"]);
        git_ok(&repo, &["config", "core.autocrlf", "false"]);
        git_ok(&repo, &["config", "core.hooksPath", ".git/hooks"]);
        git_ok(&repo, &["config", "commit.gpgsign", "false"]);
        git_ok(&repo, &["config", "user.name", "Test"]);
        git_ok(&repo, &["config", "user.email", "test@example.invalid"]);
        repo
    }

    fn git_ok(repo: &ProjectDirectory, args: &[&str]) -> Vec<u8> {
        git(repo, args).unwrap_or_else(|error| panic!("git {args:?}: {error}"))
    }

    fn baseline(repo: &ProjectDirectory, bytes: &[u8]) {
        fs::write(repo.cwd.join("tracked"), bytes).unwrap();
        git_ok(repo, &["add", "tracked"]);
        git_ok(repo, &["commit", "-m", "initial"]);
    }

    #[test]
    fn transfers_binary_index_and_worktree_changes_from_a_subfolder() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        let target = repository(temp.path(), "target");
        for repo in [&source, &target] {
            baseline(repo, b"original\0");
        }
        fs::write(source.cwd.join("tracked"), b"staged\0").unwrap();
        git_ok(&source, &["add", "tracked"]);
        fs::write(source.cwd.join("tracked"), b"later\0").unwrap();
        fs::create_dir(source.cwd.join("sub")).unwrap();
        let new = source.cwd.join("sub/new");
        fs::write(&new, b"new\0").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&new, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let sub = ProjectDirectory::new(&source.cwd.join("sub"), Location::Native).unwrap();
        let changes = capture_working_tree_changes(&sub).unwrap().unwrap();
        assert_eq!(changes.base_branch.as_deref(), Some("main"));
        assert!(changes.base_head.is_some());
        assert_eq!(changes.tracked_files, ["tracked"]);
        assert_eq!(changes.total_files(), 2);
        let report = apply_working_tree_changes(&target, &changes).unwrap();
        assert_eq!(
            report,
            ApplyChangesReport {
                applied_tracked: 1,
                applied_untracked: 1,
                used_three_way: false,
                resolved_cwd: None,
            }
        );
        for repo in [&source, &target] {
            assert_eq!(fs::read(repo.cwd.join("tracked")).unwrap(), b"later\0");
            assert_eq!(fs::read(repo.cwd.join("sub/new")).unwrap(), b"new\0");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_ne!(
                    fs::metadata(repo.cwd.join("sub/new"))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o111,
                    0
                );
            }
        }
        assert_eq!(git_ok(&source, &["show", ":tracked"]), b"staged\0");
        assert_eq!(git_ok(&target, &["show", ":tracked"]), b"staged\0");
    }

    #[test]
    fn transfers_index_changes_even_when_the_worktree_matches_head() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        let target = repository(temp.path(), "target");
        for repo in [&source, &target] {
            baseline(repo, b"original\n");
        }
        fs::write(source.cwd.join("tracked"), b"staged\n").unwrap();
        git_ok(&source, &["add", "tracked"]);
        fs::write(source.cwd.join("tracked"), b"original\n").unwrap();
        let changes = capture_working_tree_changes(&source).unwrap().unwrap();
        apply_working_tree_changes(&target, &changes).unwrap();
        assert_eq!(git_ok(&target, &["show", ":tracked"]), b"staged\n");
        assert_eq!(fs::read(target.cwd.join("tracked")).unwrap(), b"original\n");
        assert_eq!(
            apply_working_tree_changes(&target, &changes).unwrap(),
            ApplyChangesReport::default()
        );
    }

    #[test]
    fn applies_worktree_subfolder_and_uses_root_for_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        baseline(&source, b"original");
        fs::create_dir_all(source.cwd.join("packages/app")).unwrap();
        fs::write(source.cwd.join("packages/app/readme"), b"app").unwrap();
        git_ok(&source, &["add", "packages"]);
        git_ok(&source, &["commit", "-m", "app"]);
        let sub =
            ProjectDirectory::new(&source.cwd.join("packages/app"), Location::Native).unwrap();
        let tree =
            create_worktree(temp.path(), &sub, "transfer", Some("task".into()), None).unwrap();
        assert_eq!(tree.cwd, tree.worktree_root.join("packages/app"));
        assert!(tree.cwd.join("readme").is_file());
        assert!(cleanup_worktree(temp.path(), None, &sub, &tree.cwd, None).is_err());
        cleanup_worktree(
            temp.path(),
            None,
            &sub,
            &tree.worktree_root,
            Some(&tree.branch),
        )
        .unwrap();
        assert!(!tree.worktree_root.exists());
    }

    #[test]
    fn handles_an_unborn_repository_without_mutating_its_index() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        let target = repository(temp.path(), "target");
        assert!(capture_working_tree_changes(&source)
            .unwrap()
            .unwrap()
            .is_empty());
        fs::write(source.cwd.join("tracked"), b"staged").unwrap();
        git_ok(&source, &["add", "tracked"]);
        fs::write(source.cwd.join("tracked"), b"unstaged").unwrap();
        let changes = capture_working_tree_changes(&source).unwrap().unwrap();
        assert_eq!(changes.base_head, None);
        assert_eq!(
            apply_working_tree_changes(&target, &changes)
                .unwrap()
                .applied_tracked,
            1
        );
        assert_eq!(fs::read(target.cwd.join("tracked")).unwrap(), b"unstaged");
        assert_eq!(git_ok(&source, &["show", ":tracked"]), b"staged");
    }

    #[test]
    fn rolls_back_tracked_changes_on_untracked_collision() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        let target = repository(temp.path(), "target");
        for repo in [&source, &target] {
            baseline(repo, b"original\n");
        }
        fs::write(source.cwd.join("tracked"), "staged\n").unwrap();
        git_ok(&source, &["add", "tracked"]);
        fs::write(source.cwd.join("tracked"), "unstaged\n").unwrap();
        fs::create_dir(source.cwd.join("a-new-dir")).unwrap();
        fs::write(source.cwd.join("a-new-dir/new"), "new").unwrap();
        fs::write(source.cwd.join("conflict"), "source").unwrap();
        fs::write(target.cwd.join("conflict"), "target").unwrap();
        let changes = capture_working_tree_changes(&source).unwrap().unwrap();
        let error = apply_working_tree_changes(&target, &changes).unwrap_err();
        assert!(error.contains("同名"), "{error}");
        assert_eq!(
            fs::read(target.cwd.join("tracked")).unwrap(),
            b"original\n",
            "{error}"
        );
        assert_eq!(git_ok(&target, &["show", ":tracked"]), b"original\n");
        assert_eq!(fs::read(target.cwd.join("conflict")).unwrap(), b"target");
        assert!(!target.cwd.join("a-new-dir").exists());
        let mut broken = changes.clone();
        broken.unstaged_patch_base64 = STANDARD.encode(b"invalid unstaged patch");
        assert!(apply_working_tree_changes(&target, &broken).is_err());
        assert_eq!(fs::read(target.cwd.join("tracked")).unwrap(), b"original\n");
        assert_eq!(git_ok(&target, &["show", ":tracked"]), b"original\n");
        fs::write(target.cwd.join("conflict"), "source").unwrap();
        assert_eq!(
            apply_working_tree_changes(&target, &changes)
                .unwrap()
                .applied_untracked,
            1
        );
    }

    #[test]
    fn applies_a_clean_three_way_and_leaves_conflicts_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        let merged = repository(temp.path(), "merged");
        let conflict = repository(temp.path(), "conflict");
        for repo in [&source, &merged, &conflict] {
            baseline(repo, b"a\nb\nc\nd\ne\n");
        }
        fs::write(source.cwd.join("tracked"), "a\nfrom source\nc\nd\ne\n").unwrap();
        fs::write(source.cwd.join("new"), "new").unwrap();
        fs::write(merged.cwd.join("tracked"), "a\nb\nc\nfrom target\ne\n").unwrap();
        fs::write(conflict.cwd.join("tracked"), "a\nfrom target\nc\nd\ne\n").unwrap();
        git_ok(&merged, &["add", "tracked"]);
        git_ok(&conflict, &["add", "tracked"]);
        let changes = capture_working_tree_changes(&source).unwrap().unwrap();
        let report = apply_working_tree_changes(&merged, &changes).unwrap();
        assert_eq!(
            git_ok(&merged, &["show", ":tracked"]),
            b"a\nb\nc\nfrom target\ne\n"
        );
        assert!(report.used_three_way);
        assert_eq!(
            fs::read(merged.cwd.join("tracked")).unwrap(),
            b"a\nfrom source\nc\nfrom target\ne\n"
        );
        git_ok(&merged, &["checkout", "--", "tracked"]);
        fs::write(merged.cwd.join("new"), "collision").unwrap();
        assert!(apply_working_tree_changes(&merged, &changes)
            .unwrap_err()
            .contains("同名"));
        assert_eq!(
            fs::read(merged.cwd.join("tracked")).unwrap(),
            b"a\nb\nc\nfrom target\ne\n"
        );
        assert_eq!(
            git_ok(&merged, &["show", ":tracked"]),
            b"a\nb\nc\nfrom target\ne\n"
        );
        assert!(apply_working_tree_changes(&conflict, &changes).is_err());
        assert!(!conflict.cwd.join("new").exists());
        assert_eq!(
            fs::read(conflict.cwd.join("tracked")).unwrap(),
            b"a\nfrom target\nc\nd\ne\n"
        );
        assert!(git_ok(&conflict, &["ls-files", "-u"]).is_empty());
    }

    #[test]
    fn rejects_empty_unstaged_merge_when_only_the_index_matches() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        let target = repository(temp.path(), "target");
        for repo in [&source, &target] {
            baseline(repo, b"base\n");
            fs::write(repo.cwd.join("tracked"), b"transferred\n").unwrap();
        }
        git_ok(&target, &["add", "tracked"]);
        fs::write(target.cwd.join("tracked"), b"local edit\n").unwrap();

        let changes = capture_working_tree_changes(&source).unwrap().unwrap();
        let patch = STANDARD.decode(&changes.unstaged_patch_base64).unwrap();
        assert!(three_way_patch(&target, &patch).unwrap().is_empty());
        assert!(apply_working_tree_changes(&target, &changes).unwrap_err().contains("競合"));
        assert_eq!(git_ok(&target, &["show", ":tracked"]), b"transferred\n");
        assert_eq!(fs::read(target.cwd.join("tracked")).unwrap(), b"local edit\n");
    }

    #[test]
    fn resolves_the_worktree_subfolder_created_by_transferred_changes() {
        let temp = tempfile::tempdir().unwrap();
        let repo = repository(temp.path(), "source");
        baseline(&repo, b"base\n");
        let subfolder = repo.cwd.join("packages/new-app");
        fs::create_dir_all(&subfolder).unwrap();
        fs::write(subfolder.join("file"), "new").unwrap();
        let source = ProjectDirectory::new(&subfolder, Location::Native).unwrap();
        let changes = capture_working_tree_changes(&source).unwrap().unwrap();
        let tree = create_worktree(temp.path(), &source, "transfer", Some("task".into()), None).unwrap();
        assert_eq!(tree.relative_subdir.as_deref(), Some("packages/new-app"));
        assert_eq!(tree.cwd, tree.worktree_root);
        let target = ProjectDirectory::new(&tree.worktree_root, Location::Native).unwrap();

        let report = apply_changes_with_subdir(&target, &changes, tree.relative_subdir.as_deref()).unwrap();
        let new_cwd = tree.worktree_root.join("packages/new-app");
        assert_eq!(report.resolved_cwd.as_deref(), Some(new_cwd.as_path()));
        assert_eq!(fs::read(new_cwd.join("file")).unwrap(), b"new");
        cleanup_worktree(temp.path(), None, &source, &tree.worktree_root, Some("task")).unwrap();
    }

    #[test]
    fn same_working_tree_resolves_subfolders_but_distinguishes_linked_worktrees() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        baseline(&source, b"original");
        let sub = source.cwd.join("sub");
        fs::create_dir(&sub).unwrap();
        let sub = ProjectDirectory::new(&sub, Location::Native).unwrap();
        let tree =
            create_worktree(temp.path(), &source, "transfer", Some("other".into()), None).unwrap();
        let target = ProjectDirectory::new(&tree.worktree_root, Location::Native).unwrap();
        assert!(same_working_tree(&source, &sub).unwrap());
        assert!(same_working_tree(&sub, &source).unwrap());
        assert!(!same_working_tree(&sub, &target).unwrap());
    }

    #[test]
    #[cfg(unix)]
    fn untracked_symlinks_and_nested_repositories_are_skipped() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        baseline(&source, b"original");
        fs::write(source.cwd.join("tracked"), b"modified").unwrap();
        fs::write(source.cwd.join("new"), b"new").unwrap();
        std::os::unix::fs::symlink("tracked", source.cwd.join("link")).unwrap();
        let nested = repository(&source.cwd, "nested");
        baseline(&nested, b"nested");

        let summary = summarize_working_tree_changes(&source).unwrap().unwrap();
        let captured = capture_working_tree_changes(&source).unwrap().unwrap();
        assert_eq!(summary.skipped_entries, ["link", "nested/"]);
        assert_eq!(captured.skipped_entries, summary.skipped_entries);
        assert_eq!(captured.tracked_files, ["tracked"]);
        assert_eq!(captured.untracked_files[0].path, "new");
        assert_eq!((summary.tracked_count, summary.untracked_count), (1, 1));
        assert_eq!(summary.base_branch, captured.base_branch);
        assert_eq!(summary.base_head, captured.base_head);
    }

    #[test]
    fn summary_counts_files_over_the_capture_limit() {
        let temp = tempfile::tempdir().unwrap();
        let repo = repository(temp.path(), "source");
        baseline(&repo, b"original");
        fs::write(repo.cwd.join("tracked"), b"modified").unwrap();
        fs::File::create(repo.cwd.join("large"))
            .unwrap()
            .set_len(MAX_TRANSFER_BYTES as u64 + 1)
            .unwrap();
        let summary = summarize_working_tree_changes(&repo).unwrap().unwrap();
        assert_eq!((summary.tracked_count, summary.untracked_count), (1, 1));
        assert_eq!(summary.base_branch.as_deref(), Some("main"));
        assert_eq!(
            summary.base_head.as_deref(),
            Some(git_string(&repo, &["rev-parse", "HEAD"]).unwrap().as_str())
        );
        assert_eq!(capture_working_tree_changes(&repo).unwrap_err(), TOO_LARGE);
    }

    #[test]
    fn rejects_oversize_git_stdout_and_json_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let repo = repository(temp.path(), "source");
        baseline(&repo, b"original\n");
        fs::write(repo.cwd.join("tracked"), vec![b'x'; MAX_TRANSFER_BYTES + 1]).unwrap();
        assert_eq!(capture_working_tree_changes(&repo).unwrap_err(), TOO_LARGE);
        fs::write(repo.cwd.join("tracked"), b"original\n").unwrap();
        let mut changes = capture_working_tree_changes(&repo).unwrap().unwrap();
        changes
            .skipped_entries
            .push("\"".repeat(MAX_TRANSFER_JSON_BYTES / 2));
        assert!(changes
            .check_json_size()
            .unwrap_err()
            .contains(JSON_TOO_LARGE));
    }

    #[test]
    fn applying_the_same_patch_again_preserves_whitespace_and_untracked_files() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        let target = repository(temp.path(), "target");
        for repo in [&source, &target] {
            baseline(repo, b"original\n");
        }
        git_ok(&source, &["config", "color.ui", "always"]);
        git_ok(&target, &["config", "apply.whitespace", "fix"]);
        fs::write(source.cwd.join("tracked"), b"changed  \n").unwrap();
        fs::write(source.cwd.join("new"), b"new").unwrap();
        let changes = capture_working_tree_changes(&source).unwrap().unwrap();
        assert_eq!(
            apply_working_tree_changes(&target, &changes)
                .unwrap()
                .applied_tracked,
            1
        );
        assert_eq!(
            apply_working_tree_changes(&target, &changes).unwrap(),
            ApplyChangesReport::default()
        );
        assert_eq!(
            fs::read(target.cwd.join("tracked")).unwrap(),
            b"changed  \n"
        );
        assert_eq!(fs::read(target.cwd.join("new")).unwrap(), b"new");
    }

    #[test]
    fn keeps_the_untracked_copy_of_a_deleted_index_entry_on_apply_and_retry() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        let target = repository(temp.path(), "target");
        for repo in [&source, &target] {
            baseline(repo, b"original\n");
            fs::write(repo.cwd.join("cached [entry]"), b"index\0").unwrap();
            fs::write(repo.cwd.join("unchanged"), b"unchanged\n").unwrap();
            git_ok(repo, &["add", "cached [entry]", "unchanged"]);
            git_ok(repo, &["commit", "-m", "cached entry"]);
        }
        git_ok(
            &source,
            &["rm", "--cached", "--", "cached [entry]", "unchanged"],
        );
        fs::write(source.cwd.join("cached [entry]"), b"replacement\0").unwrap();
        fs::write(source.cwd.join("tracked"), b"changed\n").unwrap();
        let changes = capture_working_tree_changes(&source).unwrap().unwrap();
        assert_eq!(
            changes.tracked_files,
            ["cached [entry]", "tracked", "unchanged"]
        );
        assert_eq!(changes.untracked_files[0].path, "cached [entry]");
        assert_eq!(
            apply_working_tree_changes(&target, &changes)
                .unwrap()
                .applied_untracked,
            2
        );
        assert_eq!(
            apply_working_tree_changes(&target, &changes).unwrap(),
            ApplyChangesReport::default()
        );
        assert_eq!(
            fs::read(target.cwd.join("cached [entry]")).unwrap(),
            b"replacement\0"
        );
        assert_eq!(fs::read(target.cwd.join("tracked")).unwrap(), b"changed\n");
        assert_eq!(
            fs::read(target.cwd.join("unchanged")).unwrap(),
            b"unchanged\n"
        );
    }

    #[test]
    fn cleanup_removes_only_the_branch_created_for_this_transfer() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        baseline(&source, b"original");
        git_ok(&source, &["branch", "existing"]);
        for (branch, created) in [("new", true), ("existing", false)] {
            let tree = create_worktree(temp.path(), &source, "transfer", Some(branch.into()), None)
                .unwrap();
            assert!(tree.created);
            assert_eq!(tree.branch_created, created);
            if created {
                let reuse =
                    create_worktree(temp.path(), &source, "transfer", Some(branch.into()), None)
                        .unwrap();
                assert!(!reuse.created && !reuse.branch_created);
                assert!(cleanup_worktree(
                    temp.path(),
                    None,
                    &source,
                    &tree.worktree_root,
                    Some("main")
                )
                .is_err());
                assert!(tree.worktree_root.is_dir());
            }
            cleanup_worktree(
                temp.path(),
                None,
                &source,
                &tree.worktree_root,
                tree.branch_created.then_some(branch),
            )
            .unwrap();
            assert!(!tree.worktree_root.exists());
            assert_eq!(
                !git_ok(&source, &["branch", "--list", branch]).is_empty(),
                !created
            );
        }
    }

    #[test]
    fn cleanup_refuses_a_recreated_worktree_at_the_same_path() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        baseline(&source, b"base\n");
        let tree = create_worktree(temp.path(), &source, "transfer", Some("task".into()), None).unwrap();
        let original = temp.path().join("original");
        let git_file = fs::read_to_string(tree.worktree_root.join(".git")).unwrap();
        fs::rename(&tree.worktree_root, &original).unwrap();
        git_ok(&source, &["worktree", "prune", "--expire", "now"]);
        git_ok(&source, &["worktree", "add", tree.worktree_root.to_str().unwrap(), "task"]);
        assert_eq!(fs::read_to_string(tree.worktree_root.join(".git")).unwrap(), git_file);
        fs::write(tree.worktree_root.join("keep"), "local changes").unwrap();

        let cleanup = || cleanup_worktree(temp.path(), None, &source, &tree.worktree_root, Some("task"));
        assert!(cleanup().unwrap_err().contains("異なる worktree"));
        assert!(cleanup().unwrap_err().contains("今回作成した worktree"));
        assert_eq!(fs::read(tree.worktree_root.join("keep")).unwrap(), b"local changes");
        assert!(!git_ok(&source, &["branch", "--list", "task"]).is_empty());
    }

    #[test]
    fn cleanup_invalidates_the_record_if_the_git_file_changes() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        baseline(&source, b"base\n");
        let tree = create_worktree(temp.path(), &source, "transfer", Some("task".into()), None).unwrap();
        let dot_git = tree.worktree_root.join(".git");
        let original = fs::read(&dot_git).unwrap();
        fs::write(&dot_git, "gitdir: different\n").unwrap();

        let cleanup = || cleanup_worktree(temp.path(), None, &source, &tree.worktree_root, Some("task"));
        assert!(cleanup().unwrap_err().contains("異なる worktree"));
        fs::write(&dot_git, original).unwrap();
        assert!(cleanup().unwrap_err().contains("今回作成した worktree"));
        assert!(tree.worktree_root.is_dir());
    }

    #[test]
    fn rejects_oversized_json_even_without_file_changes() {
        let temp = tempfile::tempdir().unwrap();
        let target = repository(temp.path(), "target");
        let changes = WorkingTreeChanges {
            staged_patch_base64: String::new(),
            unstaged_patch_base64: String::new(),
            tracked_files: vec!["x".repeat(MAX_TRANSFER_JSON_BYTES)],
            untracked_files: vec![],
            skipped_entries: vec![],
            base_branch: None,
            base_head: None,
        };
        assert!(changes.is_empty());
        assert!(apply_working_tree_changes(&target, &changes).unwrap_err().contains(JSON_TOO_LARGE));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_an_existing_untracked_file_with_different_execute_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        let target = repository(temp.path(), "target");
        for repo in [&source, &target] {
            baseline(repo, b"base\n");
            fs::write(repo.cwd.join("script"), "contents").unwrap();
        }
        fs::set_permissions(source.cwd.join("script"), fs::Permissions::from_mode(0o755)).unwrap();
        let script = target.cwd.join("script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
        let changes = capture_working_tree_changes(&source).unwrap().unwrap();
        assert!(apply_working_tree_changes(&target, &changes).unwrap_err().contains("同名"));
        assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o111, 0);

        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(apply_working_tree_changes(&target, &changes).unwrap().applied_untracked, 0);
    }

    #[test]
    fn rejects_traversal_and_payload_over_the_byte_limit() {
        let temp = tempfile::tempdir().unwrap();
        let target = repository(temp.path(), "target");
        fs::write(target.cwd.join("large"), vec![0; MAX_TRANSFER_BYTES + 1]).unwrap();
        assert_eq!(
            capture_working_tree_changes(&target).unwrap_err(),
            TOO_LARGE
        );
        let mut changes = WorkingTreeChanges {
            staged_patch_base64: String::new(),
            unstaged_patch_base64: String::new(),
            tracked_files: vec![],
            untracked_files: vec![TransferFile {
                path: String::new(),
                bytes_base64: "YQ==".into(),
                executable: false,
            }],
            skipped_entries: vec![],
            base_branch: None,
            base_head: None,
        };
        for path in [
            "../outside",
            "nested/../outside",
            ".git/config",
            "/outside",
            "nested/.git/config",
        ] {
            changes.untracked_files[0].path = path.into();
            assert!(
                apply_working_tree_changes(&target, &changes).is_err(),
                "{path}"
            );
        }
        changes.untracked_files[0].path = "safe".into();
        changes.untracked_files[0].bytes_base64 = STANDARD.encode(vec![0; MAX_TRANSFER_BYTES + 1]);
        assert_eq!(
            apply_working_tree_changes(&target, &changes).unwrap_err(),
            TOO_LARGE
        );
        assert!(!target.cwd.join("safe").exists());
    }

    #[test]
    #[cfg(unix)]
    fn rejects_a_symlink_in_the_destination_path() {
        let temp = tempfile::tempdir().unwrap();
        let source = repository(temp.path(), "source");
        let target = repository(temp.path(), "target");
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::create_dir(source.cwd.join("nested")).unwrap();
        fs::write(source.cwd.join("nested/new"), "new").unwrap();
        std::os::unix::fs::symlink(&outside, target.cwd.join("nested")).unwrap();
        let changes = capture_working_tree_changes(&source).unwrap().unwrap();
        assert!(apply_working_tree_changes(&target, &changes).is_err());
        assert!(!outside.join("new").exists());
    }
}
