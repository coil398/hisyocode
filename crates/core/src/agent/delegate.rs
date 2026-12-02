//! 親スレッドから子スレッドを起動し、最初の結果を親へ返す。

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use super::location::{self, HostOs, Location};
use super::{AgentEvent, DeltaStream, ItemKind, ItemPhase, ProviderId, StartParams, Supervisor, ThreadEvent, ThreadId, TurnOutcome};
use crate::session::PermissionMode;

#[derive(Debug, Clone)]
pub struct DelegateRequest {
    pub parent: ThreadId,
    pub provider: ProviderId,
    pub task: String,
    pub model: Option<String>,
    pub location: Location,
    pub cwd: PathBuf,
    pub worktree: Option<WorktreeChoice>,
}

#[derive(Debug, Clone)]
pub struct WorktreeChoice {
    pub branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delegated {
    pub child: ThreadId,
    pub cwd: PathBuf,
    pub branch: Option<String>,
}

pub fn delegate(sup: &Supervisor, req: DelegateRequest) -> Result<Delegated, String> {
    let parent_id = req.parent.clone();
    delegate_with_wait(sup, req, move |rx| loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(ev) if ev.thread_id != parent_id => continue,
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => return true,
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    })
}

fn delegate_with_wait(
    sup: &Supervisor,
    req: DelegateRequest,
    mut wait_for_parent_event: impl FnMut(&mpsc::Receiver<ThreadEvent>) -> bool + Send + 'static,
) -> Result<Delegated, String> {
    let parent_info = sup.list().into_iter().find(|t| t.thread_id == req.parent)
        .ok_or_else(|| "親スレッドが見つかりません".to_string())?;
    let (cwd, branch) = if let Some(choice) = req.worktree {
        let (cwd, branch) = prepare_worktree(&req.location, &req.cwd, &req.task, choice.branch, None)?;
        (cwd, Some(branch))
    } else { (req.cwd.clone(), None) };
    let parent_params = sup.start_meta(&req.parent);
    let account_profile = parent_params.as_ref().filter(|(provider, _, _)| *provider == req.provider)
        .and_then(|(_, params, _)| params.account_profile.clone());
    let permission_mode = parent_params.map(|(_, params, _)| params.permission_mode).unwrap_or(PermissionMode::Supervised);
    let (tx, rx) = mpsc::channel();
    let observed_parent = req.parent.clone();
    let child_slot: Arc<std::sync::OnceLock<ThreadId>> = Arc::new(std::sync::OnceLock::new());
    let observed_child = Arc::clone(&child_slot);
    let tx_events = tx.clone();
    let sub = sup.subscribe(Arc::new(move |event| {
        let matches_child = match observed_child.get() {
            Some(id) => event.thread_id == *id,
            None => event.thread_id.0.starts_with("h-"),
        };
        if event.thread_id == observed_parent || matches_child {
            let _ = tx_events.send(event.clone());
        }
    }));
    let child = sup.start_delegated(&req.provider, StartParams { account_profile, cwd: cwd.clone(), additional_folders: Vec::new(), model: req.model, permission_mode, initial_prompt: Some(req.task), resume_native_id: None, fork_from_native_id: None, service_tier: None, effort: None, location: req.location }, req.parent.clone())
        .map_err(|e| { sup.unsubscribe(sub); e.to_string() })?;
    let _ = child_slot.set(child.clone());
    let child_id = child.clone(); let parent_id = req.parent.clone();
    let provider = req.provider.0.clone(); let branch_name = branch.clone().unwrap_or_else(|| cwd.display().to_string());
    let supervisor = sup.handle();
    std::thread::spawn(move || {
        let mut text = String::new(); let mut deltas = String::new(); let mut result: Option<String> = None;
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(ev) if ev.thread_id == child_id => match ev.event {
                    AgentEvent::Item { kind: ItemKind::AgentMessage, phase: ItemPhase::Completed, text: body, .. } => text = body,
                    AgentEvent::Delta { stream: DeltaStream::Message, text: chunk, .. } => deltas.push_str(&chunk),
                    AgentEvent::TurnCompleted { outcome, .. } => { if text.is_empty() { text = std::mem::take(&mut deltas); } result = Some(match outcome { TurnOutcome::Completed => format!("子スレッド（{provider} / {branch_name}）の結果:\n\n{text}"), TurnOutcome::Interrupted => "子スレッドが中断されました".into(), TurnOutcome::Failed { message } => format!("子スレッドが失敗: {message}") }); },
                    AgentEvent::Exited { code } if result.is_none() => {
                        if text.is_empty() { text = std::mem::take(&mut deltas); }
                        result = Some(match code {
                            Some(0) if !text.is_empty() => format!("子スレッド（{provider} / {branch_name}）の結果:\n\n{text}"),
                            Some(code) => format!("子スレッドが終了しました（終了コード {code}）"),
                            None => "子スレッドが終了しました".into(),
                        });
                    }
                    _ => {}
                },
                Ok(_) => {},
                Err(mpsc::RecvTimeoutError::Timeout) => { if supervisor.list().iter().find(|t| t.thread_id == parent_id).map(|t| t.status.is_exited()).unwrap_or(true) { break; } },
                Err(_) => break,
            }
            if let Some(message) = result.take() {
                loop {
                    let parent = supervisor.list().into_iter().find(|t| t.thread_id == parent_id);
                    match parent {
                        None => { crate::dlog::kv("delegate.parent_closed", &[("id", &parent_id.0)]); break; }
                        Some(p) if matches!(p.status, crate::agent::SessionStatus::Idle) => { let _ = supervisor.send(&parent_id, &message); break; }
                        Some(p) if p.status.is_exited() => { crate::dlog::kv("delegate.parent_closed", &[("id", &parent_id.0)]); break; }
                        _ if wait_for_parent_event(&rx) => {}
                        _ => break,
                    }
                }
                break;
            }
        }
        supervisor.unsubscribe(sub);
    });
    let _ = parent_info;
    Ok(Delegated { child, cwd, branch })
}

