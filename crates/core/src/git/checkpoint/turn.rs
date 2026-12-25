use super::*;

pub fn save_turn_end(
    repo: &Path,
    session: &SessionId,
    turn: u32,
    started_at: u64,
    baseline: &CheckpointRef,
) -> Result<(), String> {
    let reference = phone_turn_ref(session, turn, started_at);
    save_at(
        repo,
        format!("{reference}-end"),
        format!("hisyocode turn {turn} end"),
    )?;
    git(
        repo,
        &[
            "update-ref",
            &format!("{reference}-start"),
            &baseline.commit,
        ],
    )?;
    record_checkpoint_repos(&crate::sys::home_dir(), session, std::iter::once(repo_root(repo)));
    Ok(())
}

pub fn turn_patch(
    repo: &Path,
    session: &SessionId,
    turn: u32,
    started_at: u64,
    path: Option<&Path>,
) -> Result<Option<Vec<crate::git::project_git::FileDiff>>, String> {
    let reference = phone_turn_ref(session, turn, started_at);
    let start = format!("{reference}-start");
    let end = format!("{reference}-end");
    let (Ok(from), Ok(to)) = (
        git(repo, &["rev-parse", "--verify", "--quiet", &start]),
        git(repo, &["rev-parse", "--verify", "--quiet", &end]),
    ) else {
        return Ok(None);
    };
    let project = crate::terminal::ProjectDirectory::new(repo, Default::default())?;
    crate::git::project_git::commit_diff(&project, &from, &to, path).map(Some)
}

