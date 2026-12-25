use super::*;

#[derive(serde::Deserialize, serde::Serialize)]
pub struct WorkingDiff {
    pub files: Vec<FileDiff>,
    #[serde(skip)]
    pub watch: HashSet<PathBuf>,
    pub patches: Vec<PatchUpdate>,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub struct Refresh {
    pub branches: Branches,
    pub diff: Option<Result<WorkingDiff, String>>,
    /// 同じ `git status` の一覧。この PC で直接読んだときだけ入る。
    #[serde(skip)]
    pub changes: Option<Vec<WorkingChange>>,
}

pub(super) const PATCH_OPTIONS: [&str; 4] = ["--no-ext-diff", "--no-textconv", "--no-color", "--no-indent-heuristic"];

#[derive(serde::Deserialize, serde::Serialize)]
pub struct PatchRequest {
    pub path: PathBuf,
    pub version: String,
    pub open: bool,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub struct UntrackedPatch {
    pub version: String,
    pub result: Result<FileDiff, String>,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub enum PatchUpdate {
    Unchanged,
    Invalidated,
    Loaded(UntrackedPatch),
}

pub fn refresh(project: &ProjectDirectory, with_diff: bool, patches: &[PatchRequest]) -> Result<Option<Refresh>, String> {
    if uses_wsl_process(project) {
        return wsl_refresh(project, with_diff, patches);
    }
    let Some((branches, status, git_dir, changes)) = native_branches(project)? else { return Ok(None) };
    let diff = with_diff.then(|| native_diff(project, &branches, status, git_dir, patches));
    Ok(Some(Refresh { branches, diff, changes: Some(changes) }))
}

fn native_diff(
    project: &ProjectDirectory,
    branches: &Branches,
    status: Status,
    git_dir: PathBuf,
    patches: &[PatchRequest],
) -> Result<WorkingDiff, String> {
    let repo = ProjectDirectory::new(&branches.root, project.location.clone())?;
    let tracked = if branches.has_head && status.values().all(|status| *status == GitStatus::Untracked) {
        Vec::new()
    } else {
        let empty;
        let head = if branches.has_head {
            "HEAD"
        } else {
            empty = String::from_utf8_lossy(&git(&repo, &["hash-object", "-t", "tree", "--stdin"])?).trim().to_owned();
            &empty
        };
        let mut args = vec!["diff", "--raw", "-z", "--patch", "--find-renames", "--ignore-submodules=none"];
        args.extend(PATCH_OPTIONS);
        args.extend([head, "--", "."]);
        git(&repo, &args)?
    };
    let root = filesystem_root(&repo)?;
    let limit = OnceCell::new();
    let patches = patches.iter().map(|request| {
        let version = native_version(&root.join(&request.path));
        if version == request.version {
            PatchUpdate::Unchanged
        } else if request.open {
            PatchUpdate::Loaded(UntrackedPatch { version, result: native_patch(&repo, &request.path, &limit) })
        } else {
            PatchUpdate::Invalidated
        }
    }).collect();
    Ok(WorkingDiff { files: diff_files(&tracked, status), watch: HashSet::from([root, git_dir]), patches })
}

fn diff_files(tracked: &[u8], status: Status) -> Vec<FileDiff> {
    let mut files = parse_diff(tracked);
    files.extend(status.into_iter().filter_map(|(path, status)| {
        (status == GitStatus::Untracked).then(|| parse_untracked(path, b""))
    }));
    files.sort_by(|a, b| a.path.cmp(&b.path).then(a.untracked.cmp(&b.untracked)));
    files
}

pub(super) fn parse_untracked(path: PathBuf, patch: &[u8]) -> FileDiff {
    let mut file = parse_patch(path, false, &String::from_utf8_lossy(patch));
    file.untracked = true;
    file
}

pub fn untracked_patch(repo: &ProjectDirectory, path: &Path) -> UntrackedPatch {
    if uses_wsl_process(repo) {
        let data = run_batch(repo, "patch", &[(path, "", "force")]);
        return match data.and_then(|data| read_patch(&mut data.as_slice(), path)) {
            Ok(patch) => patch,
            Err(error) => UntrackedPatch { version: String::new(), result: Err(error) },
        };
    }
    let version = filesystem_root(repo).map_or_else(|_| String::new(), |root| native_version(&root.join(path)));
    UntrackedPatch { version, result: native_patch(repo, path, &OnceCell::new()) }
}

pub(crate) fn load_untracked_diffs<'a>(
    repo: &ProjectDirectory, paths: impl IntoIterator<Item = &'a [u8]>, existing: &[PathBuf],
) -> Vec<FileDiff> {
    let mut paths = paths.into_iter().filter_map(|path| {
        let path = git_path(path);
        (!existing.contains(&path)).then_some(path)
    }).take(UNSTAGED_UNTRACKED_LIMIT).collect::<Vec<_>>();
    paths.dedup();
    if paths.is_empty() { return Vec::new(); }
    if uses_wsl_process(repo) {
        let requests = paths.iter().map(|path| (path.as_path(), "", "force")).collect::<Vec<_>>();
        return match run_batch(repo, "patches", &requests) {
            Ok(data) => {
                let mut cursor = data.as_slice();
                paths.iter().filter_map(|path| read_patch_data(&mut cursor, path).ok()?.ok()).collect()
            },
            Err(_) => Vec::new()
        };
    }
    let attrs = diff_attributes(repo, &paths);
    let limit = OnceCell::new();
    paths.into_iter().enumerate().filter_map(|(index, path)| {
        native_patch_with_attr(repo, &path, attrs.get(index).copied().flatten(), &limit).ok()
    }).collect()
}

fn native_patch(repo: &ProjectDirectory, path: &Path, limit: &OnceCell<u64>) -> Result<FileDiff, String> {
    let attrs = diff_attributes(repo, &[path]);
    native_patch_with_attr(repo, path, attrs.first().copied().flatten(), limit)
}

const FAST_UNTRACKED_MAX_BYTES: u64 = 8 * 1024 * 1024;

fn untracked_read_limit(repo: &ProjectDirectory) -> u64 {
    let Ok(config) = output(repo, &["config", "--type=int", "--get", "core.bigFileThreshold"]) else {
        return 0;
    };
    let big_file_threshold = match config.status.code() {
        Some(0) => String::from_utf8_lossy(&config.stdout).trim().parse().unwrap_or(0),
        Some(1) if config.stderr.is_empty() => 512 * 1024 * 1024,
        _ => 0,
    };
    big_file_threshold.min(FAST_UNTRACKED_MAX_BYTES)
}

// None leaves the patch to Git. Some indicates plain text, with or without binary detection.
fn diff_attributes(repo: &ProjectDirectory, paths: &[impl AsRef<Path>]) -> Vec<Option<bool>> {
    let result = project_command(repo, "git", &["check-attr", "-z", "diff", "--"])
        .and_then(|mut command| {
            command.args(paths.iter().map(|path| git_untracked_path_arg(path.as_ref())))
                .output().map_err(|error| error.to_string())
        }).and_then(|output| stdout(output, false));
    let Ok(bytes) = result else { return Vec::new() };
    bytes.split(|byte| *byte == 0).skip(2).step_by(3).map(|value| match value {
        b"set" => Some(true),
        b"unspecified" => Some(false),
        _ => None,
    }).collect()
}

fn git_untracked_path_arg(path: &Path) -> OsString {
    let mut arg = OsString::from("./");
    arg.push(path);
    arg
}

fn native_patch_with_attr(
    repo: &ProjectDirectory, path: &Path, force_text: Option<bool>, limit: &OnceCell<u64>,
) -> Result<FileDiff, String> {
    let full_path = repo.cwd.join(path);
    let meta = std::fs::symlink_metadata(&full_path).map_err(|error| error.to_string())?;
    if let Some(force_text) = force_text.filter(|_| meta.is_file() && meta.len() < FAST_UNTRACKED_MAX_BYTES) {
        let limit = *limit.get_or_init(|| untracked_read_limit(repo));
        if meta.len() < limit {
            let mut file = std::fs::File::open(&full_path).map_err(|error| error.to_string())?.take(limit);
            let mut bytes = Vec::new();
            if !force_text {
                (&mut file).take(8_000).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
            }
            if !bytes.contains(&0) {
                file.read_to_end(&mut bytes).map_err(|error| error.to_string())?;
                if (bytes.len() as u64) < limit {
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        meta.permissions().mode() & 0o100 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = false;
                    return Ok(text_untracked_patch(path, executable, &bytes));
                }
            }
        }
    }
    // Preserve Git's output for large files, symlinks, binaries, and custom diff drivers.
    let mut args = vec!["--no-optional-locks", "diff", "--no-index"];
    args.extend(PATCH_OPTIONS);
    args.extend(["--", "/dev/null"]);
    let patch = project_command(repo, "git", &args)?
        .arg(git_untracked_path_arg(path)).output().map_err(|err| err.to_string())?;
    Ok(parse_untracked(path.to_owned(), &stdout(patch, true)?))
}

fn text_untracked_patch(path: &Path, executable: bool, bytes: &[u8]) -> FileDiff {
    let mut file = parse_untracked(path.to_owned(), b"");
    let mode = if executable { "100755" } else { "100644" };
    file.summary.push(format!("new file mode {mode}"));
    if bytes.is_empty() {
        return file;
    }
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<_> = text.split_terminator('\n').enumerate().map(|(index, text)| Line {
        old: None,
        new: Some(index as u32 + 1),
        mark: '+',
        text: text.to_owned(),
    }).collect();
    file.added = lines.len();
    let header = if file.added == 1 {
        "@@ -0,0 +1 @@".to_owned()
    } else {
        format!("@@ -0,0 +1,{} @@", file.added)
    };
    if !bytes.ends_with(b"\n") {
        lines.push(Line { old: None, new: None, mark: '\\', text: " No newline at end of file".into() });
    }
    file.hunks.push(Hunk { header, lines });
    file
}

fn native_version(path: &Path) -> String {
    let Ok(metadata) = path.symlink_metadata() else { return String::new() };
    let version = format!("{:?} {}", metadata.modified().ok(), metadata.len());
    #[cfg(unix)]
    let version = {
        use std::os::unix::fs::MetadataExt;
        format!("{version} {} {} {}", metadata.ino(), metadata.ctime(), metadata.ctime_nsec())
    };
    version
}

pub(super) fn wsl_refresh(project: &ProjectDirectory, with_diff: bool, patches: &[PatchRequest]) -> Result<Option<Refresh>, String> {
    let requests = patches.iter().map(|patch| {
        (patch.path.as_path(), patch.version.as_str(), if patch.open { "open" } else { "closed" })
    }).collect::<Vec<_>>();
    let data = run_batch(project, if with_diff { "diff" } else { "branches" }, &requests)?;
    parse_refresh(&data, with_diff, patches)
}

pub(crate) fn wsl_flow_info(project: &ProjectDirectory) -> Result<(Vec<u8>, PathBuf), String> {
    let data = run_batch(project, "flow", &[])?;
    let mut frames = data.as_slice();
    let status = frame_output(read_frame(&mut frames)?, false)?.to_vec();
    let dir = frame_output(read_frame(&mut frames)?, false)?;
    Ok((status, git_path(dir.strip_suffix(b"\n").unwrap_or(dir))))
}

pub(super) fn batch_command(project: &ProjectDirectory, mode: &str) -> Result<Command, String> {
    let max_bytes = FAST_UNTRACKED_MAX_BYTES.to_string();
    let mut args = vec!["-c", WSL_REFRESH, "hisyocode-git", mode, &max_bytes];
    args.extend(PATCH_OPTIONS);
    project_command(project, "bash", &args)
}

pub(super) fn run_batch(project: &ProjectDirectory, mode: &str, requests: &[(&Path, &str, &str)]) -> Result<Vec<u8>, String> {
    batch_output(batch_command(project, mode)?, requests)
}

pub(super) fn batch_output(mut command: Command, requests: &[(&Path, &str, &str)]) -> Result<Vec<u8>, String> {
    let mut input = Vec::new();
    for (path, version, mode) in requests {
        for field in [path.as_os_str().as_encoded_bytes(), version.as_bytes(), mode.as_bytes()] {
            input.extend(field);
            input.push(0);
        }
    }
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|err| err.to_string())?;
    // The script reads the complete request before writing any frames.
    let written = child.stdin.take().unwrap().write_all(&input);
    let data = stdout(child.wait_with_output().map_err(|err| err.to_string())?, false)?;
    written.map_err(|err| err.to_string())?;
    Ok(data)
}

// Each frame carries an exit code and byte length, followed by raw stdout
// (stderr on failure). Git's raw diff and status both contain NULs.
const WSL_REFRESH: &str = r#"
set -e
mode=$1
max_bytes=$2
shift 2
options=("$@")
requests=()
while IFS= read -r -d '' field; do requests+=("$field"); done
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
g() { git --no-optional-locks "$@" </dev/null; }
frame() {
    local allow_change=$1 size data="$tmp/out"
    shift
    code=0
    "$@" >"$tmp/out" 2>"$tmp/err" || code=$?
    if (( allow_change && code == 1 )) && [[ ! -s "$tmp/out" && -s "$tmp/err" ]]; then
        # git diff --no-index also exits 1 if it cannot read the file.
        code=2
    fi
    if (( code != 0 && !(allow_change && code == 1) )); then data="$tmp/err"; fi
    size=$(wc -c <"$data")
    printf '%s %s\n' "$code" "$size"
    cat -- "$data"
}
patch_version() { stat -c '%y %z %s %i %d' -- "$1" 2>/dev/null || :; }
limit=
patch_limit() {
    local configured status=0
    [[ -z $limit ]] || return 0
    # Git's default of 512 MiB is above the fast path cap.
    configured=$(g config --type=int --get core.bigFileThreshold 2>"$tmp/config-error") || status=$?
    limit=$max_bytes
    if (( status == 0 )) && [[ $configured =~ ^[0-9]+$ ]]; then
        if (( configured < limit )); then limit=$configured; fi
    elif (( status != 1 )) || [[ -s $tmp/config-error ]]; then
        limit=0
    fi
}
read_text_patch() {
    local source sample result=1 sample_limit=$(( limit < 8000 ? limit : 8000 ))
    exec {source}<"$path" || return 1
    if [[ $1 == set ]]; then
        head -c "$limit" <&"$source" >"$tmp/contents" && result=0
    elif head -c "$sample_limit" <&"$source" >"$tmp/contents"; then
        # With LC_ALL=C, a successful short read encountered NUL in Git's binary sample.
        if ! IFS= read -r -d '' -n "$sample_limit" sample <"$tmp/contents" || (( ${#sample} == sample_limit )); then
            head -c "$((limit - ${#sample}))" <&"$source" >>"$tmp/contents" && result=0
        fi
    fi
    exec {source}<&-
    return "$result"
}
patch_data() {
    local attribute=$1 permissions size
    if [[ -f $path && ! -L $path ]] &&
        [[ $attribute == unspecified || $attribute == set ]] &&
        read -r permissions size < <(stat -c '%a %s' -- "$path") &&
        (( size < max_bytes )) && patch_limit && (( size < limit )) &&
        read_text_patch "$attribute" &&
        size=$(wc -c <"$tmp/contents") && (( size < limit ))
    then
        printf 'text\n0 %s\n%s\n' "$((size + 2))" "$(( (8#$permissions & 0100) != 0 ))"
        cat -- "$tmp/contents"
        return
    fi
    printf 'git\n'
    frame 1 g diff --no-index "${options[@]}" -- /dev/null "$path"
}
load_patch() {
    local attr=()
    if [[ -f $path && ! -L $path ]]; then
        mapfile -d '' -t attr < <(g check-attr -z diff -- "$path")
    fi
    printf '%s\n' "$version"
    patch_data "${attr[2]-}"
}
if [[ $mode == patch || $mode == patches ]]; then
    if [[ $mode == patches && ${#requests[@]} -gt 0 ]]; then
        paths=()
        for ((i=0; i<${#requests[@]}; i+=3)); do paths+=("./${requests[i]}"); done
        mapfile -d '' -t attributes < <(g check-attr -z diff -- "${paths[@]}")
    fi
    for ((i=0; i<${#requests[@]}; i+=3)); do
        path="./${requests[i]}"
        if [[ $mode == patch ]]; then
            version=$(patch_version "$path")
            load_patch
        else
            patch_data "${attributes[i+2]-}"
        fi
    done
    exit 0
fi
if [[ $mode == flow ]]; then
    frame 0 g status --porcelain=v2 --branch -z -uno
    (( code == 0 )) || exit 0
    frame 0 g rev-parse --absolute-git-dir
    exit 0
fi
frame 1 g rev-parse --show-toplevel --verify --quiet HEAD
(( code <= 1 )) || exit 0
unborn=$code
IFS= read -r -d '' root <"$tmp/out" || :
root=${root%$'\n'}
if (( !unborn )); then root=${root%$'\n'*}; fi
cd -- "$root"
frame 0 g branch --show-current
(( code == 0 )) || exit 0
frame 0 g for-each-ref '--format=%(refname:lstrip=2)' refs/heads/
(( code == 0 )) || exit 0
frame 0 g status --porcelain -z -uall --ignore-submodules=none
(( code == 0 )) || exit 0
[[ $mode == diff ]] || exit 0
tracked_diff() {
    local head=HEAD
    if (( unborn )); then
        head=$(g hash-object -t tree --stdin) || return "$?"
    fi
    g diff --raw -z --patch --find-renames --ignore-submodules=none "${options[@]}" "$head" -- .
}
tracked=$unborn
if (( !tracked )); then
    while IFS= read -r -d '' record; do
        if [[ $record != '?? '* ]]; then
            tracked=1
            break
        fi
    done <"$tmp/out"
fi
if (( tracked )); then
    frame 0 tracked_diff
    (( code == 0 )) || exit 0
else
    printf '0 0\n'
fi
for ((i=0; i<${#requests[@]}; i+=3)); do
    path="./${requests[i]}"
    version=$(patch_version "$path")
    if [[ $version == "${requests[i+1]}" ]]; then
        printf 'u\n'
    elif [[ ${requests[i+2]} == closed ]]; then
        printf 'i\n'
    else
        printf 'l\n'
        load_patch
    fi
done
"#;

pub(super) fn read_line<'a>(data: &mut &'a [u8]) -> Result<&'a [u8], String> {
    let index = data.iter().position(|byte| *byte == b'\n').ok_or_else(invalid_batch)?;
    let (line, rest) = data.split_at(index);
    *data = &rest[1..];
    Ok(line)
}

fn invalid_batch() -> String {
    "git: WSL の応答を読み取れません".into()
}

pub(super) fn read_frame<'a>(data: &mut &'a [u8]) -> Result<(i32, &'a [u8]), String> {
    let header = std::str::from_utf8(read_line(data)?).map_err(|_| invalid_batch())?;
    let (code, len) = header.split_once(' ').ok_or_else(invalid_batch)?;
    let code = code.parse().map_err(|_| invalid_batch())?;
    let len = len.trim().parse().map_err(|_| invalid_batch())?;
    let (frame, rest) = data.split_at_checked(len).ok_or_else(invalid_batch)?;
    *data = rest;
    Ok((code, frame))
}

pub(super) fn frame_output((code, bytes): (i32, &[u8]), allow_change: bool) -> Result<&[u8], String> {
    if code == 0 || (allow_change && code == 1) {
        return Ok(bytes);
    }
    let error = String::from_utf8_lossy(bytes).trim().to_owned();
    Err(if error.is_empty() { format!("git: exit code: {code}") } else { error })
}

pub(super) fn read_patch(data: &mut &[u8], path: &Path) -> Result<UntrackedPatch, String> {
    let version = String::from_utf8_lossy(read_line(data)?).into_owned();
    let result = read_patch_data(data, path)?;
    Ok(UntrackedPatch { version, result })
}

pub(super) fn read_patch_data(data: &mut &[u8], path: &Path) -> Result<Result<FileDiff, String>, String> {
    let mode = read_line(data)?;
    let frame = read_frame(data)?;
    match mode {
        b"git" => Ok(frame_output(frame, true).map(|patch| parse_untracked(path.to_owned(), patch))),
        b"text" => match frame_output(frame, false) {
            Ok(mut bytes) => {
                let executable = match read_line(&mut bytes)? {
                    b"0" => false,
                    b"1" => true,
                    _ => return Err(invalid_batch()),
                };
                Ok(Ok(text_untracked_patch(path, executable, bytes)))
            }
            Err(error) => Ok(Err(error)),
        },
        _ => Err(invalid_batch()),
    }
}

pub(super) fn parse_refresh(mut data: &[u8], with_diff: bool, patches: &[PatchRequest]) -> Result<Option<Refresh>, String> {
    let repo = read_frame(&mut data)?;
    let has_head = repo.0 == 0;
    let root = match frame_output(repo, true) {
        Ok(info) => {
            let info = info.strip_suffix(b"\n").unwrap_or(info);
            let root = if has_head {
                let end = info.iter().rposition(|byte| *byte == b'\n').ok_or_else(invalid_batch)?;
                &info[..end]
            } else {
                info
            };
            git_path(root)
        }
        Err(err) if err.contains("not a git repository") => return Ok(None),
        Err(err) => return Err(err),
    };
    let current = frame_output(read_frame(&mut data)?, false)?;
    let local = frame_output(read_frame(&mut data)?, false)?;
    let status = parse_porcelain(frame_output(read_frame(&mut data)?, false)?, b"");
    let branches = branch_info(root, current, local, status.len(), has_head);
    let diff = with_diff.then(|| {
        let tracked = frame_output(read_frame(&mut data)?, false)?;
        let patches = patches.iter().map(|request| {
            match read_line(&mut data)? {
                b"u" => Ok(PatchUpdate::Unchanged),
                b"i" => Ok(PatchUpdate::Invalidated),
                b"l" => Ok(PatchUpdate::Loaded(read_patch(&mut data, &request.path)?)),
                _ => Err(invalid_batch()),
            }
        }).collect::<Result<_, String>>()?;
        Ok(WorkingDiff { files: diff_files(tracked, status), watch: HashSet::new(), patches })
    });
    Ok(Some(Refresh { branches, diff, changes: None }))
}