pub fn prepare_worktree(
    location: &Location,
    cwd: &Path,
    task: &str,
    branch: Option<String>,
    base: Option<&str>,
) -> Result<(PathBuf, String), String> {
    if let Location::Wsl { distro } = location {
        if HostOs::current() == HostOs::Windows {
            return create_wsl_worktree(distro, cwd, task, branch, base);
        }
        if !std::env::var("WSL_DISTRO_NAME").is_ok_and(|local| local.eq_ignore_ascii_case(distro)) {
            return Err(format!("この PC から WSL の {distro} を開けません"));
        }
    }
    let home = crate::sys::home_dir().join(".hisyocode");
    let repo = git_root(cwd)?;
    let branch = branch.unwrap_or_else(|| unique_branch(&repo, &branch_base(task)));
    let dir = crate::worktrees::create_worktree_from(&repo, &branch, &home, base)
        .map_err(|e| e.to_string())?;
    Ok((dir, branch))
}

fn git_root(path: &Path) -> Result<PathBuf, String> {
    let out = crate::sys::cmd("git").args(["-C", &path.to_string_lossy(), "rev-parse", "--show-toplevel"]).output().map_err(|e| e.to_string())?;
    if !out.status.success() { return Err("git リポジトリが見つかりません".into()); }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

fn unique_branch(repo: &Path, base: &str) -> String {
    let exists = |name: &str| crate::sys::cmd("git").args(["-C", &repo.to_string_lossy(), "show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")]).status().map(|s| s.success()).unwrap_or(false);
    if !exists(base) { return base.into(); }
    for i in 1.. { let candidate = format!("{base}-{i}"); if !exists(&candidate) { return candidate; } }
    unreachable!()
}

fn branch_base(task: &str) -> String {
    format!("hisyocode/{}", crate::generate::branch_name(task).unwrap_or_else(|| "task".into()))
}