pub(super) fn phone_turn_ref(session: &SessionId, turn: u32, started_at: u64) -> String {
    format!("{}-phone-{started_at}", ref_name(session, turn))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnDiffRange {
    pub turn: u32,
    pub label: String,
    pub from_commit: String,
    pub to_commit: Option<String>,
}

pub fn turn_diff_label(turn: &crate::session::Turn) -> String {
    let text = turn.items.iter().find_map(|item| match item {
        crate::session::TurnItem::UserMessage { text } => text.trim().lines().next(),
        _ => None,
    }).unwrap_or_default();
    let end = text.char_indices().nth(60).map_or(text.len(), |(index, _)| index);
    format!("#{} {}{}", turn.index + 1, &text[..end], if end < text.len() { "…" } else { "" }).trim_end().into()
}

pub fn turn_diff_ranges_for(session: &Session, project: &ProjectDirectory) -> Vec<TurnDiffRange> {
    let main = session_repo_root(session);
    let repo = crate::project::project_files::filesystem_root(project).ok().and_then(|cwd| repo_root(&cwd).ok());
    let primary = repo == main;
    let private = !primary && repo.as_deref().is_some_and(|root| secondary_ref_is_private(root, main.as_deref()));
    let sample = repo_ref_name(&session.id, 0, private);
    let prefix = sample.trim_end_matches("/0");
    let refs = crate::git::project_git::git(project, &["for-each-ref", "--format=%(refname) %(objectname)", prefix])
        .unwrap_or_default();
    let refs = String::from_utf8_lossy(&refs);
    let commits: std::collections::HashMap<_, _> = refs.lines().filter_map(|line| line.split_once(' ')).collect();
    let mut ranges: Vec<_> = session.turns.iter().filter_map(|turn| {
        let standard = repo_ref_name(&session.id, turn.index, private);
        let phone = turn.started_at.filter(|_| primary).map(|at| phone_turn_ref(&session.id, turn.index, at));
        let phone_commit = |suffix| phone.as_ref().and_then(|name| commits.get(format!("{name}-{suffix}").as_str()).copied());
        let from = phone_commit("start")
            .or_else(|| commits.get(standard.as_str()).copied())
            .or_else(|| turn.checkpoint.as_ref().filter(|_| primary).map(|checkpoint| checkpoint.commit.as_str()))?;
        Some(TurnDiffRange {
            turn: turn.index, label: turn_diff_label(turn), from_commit: from.into(),
            to_commit: phone_commit("end").map(str::to_owned),
        })
    }).collect();
    for index in 1..ranges.len() {
        let next = &ranges[index];
        let to = ranges[index - 1].to_commit.clone().unwrap_or_else(|| next.from_commit.clone());
        ranges[index - 1].to_commit = Some(to);
    }
    ranges
}

pub fn diff_from_commit_to_working(
    project: &ProjectDirectory, from_commit: &str,
) -> Result<Vec<crate::git::project_git::FileDiff>, String> {
    use crate::git::project_git;
    let repo = project_git::repo_directory(project)?;
    let from = project_git::resolve_commit(&repo, from_commit)?;
    project_git::diff_from_commit_to_working(&repo, &from)
}

/// ログから再構築したターンに、送信前のファイル記録を載せる。
pub fn load_turn_baselines(session: &mut Session) {
    let Some(cwd) = session.cwd.as_deref() else { return; };
    if !session.turns.iter().any(|turn| turn.checkpoint.is_none()) {
        return;
    }
    let cwd = filesystem_cwd(cwd, session.location.as_ref());
    let prefix = format!("refs/hisyocode/checkpoints/{}/", sanitize_segment(&session.id.0));
    let Ok(refs) = git(&cwd, &["for-each-ref", "--format=%(refname) %(objectname)", &prefix]) else { return; };
    let commits: std::collections::HashMap<_, _> = refs.lines().filter_map(|line| line.split_once(' ')).collect();
    for turn in session.turns.iter_mut().filter(|turn| turn.checkpoint.is_none()) {
        let standard = ref_name(&session.id, turn.index);
        let phone = turn.started_at.map(|at| format!("{}-phone-{at}-start", standard));
        turn.checkpoint = [standard].into_iter().chain(phone).find_map(|git_ref| {
            let commit = (*commits.get(git_ref.as_str())?).into();
            Some(CheckpointRef { git_ref, commit })
        });
    }
}

pub(super) fn save_turn_ref(repo: &Path, git_ref: String, message: String) -> Result<CheckpointRef, String> {
    save_at(repo, git_ref.clone(), message).inspect_err(|_| {
        let _ = git(repo, &["update-ref", "-d", &git_ref]);
    })
}

pub(super) type TurnScan = (Instant, Option<String>, String);

pub(super) fn save_turn_ref_for_turn(
    repo: &Path, git_dir: &Path, git_ref: String, message: String,
) -> Result<(CheckpointRef, bool), String> {
    static SLOTS: std::sync::OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<Option<TurnScan>>>>>> = std::sync::OnceLock::new();
    let arrived = Instant::now();
    let slot = {
        let mut slots = SLOTS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|error| error.into_inner());
        slots.entry(repo.to_path_buf()).or_default().clone()
    };
    let mut scan = slot.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((distro, cwd)) = cfg!(windows).then(|| crate::agent::location::unc_linux(&repo.to_string_lossy())).flatten() {
        let started = Instant::now();
        let cached = scan.as_ref().filter(|(started, _, _)| *started >= arrived);
        let location = Location::Wsl { distro };
        if let Some((commit, head, tree, reused)) = save_turn_ref_in_shell(repo, &location, &cwd, &git_ref, &message, cached)? {
            if !reused {
                *scan = Some((started, head, tree));
            }
            return Ok((CheckpointRef { git_ref, commit }, reused));
        }
    }
    let result = (|| {
        let head = head_commit(repo);
        let (tree, reused) = match scan.as_ref() {
            Some((started, cached_head, tree)) if *started >= arrived && *cached_head == head => (tree.clone(), true),
            _ => {
                let started = Instant::now();
                let tree = turn_worktree_tree_with(repo, head.as_deref(), Some(git_dir))?;
                *scan = Some((started, head.clone(), tree.clone()));
                (tree, false)
            }
        };
        let commit = commit_tree(repo, &tree, head.as_deref(), &message)?;
        git(repo, &["update-ref", &git_ref, &commit])?;
        Ok((CheckpointRef { git_ref: git_ref.clone(), commit }, reused))
    })();
    if result.is_err() {
        let _ = git(repo, &["update-ref", "-d", &git_ref]);
    }
    result
}

