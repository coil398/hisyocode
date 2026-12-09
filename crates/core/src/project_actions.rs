//! プロジェクトに置いたユーザー定義コマンド。シェルは通さない。

use crate::agent::location::{self, CommandSpec, HostOs, Location};
use crate::terminal::ProjectDirectory;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectAction {
    pub id: String,
    pub label: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// `settle` はスレッド完了時、`terminal` は初回ターミナル起動時、`worktree` は作成時に実行する。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionList {
    #[serde(default)]
    pub actions: Vec<ProjectAction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionOutput {
    pub id: String,
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn path(project: &Path) -> PathBuf {
    project.join(".hisyocode/actions.json")
}

pub fn load(project: &Path) -> ActionList {
    let Ok(raw) = fs::read_to_string(path(project)) else {
        return ActionList::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save(project: &Path, list: &ActionList) -> Result<(), String> {
    if !project.is_dir() {
        return Err("フォルダがありません".into());
    }
    if let Some(dir) = path(project).parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(
        path(project),
        serde_json::to_string_pretty(list).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

fn next_id(list: &ActionList) -> String {
    let max = list
        .actions
        .iter()
        .filter_map(|item| item.id.strip_prefix('a').and_then(|s| s.parse::<u32>().ok()))
        .max()
        .unwrap_or(0);
    format!("a{}", max + 1)
}

pub fn add(project: &Path, label: &str, program: &str, args: Vec<String>) -> Result<ProjectAction, String> {
    let label = label.trim();
    let program = program.trim();
    if label.is_empty() {
        return Err("名前を入力してください".into());
    }
    if program.is_empty() {
        return Err("コマンドを入力してください".into());
    }
    if program.contains('/') || program.contains('\\') {
        // 絶対・相対パスは許可。空や制御文字だけ拒む。
    }
    if program.chars().any(|c| c.is_control()) {
        return Err("コマンドが不正".into());
    }
    let mut list = load(project);
    let action = ProjectAction {
        id: next_id(&list),
        label: label.to_string(),
        program: program.to_string(),
        args,
        when: None,
    };
    list.actions.push(action.clone());
    save(project, &list)?;
    Ok(action)
}


pub fn set_when(project: &Path, id: &str, when: Option<&str>) -> Result<ProjectAction, String> {
    let mut list = load(project);
    let Some(action) = list.actions.iter_mut().find(|item| item.id == id || item.label == id) else {
        return Err("アクションがありません".into());
    };
    let value = when.map(str::trim).filter(|s| !s.is_empty()).map(|s| s.to_string());
    if let Some(raw) = &value {
        if !matches!(raw.as_str(), "settle" | "terminal" | "worktree") {
            return Err("タイミングは settle、terminal、worktree を指定してください".into());
        }
    }
    action.when = value;
    let out = action.clone();
    save(project, &list)?;
    Ok(out)
}

pub fn for_when(list: &ActionList, when: &str) -> Vec<ProjectAction> {
    list.actions
        .iter()
        .filter(|item| item.when.as_deref() == Some(when))
        .cloned()
        .collect()
}

pub fn remove(home: &Path, project: &Path, id: &str) -> Result<(), String> {
    let mut list = load(project);
    let action = find(&list, id).ok_or("アクションがありません")?;
    crate::schedule::remove_for_action(home, project, &list, &action.id)?;
    let id = action.id.clone();
    list.actions.retain(|item| item.id != id);
    save(project, &list)
}

pub fn find<'a>(list: &'a ActionList, id_or_label: &str) -> Option<&'a ProjectAction> {
    list.actions
        .iter()
        .find(|item| item.id == id_or_label || item.label == id_or_label)
}

fn truncate(text: &str) -> String {
    const MAX: usize = 4000;
    if text.len() <= MAX {
        text.to_string()
    } else {
        format!("{}…", &text[..text.floor_char_boundary(MAX)])
    }
}

pub fn config_root(project: &ProjectDirectory) -> Result<PathBuf, String> {
    if let (HostOs::Windows, Location::Wsl { distro }) = (HostOs::current(), &project.location) {
        return location::windows_view(&project.cwd.to_string_lossy(), distro)
            .map(PathBuf::from).map_err(|err| err.to_string());
    }
    crate::project_files::filesystem_root(project)
}

// A separate record per folder keeps independent decisions from overwriting each other.
// A declined folder leaves only an opaque dismissal marker, never an allow entry.
fn decision_path(home: &Path, project: &ProjectDirectory) -> PathBuf {
    use sha2::{Digest, Sha256};
    let key = match project.location {
        Location::Native => format!("native:{}", crate::diff_comments::project_key(&project.cwd)),
        Location::Wsl { .. } => project.key(),
    };
    let digest = Sha256::digest(key.as_bytes());
    home.join(".hisyocode/project-action-permissions").join(format!("{digest:x}"))
}

pub fn permission(home: &Path, project: &ProjectDirectory) -> Result<Option<bool>, String> {
    match fs::read(decision_path(home, project)) {
        Ok(value) if value == b"allow" => Ok(Some(true)),
        Ok(value) if value == b"dismiss" => Ok(Some(false)),
        Ok(_) => Err("フォルダの許可を読めません".into()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

pub fn set_permission(home: &Path, project: &ProjectDirectory, allow: bool) -> Result<(), String> {
    let path = decision_path(home, project);
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    crate::events::save_atomic(dir, &path, if allow { b"allow" } else { b"dismiss" })
        .map_err(str::to_owned)
}

fn launch_spec(project: &ProjectDirectory, action: &ProjectAction, host: HostOs) -> Result<location::LaunchSpec, String> {
    let location = if host == HostOs::Windows { &project.location } else { &Location::Native };
    location::build_launch(location, &CommandSpec {
        program: action.program.clone(), args: action.args.clone(),
        cwd: Some(project.cwd.to_string_lossy().into_owned()),
        env: crate::project_ports::project_env(&crate::sys::home_dir(), project),
    }, host).map_err(|err| err.to_string())
}

fn command(project: &ProjectDirectory, action: &ProjectAction) -> Result<std::process::Command, String> {
    let spec = launch_spec(project, action, HostOs::current())?;
    let mut cmd = crate::sys::cmd(&spec.program);
    location::apply_to_command(&spec, &mut cmd);
    cmd.stdin(Stdio::null());
    Ok(cmd)
}

pub fn run(project: &ProjectDirectory, id_or_label: &str) -> Result<ActionOutput, String> {
    let list = load(&config_root(project)?);
    let action = find(&list, id_or_label).ok_or("アクションがありません")?;
    run_action(project, action)
}

pub(crate) fn run_with_input(
    project: &ProjectDirectory,
    action: &ProjectAction,
    input: &[u8],
) -> Result<ActionOutput, String> {
    use std::io::{Seek, Write};
    let mut file = tempfile::tempfile().map_err(|e| e.to_string())?;
    file.write_all(input).and_then(|_| file.rewind()).map_err(|e| e.to_string())?;
    let mut cmd = command(project, action)?;
    cmd.stdin(Stdio::from(file));
    capture(cmd, action)
}

pub fn run_action(project: &ProjectDirectory, action: &ProjectAction) -> Result<ActionOutput, String> {
    capture(command(project, action)?, action)
}

fn capture(mut cmd: std::process::Command, action: &ProjectAction) -> Result<ActionOutput, String> {
    let out = cmd.output().map_err(|e| format!("起動できません: {e}"))?;
    Ok(ActionOutput {
        id: action.id.clone(),
        status: out.status.code().unwrap_or(-1),
        stdout: truncate(&String::from_utf8_lossy(&out.stdout)),
        stderr: truncate(&String::from_utf8_lossy(&out.stderr)),
    })
}

pub fn run_action_full(project: &ProjectDirectory, action: &ProjectAction) -> Result<ActionOutput, String> {
    let mut cmd = command(project, action)?;
    let out = cmd.output().map_err(|e| format!("起動できません: {e}"))?;
    Ok(ActionOutput {
        id: action.id.clone(),
        status: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// ターミナルのタブで動かす。コマンドが終わるとタブの出力は残り、入力は受け付けない。
pub fn open_terminal(
    project: &ProjectDirectory,
    action: &ProjectAction,
) -> Result<Box<dyn crate::terminal::ShellIo + Send>, String> {
    crate::terminal::spawn_command(&launch_spec(project, action, HostOs::current())?)
}

pub fn spawn_permitted(
    home: &Path, project: &ProjectDirectory, action: &ProjectAction,
) -> Result<std::process::Child, String> {
    if permission(home, project)? != Some(true) {
        return Err("設定の「プロジェクト」でこのフォルダを許可して".into());
    }
    spawn(project, action)
}

/// 長時間走らせる用。呼び出し側が Child を保持して止める。
pub fn spawn(project: &ProjectDirectory, action: &ProjectAction) -> Result<std::process::Child, String> {
    let mut cmd = command(project, action)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd.stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("起動できません: {e}"))?;
    #[cfg(windows)]
    crate::project_ports::remember_action(&project.cwd, &child);
    crate::dlog::kv("project.action.started", &[("id", &action.id), ("pid", &child.id().to_string())]);
    Ok(child)
}

pub fn stop(child: &mut std::process::Child) -> std::io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    let pid = child.id();
    #[cfg(unix)]
    {
        // Resident actions are launched in their own group, including package-manager children.
        if unsafe { libc::kill(-(pid as i32), libc::SIGKILL) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
    }
    #[cfg(windows)]
    {
        let status = crate::sys::cmd("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output()?.status;
        if !status.success() && child.try_wait()?.is_none() {
            return Err(std::io::Error::other(format!("taskkill {status}")));
        }
    }
    #[cfg(not(any(unix, windows)))]
    child.kill()?;
    child.wait()?;
    crate::dlog::kv("project.action.stopped", &[("pid", &pid.to_string())]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-pact-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn add_and_run_echo() {
        let project = temp();
        let added = add(&project, "hello", "echo", vec!["ok-action".into()]).unwrap();
        assert_eq!(added.id, "a1");
        let out = run(&ProjectDirectory::new(&project, Location::Native).unwrap(), "hello").unwrap();
        assert_eq!(out.status, 0);
        assert!(out.stdout.contains("ok-action"), "{}", out.stdout);
        remove(&project.join("test-home"), &project, "a1").unwrap();
        assert!(load(&project).actions.is_empty());
        let _ = fs::remove_dir_all(&project);
    }

    #[test]
    fn worktree_timing_can_be_saved_and_selected() {
        let project = temp();
        let action = add(&project, "setup", "echo", vec!["ready".into()]).unwrap();
        let action = set_when(&project, &action.id, Some("worktree")).unwrap();
        assert_eq!(action.when.as_deref(), Some("worktree"));
        assert_eq!(for_when(&load(&project), "worktree"), vec![action]);
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn run_action_uses_target_worktree_cwd_with_source_action() {
        let source = temp();
        let target = temp();
        #[cfg(windows)]
        add(&source, "cwd", "cmd", vec!["/C".into(), "cd".into()]).unwrap();
        #[cfg(not(windows))]
        add(&source, "cwd", "pwd", vec![]).unwrap();
        let action = load(&source).actions.remove(0);
        let output = run_action(&ProjectDirectory::new(&target, Location::Native).unwrap(), &action).unwrap();
        assert_eq!(output.status, 0);
        let actual = output.stdout.trim();
        let actual = std::fs::canonicalize(actual).unwrap_or_else(|_| actual.into());
        let expected = std::fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
        assert_eq!(actual, expected);
        fs::remove_dir_all(source).unwrap();
        fs::remove_dir_all(target).unwrap();
    }

    #[test]
    fn long_japanese_output_ends_on_a_character_boundary() {
        assert_eq!(truncate(&"字".repeat(1334)), format!("{}…", "字".repeat(1333)));
    }

    #[test]
    fn removing_an_action_drops_its_schedules_before_reusing_its_id() {
        let project = temp();
        let action = add(&project, "古い予定", "echo", vec![]).unwrap();
        for name in [&action.id, &action.label] { crate::schedule::add(&project.join("test-home"), &project, name, 1, 0).unwrap(); }
        crate::schedule::add(&project.join("test-home"), &project, "other", 1, 0).unwrap();
        remove(&project.join("test-home"), &project, &action.label).unwrap();
        assert_eq!(add(&project, "新しい予定", "echo", vec![]).unwrap().id, action.id);
        let jobs = crate::schedule::load(&project.join("test-home"), &project).jobs;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].action_id, "other");
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn removing_a_duplicate_label_keeps_jobs_for_the_original_action() {
        let project = temp();
        let first = add(&project, "確認", "echo", vec![]).unwrap();
        let second = add(&project, "確認", "echo", vec![]).unwrap();
        crate::schedule::add(&project.join("test-home"), &project, &first.label, 1, 0).unwrap();
        remove(&project.join("test-home"), &project, &second.id).unwrap();
        assert_eq!(crate::schedule::load(&project.join("test-home"), &project).jobs[0].action_id, first.label);
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn resident_action_has_no_unread_output_pipes() {
        let project = temp();
        let action = add(&project, "ログ", "echo", vec![]).unwrap();
        let mut child = spawn(&ProjectDirectory::new(&project, Location::Native).unwrap(), &action).unwrap();
        assert!(child.stdout.is_none() && child.stderr.is_none());
        assert!(child.wait().unwrap().success());
        fs::remove_dir_all(project).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn preview_command_checks_current_permission_for_the_exact_folder() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("project");
        let other_cwd = home.path().join("other");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&other_cwd).unwrap();
        let project = ProjectDirectory::new(&cwd, Location::Native).unwrap();
        let other = ProjectDirectory::new(&other_cwd, Location::Native).unwrap();
        let action = add(&cwd, "start", "sleep", vec!["60".into()]).unwrap();
        assert!(spawn_permitted(home.path(), &project, &action).is_err());
        set_permission(home.path(), &other, true).unwrap();
        assert!(spawn_permitted(home.path(), &project, &action).is_err());
        set_permission(home.path(), &project, false).unwrap();
        assert!(spawn_permitted(home.path(), &project, &action).is_err());
        set_permission(home.path(), &project, true).unwrap();
        let mut child = spawn_permitted(home.path(), &project, &action).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        stop(&mut child).unwrap();
        assert!(child.try_wait().unwrap().is_some());
        set_permission(home.path(), &project, false).unwrap();
        assert!(spawn_permitted(home.path(), &project, &action).is_err());
    }

    #[test]
    fn wsl_action_uses_the_projects_distribution_and_linux_directory() {
        let project = ProjectDirectory::new(Path::new("/home/user/work"), Location::Wsl { distro: "Debian".into() }).unwrap();
        let action = ProjectAction { id: "a1".into(), label: "check".into(), program: "make".into(),
            args: vec!["one target".into()], when: None };
        let spec = launch_spec(&project, &action, HostOs::Windows).unwrap();
        assert_eq!(spec.program, "wsl.exe");
        assert_eq!(spec.cwd, None);
        assert_eq!(&spec.args[..4], ["-d", "Debian", "--cd", "/home/user/work"]);
        assert!(spec.args.ends_with(&["make".into(), "one target".into()]));
    }

    #[test]
    fn run_missing_is_refused() {
        let project = temp();
        assert_eq!(run(&ProjectDirectory::new(&project, Location::Native).unwrap(), "nope").unwrap_err(), "アクションがありません");
        let _ = fs::remove_dir_all(&project);
    }
}