fn wsl_git_argv(distro: &str, args: &[&str]) -> Vec<String> {
    let mut argv = vec!["-d".into(), distro.into(), "--exec".into(), "git".into()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    argv
}

fn wsl_home_argv(distro: &str) -> Vec<String> {
    vec!["-d".into(), distro.into(), "--exec".into(), "sh".into(), "-c".into(), r#"printf %s "$HOME""#.into()]
}

fn wsl_show_ref_argv(distro: &str, repo: &str, branch: &str) -> Vec<String> {
    let ref_name = format!("refs/heads/{branch}");
    wsl_git_argv(distro, &["-C", repo, "show-ref", "--verify", "--quiet", &ref_name])
}

fn wsl_worktree_add_argv(distro: &str, repo: &str, dest: &str, branch: &str, branch_exists: bool) -> Vec<String> {
    if branch_exists {
        wsl_git_argv(distro, &["-C", repo, "worktree", "add", dest, branch])
    } else {
        wsl_git_argv(distro, &["-C", repo, "worktree", "add", "-b", branch, dest])
    }
}

fn wsl_worktree_path(home: &str, repo: &Path, branch: &str) -> Result<PathBuf, String> {
    let repo_name = crate::worktrees::repo_name(repo).map_err(|e| e.to_string())?;
    let path = crate::worktrees::worktree_path(&PathBuf::from(home).join(".hisyocode"), &repo_name, branch).map_err(|e| e.to_string())?;
    Ok(PathBuf::from(path.to_string_lossy().replace('\\', "/")))
}

fn create_wsl_worktree(distro: &str, cwd: &Path, task: &str, branch: Option<String>, base: Option<&str>) -> Result<(PathBuf, String), String> {
    location::validate_distro(distro).map_err(|e| e.to_string())?;
    let location = Location::Wsl { distro: distro.to_string() };
    let cwd = location::location_cwd(&cwd.to_string_lossy(), &location, HostOs::current()).map_err(|e| e.to_string())?;
    let root_argv = wsl_git_argv(distro, &["-C", &cwd, "rev-parse", "--show-toplevel"]);
    let root_bytes = location::capture_wsl(&root_argv).map_err(|e| e.to_string())?;
    let root = location::decode_wsl_text(&root_bytes).trim().to_string();
    if !root.starts_with('/') || root.contains('\n') || root.contains('\0') {
        return Err("git リポジトリのパスが不正".into());
    }
    let root = location::location_cwd(&root, &location, HostOs::current()).map_err(|e| e.to_string())?;
    let branch = match branch {
        Some(branch) => branch,
        None => unique_wsl_branch(distro, &root, &branch_base(task)),
    };
    let home_bytes = location::capture_wsl(&wsl_home_argv(distro)).map_err(|e| e.to_string())?;
    let home = location::decode_wsl_text(&home_bytes).trim().to_string();
    if !home.starts_with('/') || home.contains('\n') || home.contains('\0') {
        return Err("WSL の HOME が Linux パスではありません".into());
    }
    let dest = wsl_worktree_path(&home, Path::new(&root), &branch)?;
    let dest_s = dest.to_string_lossy().to_string();
    let exists = location::capture_wsl(&["-d".into(), distro.into(), "--exec".into(), "test".into(), "-d".into(), dest_s.clone()]).is_ok();
    if exists {
        check_wsl_worktree(&root, &dest_s, &branch, |args| {
            let bytes = location::capture_wsl(&wsl_git_argv(distro, args)).map_err(|e| e.to_string())?;
            Ok(location::decode_wsl_text(&bytes).trim_end().to_owned())
        })?;
    } else {
        let parent = dest.parent().ok_or_else(|| "worktree の保存先が不正".to_string())?.to_string_lossy().to_string();
        location::capture_wsl(&["-d".into(), distro.into(), "--exec".into(), "mkdir".into(), "-p".into(), parent]).map_err(|e| e.to_string())?;
        let exists = wsl_branch_exists(distro, &root, &branch);
        let mut args = wsl_worktree_add_argv(distro, &root, &dest_s, &branch, exists);
        if !exists {
            args.extend(base.map(str::to_owned));
        }
        location::capture_wsl(&args).map_err(|e| e.to_string())?;
    }
    Ok((dest, branch))
}

fn check_wsl_worktree(
    root: &str, dest: &str, branch: &str, git: impl Fn(&[&str]) -> Result<String, String>,
) -> Result<(), String> {
    let common = |dir| git(&["-C", dir, "rev-parse", "--path-format=absolute", "--git-common-dir"]);
    if common(root)? != common(dest)?
        || !git(&["-C", dest, "rev-parse", "--show-prefix"])?.is_empty()
        || git(&["-C", dest, "rev-parse", "--abbrev-ref", "HEAD"])? != branch
    {
        return Err("同名の worktree が別のリポジトリにあります".into());
    }
    Ok(())
}

fn wsl_branch_exists(distro: &str, repo: &str, branch: &str) -> bool {
    location::capture_wsl(&wsl_show_ref_argv(distro, repo, branch)).is_ok()
}

fn unique_wsl_branch(distro: &str, repo: &str, base: &str) -> String {
    if !wsl_branch_exists(distro, repo, base) { return base.into(); }
    for i in 1.. {
        let candidate = format!("{base}-{i}");
        if !wsl_branch_exists(distro, repo, &candidate) { return candidate; }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn scripted(outcome: TurnOutcome, status: super::super::RunStatus) -> super::super::FakeScript {
        let mut script = super::super::FakeScript::new("fake");
        script.after_start = vec![
            AgentEvent::TurnStarted { turn_id: "turn-1".into() },
            AgentEvent::Item { turn_id: "turn-1".into(), item_id: "answer".into(), phase: ItemPhase::Completed, kind: ItemKind::AgentMessage, text: "child answer".into(), exit_code: None, outcome: None },
            AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome },
            AgentEvent::Status { status },
        ];
        script
    }

    fn start_parent(sup: &Supervisor) -> ThreadId {
        sup.start(&ProviderId("fake".into()), StartParams { account_profile: None, cwd: std::env::temp_dir(), additional_folders: Vec::new(), model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None, fork_from_native_id: None, service_tier: None, effort: None, location: Location::Native }).unwrap()
    }

    fn wait_send(adapter: &super::super::FakeAdapter, contains: &str) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(text) = adapter.calls().into_iter().find_map(|op| match op { super::super::fake::FakeOp::Send(text) if text.contains(contains) => Some(text), _ => None }) { return text; }
            assert!(std::time::Instant::now() < deadline, "parent did not receive result");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn sends_child_result_to_idle_parent_and_keeps_initial_prompt() {
        let adapter = Arc::new(super::super::FakeAdapter::new(scripted(TurnOutcome::Completed, super::super::RunStatus::Idle)));
        let sup = Supervisor::new(vec![adapter.clone()]); let parent = start_parent(&sup);
        let out = delegate(&sup, DelegateRequest { parent: parent.clone(), provider: ProviderId("fake".into()), task: "fix it".into(), model: None, location: Location::Native, cwd: std::env::temp_dir(), worktree: None }).unwrap();
        assert_eq!(adapter.calls().iter().filter_map(|op| match op { super::super::fake::FakeOp::StartPrompt(text) => Some(text.as_str()), _ => None }).last(), Some("fix it"));
        assert!(wait_send(&adapter, "子スレッド（fake /").contains("child answer"));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!sup.list().iter().find(|t| t.thread_id == parent).unwrap().status.is_exited());
        sup.send(&parent, "again").unwrap();
        assert_ne!(out.child.0, "");
    }

    #[test]
    fn waits_for_running_parent_to_become_idle() {
        use super::super::{fake::FakeOp, RunStatus};

        let mut script = scripted(TurnOutcome::Completed, RunStatus::Running);
        script.rules.push(super::super::FakeRule { text: "release".into(), events: vec![AgentEvent::Status { status: RunStatus::Idle }] });
        let adapter = Arc::new(super::super::FakeAdapter::new(script));
        let sup = Supervisor::new(vec![adapter.clone()]);
        let deadline = Duration::from_secs(5);
        let (events_tx, events_rx) = mpsc::channel();
        let sub = sup.subscribe(Arc::new(move |event| {
            let _ = events_tx.send(event.clone());
        }));
        let parent = start_parent(&sup);
        let running = std::iter::from_fn(|| events_rx.recv_timeout(deadline).ok()).any(|event| {
            event.thread_id == parent && matches!(event.event, AgentEvent::Status { status: RunStatus::Running })
        });
        assert!(running, "parent did not start running");

        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut release_rx = Some(release_rx);
        delegate_with_wait(&sup, DelegateRequest { parent: parent.clone(), provider: ProviderId("fake".into()), task: "task".into(), model: None, location: Location::Native, cwd: std::env::temp_dir(), worktree: None }, move |rx| {
            if let Some(release) = release_rx.take() {
                waiting_tx.send(()).unwrap();
                release.recv_timeout(deadline).unwrap();
            }
            rx.recv_timeout(deadline).is_ok()
        }).unwrap();
        waiting_rx.recv_timeout(deadline).expect("delegate did not wait for parent");
        assert!(!adapter.calls().iter().any(|op| matches!(op, FakeOp::Send(text) if text.starts_with("子スレッド"))));
        sup.send(&parent, "release").unwrap();
        release_tx.send(()).unwrap();
        loop {
            let event = events_rx.recv_timeout(deadline).expect("parent did not receive result");
            if event.thread_id == parent {
                if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = event.event {
                    if text.starts_with("子スレッド（fake /") {
                        assert!(text.contains("child answer"));
                        break;
                    }
                }
            }
        }
        sup.unsubscribe(sub);
    }

    #[test]
    fn sends_failed_child_result() {
        let adapter = Arc::new(super::super::FakeAdapter::new(scripted(TurnOutcome::Failed { message: "broken".into() }, super::super::RunStatus::Idle)));
        let sup = Supervisor::new(vec![adapter.clone()]); let parent = start_parent(&sup);
        delegate(&sup, DelegateRequest { parent, provider: ProviderId("fake".into()), task: "task".into(), model: None, location: Location::Native, cwd: std::env::temp_dir(), worktree: None }).unwrap();
        assert_eq!(wait_send(&adapter, "子スレッドが失敗"), "子スレッドが失敗: broken");
    }

    #[test]
    fn worktree_branch_uses_task_slug_and_unique_suffix() {
        let path = std::env::temp_dir().join(format!("hisyocode-delegate-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&path).unwrap();
        let git = |args: &[&str]| crate::sys::cmd("git").current_dir(&path).args(args).output().unwrap();
        assert!(git(&["init", "-q"]).status.success());
        git(&["config", "user.email", "test@example.com"]); git(&["config", "user.name", "Test"]);
        std::fs::write(path.join("README"), "test").unwrap(); git(&["add", "README"]); assert!(git(&["commit", "-qm", "init"]).status.success());
        let slug = crate::generate::branch_name("Fix the parser").unwrap();
        let first = format!("hisyocode/{slug}");
        assert_eq!(unique_branch(&path, &first), first);
        assert!(git(&["branch", &first]).status.success());
        assert_eq!(unique_branch(&path, &first), format!("{first}-1"));
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn wsl_reuse_checks_the_git_directory_and_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = ["source", "dest", "other"].map(|name| tmp.path().join(name));
        let [source, dest, other] = paths.each_ref().map(|path| path.to_str().unwrap());
        let git = |args: &[&str]| {
            let output = crate::sys::cmd("git").args(args).output().unwrap();
            if output.status.success() {
                Ok(String::from_utf8(output.stdout).unwrap().trim_end().to_string())
            } else {
                Err(String::from_utf8_lossy(&output.stderr).into_owned())
            }
        };
        for dir in [source, other] {
            git(&["init", "-q", "-b", "main", dir]).unwrap();
            git(&["-C", dir, "-c", "user.name=Test", "-c", "user.email=test@example.org",
                "-c", "commit.gpgsign=false", "commit", "-qm", "initial", "--allow-empty"]).unwrap();
        }
        git(&["-C", source, "worktree", "add", "-b", "task", dest]).unwrap();
        check_wsl_worktree(source, dest, "task", git).unwrap();
        assert!(check_wsl_worktree(source, dest, "main", git).is_err());
        assert!(check_wsl_worktree(other, dest, "task", git).is_err());
        let subdir = paths[1].join("nested");
        std::fs::create_dir(&subdir).unwrap();
        assert!(check_wsl_worktree(source, subdir.to_str().unwrap(), "task", git).is_err());
    }

    #[test]
    fn wsl_worktree_argv_and_destination_are_linux_paths() {
        assert_eq!(
            wsl_git_argv("Ubuntu", &["-C", "/home/me/repo", "rev-parse", "--show-toplevel"]),
            ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "rev-parse", "--show-toplevel"]
        );
        assert_eq!(
            wsl_show_ref_argv("Ubuntu", "/home/me/repo", "hisyocode/task"),
            ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "show-ref", "--verify", "--quiet", "refs/heads/hisyocode/task"]
        );
        assert_eq!(
            wsl_worktree_add_argv("Ubuntu", "/home/me/repo", "/home/me/.hisyocode/worktrees/repo/hisyocode-task", "hisyocode/task", true),
            ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "worktree", "add", "/home/me/.hisyocode/worktrees/repo/hisyocode-task", "hisyocode/task"]
        );
        assert_eq!(
            wsl_worktree_add_argv("Ubuntu", "/home/me/repo", "/home/me/.hisyocode/worktrees/repo/hisyocode-task", "hisyocode/task", false),
            ["-d", "Ubuntu", "--exec", "git", "-C", "/home/me/repo", "worktree", "add", "-b", "hisyocode/task", "/home/me/.hisyocode/worktrees/repo/hisyocode-task"]
        );
        assert_eq!(
            wsl_worktree_path("/home/me", Path::new("/work/repo"), "hisyocode/task-1").unwrap(),
            PathBuf::from("/home/me/.hisyocode/worktrees/repo/hisyocode-task-1")
        );
    }
}