// Run all Git commands in the same WSL process tree. The script receives paths
// from Git as bytes and never passes a path list through the Windows bridge.
pub(super) fn save_turn_ref_in_shell(
    repo: &Path,
    location: &Location,
    cwd: &str,
    git_ref: &str,
    message: &str,
    cached: Option<&TurnScan>,
) -> Result<Option<(String, Option<String>, String, bool)>, String> {
    use crate::agent::location::{self, CommandSpec, HostOs};
    use std::io::Write;
    use std::process::Stdio;

    let mut args = vec!["-s".into(), "--".into(), git_ref.into(), message.into()];
    if let Some((_, head, tree)) = cached {
        args.extend([head.clone().unwrap_or_default(), tree.clone()]);
    }
    let mut command = if matches!(location, Location::Wsl { .. }) {
        let spec = CommandSpec { program: "sh".into(), args, cwd: Some(cwd.into()), env: Vec::new() };
        let launch = location::build_launch(location, &spec, HostOs::Windows).map_err(|error| error.to_string())?;
        let mut command = crate::sys::cmd(&launch.program);
        location::apply_to_command(&launch, &mut command);
        command
    } else {
        let mut command = crate::sys::cmd("sh");
        command.args(args).current_dir(repo);
        command
    };
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|error| error.to_string())?;
    let written = child.stdin.take().unwrap().write_all(TURN_CHECKPOINT_SCRIPT.as_bytes());
    let output = git_output(&["checkpoint script"], child.wait_with_output())?;
    written.map_err(|error| error.to_string())?;
    let output = std::str::from_utf8(&output).map_err(|error| error.to_string())?;
    let mut lines = output.lines();
    match (lines.next(), lines.next(), lines.next(), lines.next()) {
        (Some("no-python3"), None, None, None) => Ok(None),
        (Some(commit), Some(head), Some(tree), Some(reused @ ("0" | "1"))) => {
            let head = (head != "-").then(|| head.to_owned());
            Ok(Some((commit.into(), head, tree.into(), reused == "1")))
        }
        _ => Err("git checkpoint script: unexpected output".into()),
    }
}

const TURN_CHECKPOINT_SCRIPT: &str = r#"
if ! command -v python3 >/dev/null 2>&1; then
    printf '%s\n' no-python3
    exit 0
fi
export LC_ALL=C GIT_TERMINAL_PROMPT=0
export GIT_AUTHOR_NAME=hisyocode GIT_AUTHOR_EMAIL=hisyocode@localhost
export GIT_COMMITTER_NAME=hisyocode GIT_COMMITTER_EMAIL=hisyocode@localhost
exec python3 - "$@" <<'PYTHON'
import os
import subprocess
import sys
import tempfile

ref, message, *cache = sys.argv[1:]


def git(*args, index=None, data=None, missing_ok=False):
    env = None if index is None else dict(os.environ, GIT_INDEX_FILE=os.fsdecode(index))
    result = subprocess.run(
        ["git", "-c", "core.longpaths=true", "-c", "user.name=hisyocode",
         "-c", "user.email=hisyocode@localhost", *args],
        input=data, stdin=subprocess.DEVNULL if data is None else None,
        stdout=subprocess.PIPE, env=env,
    )
    if missing_ok and result.returncode == 1:
        return b""
    result.check_returncode()
    return result.stdout


def paths(data):
    return data.split(b"\0")[:-1]


def nul(paths):
    return b"".join(path + b"\0" for path in paths)


def nested_head(path):
    try:
        top = git("-C", path, "rev-parse", "--show-toplevel")[:-1]
        if os.path.realpath(top) == os.path.realpath(path):
            return git("-C", path, "rev-parse", "--verify", "--quiet", "HEAD", missing_ok=True).strip()
    except subprocess.CalledProcessError:
        pass
    return b""


def worktree_tree(head, index, carry, real_index, destination):
    if os.path.isfile(real_index):
        subprocess.run(["cp", "-p", "--", real_index, index], check=True)
        if head:
            deleted = paths(git("diff-index", "--cached", "--diff-filter=D", "--no-renames",
                                "--raw", "--no-abbrev", "-z", head, index=index))
            entries = []
            for metadata, path in zip(deleted[::2], deleted[1::2]):
                mode, _, oid, *_ = metadata[1:].split()
                entries.append(mode + b" " + oid + b"\t" + path)
            if entries:
                git("update-index", "-z", "--index-info", index=index, data=nul(entries))
    elif head:
        git("read-tree", head, index=index)

    gitlinks = [entry.split(b"\t", 1)[1] for entry in paths(git("ls-files", "-s", "-z", index=index))
                if entry.startswith(b"160000 ")]
    if gitlinks:
        git("add", "-u", "--pathspec-from-file=-", "--pathspec-file-nul", index=index,
            data=nul(b":(exclude,literal)" + path for path in gitlinks))
    else:
        git("add", "-u", index=index)
    missing = [path for path in gitlinks if not os.path.exists(path)]
    if missing:
        git("update-index", "-z", "--force-remove", "--stdin", index=index, data=nul(missing))

    others = paths(git("ls-files", "-z", "--others", "--exclude-standard", index=index))
    untracked = [path for path in others if not path.endswith(b"/")]
    if os.path.exists(destination):
        subprocess.run(["cp", "-p", "--", destination, carry], check=True)
        live = set(untracked)
        stale = [path for path in paths(git("ls-files", "-z", index=carry)) if path not in live]
        if stale:
            git("update-index", "-z", "--force-remove", "--stdin", index=carry, data=nul(stale))
    if untracked:
        git("update-index", "--add", "-z", "--stdin", index=carry, data=nul(untracked))
    if os.path.exists(carry):
        entries = git("ls-files", "-s", "-z", index=carry)
        if entries:
            git("update-index", "-z", "--index-info", index=index, data=entries)

    nested = [path[:-1] for path in others if path.endswith(b"/")]
    updates = []
    for path in dict.fromkeys([*gitlinks, *nested]):
        if os.path.exists(path):
            oid = nested_head(path)
            if oid:
                updates.append(b"160000 " + oid + b"\t" + path)
    if updates:
        git("update-index", "-z", "--index-info", index=index, data=nul(updates))
    return git("write-tree", index=index).strip()


def publish(head, tree):
    parent = ["-p", head] if head else []
    commit = git("commit-tree", tree, *parent, "-m", message).strip()
    git("update-ref", ref, commit)
    return commit


try:
    head = git("rev-parse", "--verify", "--quiet", "HEAD", missing_ok=True).strip()
    reused = bool(cache and os.fsencode(cache[0]) == head)
    if reused:
        tree = os.fsencode(cache[1])
        commit = publish(head, tree)
    else:
        real_index = git("rev-parse", "--path-format=absolute", "--git-path", "index")[:-1]
        destination = git("rev-parse", "--path-format=absolute", "--git-path",
                          "hisyocode-untracked-index")[:-1]
        with tempfile.TemporaryDirectory(prefix=b"hisyocode-checkpoint-", dir=os.path.dirname(destination)) as temp:
            index = os.path.join(temp, b"index")
            carry = os.path.join(temp, b"carry")
            tree = worktree_tree(head, index, carry, real_index, destination)
            commit = publish(head, tree)
            if os.path.exists(carry):
                subprocess.run(["mv", "-f", "--", carry, destination], check=True)
    print(commit.decode("ascii"), (head or b"-").decode("ascii"), tree.decode("ascii"), int(reused), sep="\n")
except Exception:
    git("update-ref", "-d", ref)
    raise
PYTHON
"#;

fn checkpoint_repos_path(home: &Path, session: &SessionId) -> PathBuf {
    home.join(".hisyocode/checkpoint-repos").join(format!("{}.json", sanitize_segment(&session.0)))
}

fn load_checkpoint_repos(path: &Path) -> Result<Vec<PathBuf>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    }
}

pub(super) fn record_checkpoint_repos(home: &Path, session: &SessionId, roots: impl IntoIterator<Item = Result<PathBuf, String>>) {
    use std::io::Write;
    static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let result = (|| -> Result<(), String> {
        let roots = roots.into_iter().collect::<Result<Vec<_>, _>>()?;
        if roots.is_empty() { return Ok(()); }
        let _guard = WRITE.lock().unwrap_or_else(|error| error.into_inner());
        let path = checkpoint_repos_path(home, session);
        let mut saved = load_checkpoint_repos(&path)?;
        let previous_count = saved.len();
        for root in roots {
            if !saved.contains(&root) { saved.push(root); }
        }
        if saved.len() == previous_count { return Ok(()); }
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|error| error.to_string())?;
        let bytes = serde_json::to_vec(&saved).map_err(|error| error.to_string())?;
        tmp.write_all(&bytes).map_err(|error| error.to_string())?;
        tmp.persist(path).map_err(|error| error.to_string())?;
        Ok(())
    })();
    if let Err(error) = result {
        crate::dlog::err("checkpoint.repos.record", &format!("thread={} {error}", session.0));
    }
}

pub fn discard_turn_checkpoints_in(home: &Path, session: &Session, repos: &[RepoTarget], from: u32) -> Result<(), String> {
    {
        let mut queue = BACKGROUND_SAVES.0.lock().unwrap();
        let matches = |job_home: &Path, id: &SessionId, turn| job_home == home && id == &session.id && turn >= from;
        queue.pending.retain(|job| !matches(&job.home, &job.session, job.turn));
        for active in &mut queue.active {
            if matches(&active.home, &active.session, active.turn) {
                active.cancelled = true;
            }
        }
    }
    BACKGROUND_SAVES.1.notify_all();
    let recorded = load_checkpoint_repos(&checkpoint_repos_path(home, &session.id)).unwrap_or_else(|error| {
        crate::dlog::err("checkpoint.repos.load", &format!("thread={} {error}", session.id.0));
        Vec::new()
    });
    let mut seen = HashSet::new();
    let mut failures = Vec::new();
    let current = repos.iter().filter_map(|target| {
        let cwd = filesystem_cwd(&target.repo, session.location.as_ref());
        Some((repo_root(&cwd).ok()?, target.label.clone()))
    });
    let recorded = recorded.into_iter().map(|root| {
        let label = root.display().to_string();
        (root, label)
    });
    for (root, label) in current.chain(recorded) {
        if !seen.insert(root.clone()) { continue; }
        if !root.is_dir() || repo_root(&root).is_err() { continue; }
        if let Err(error) = discard_repo_turn_refs(&root, &session.id, from) {
            failures.push(format!("{label}（{error}）"));
        }
    }
    if failures.is_empty() { Ok(()) } else { Err(failures.join("、")) }
}

fn discard_repo_turn_refs(repo: &Path, session: &SessionId, from: u32) -> Result<(), String> {
    for private in [false, true] {
        let sample = repo_ref_name(session, 0, private);
        let prefix = sample.trim_end_matches('0');
        let refs = git(repo, &["for-each-ref", "--format=%(refname)", prefix.trim_end_matches('/')])?;
        for name in refs.lines() {
            let Some(suffix) = name.strip_prefix(prefix) else { continue; };
            let turn = suffix.split_once("-phone-").map_or(suffix, |(turn, _)| turn);
            if turn.parse::<u32>().is_ok_and(|turn| turn >= from) {
                git(repo, &["update-ref", "-d", name])?;
            }
        }
    }
    Ok(())
}
