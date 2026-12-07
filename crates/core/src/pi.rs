use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const HISYOCODE: &str = include_str!("../secretary-agent/hisyocode");
const SYSTEM: &str = include_str!("../secretary-agent/SYSTEM.md");
const AGENTS: &str = include_str!("../secretary-agent/AGENTS.md");

pub fn available() -> bool {
    which("pi")
}

pub fn seed() -> Result<(), String> {
    crate::skills::sync_bundled()?;
    ensure()
}

pub(crate) fn ensure() -> Result<(), String> {
    crate::skills::ensure()?;
    let home = crate::secretary::home_dir();
    for dir in [".pi", "bin", "state", "work", "memories/journal"] {
        fs::create_dir_all(home.join(dir)).map_err(|error| error.to_string())?;
    }
    let cli = home.join("bin/hisyocode");
    write_changed(&cli, HISYOCODE)?;
    make_executable(&cli)?;
    write_changed(&home.join(".pi/SYSTEM.md"), SYSTEM)?;
    write_changed(&home.join("AGENTS.md"), AGENTS)?;
    Ok(())
}

pub fn write_fleet(agents: &[crate::scan::Agent]) {
    let home = crate::secretary::home_dir();
    let _ = fs::create_dir_all(home.join("state"));
    let slim: Vec<serde_json::Value> = agents
        .iter()
        .map(|s| {
            serde_json::json!({
                "id": s.id,
                "name": s.name,
                "runtime": s.runtime,
                "model": s.model,
                "status": s.status,
                "task": s.task,
                "goal": s.goal,
                "cwd": s.cwd,
                "last": s.last_event,
                "permit": s.permit.kind,
                "permitTitle": s.permit.title,
                "parent": s.parent_id,
                "kind": s.agent_kind,
                "touching": s.touching,
                "session": s.session_id,
                "path": s.path,
                "started": s.started_at,
            })
        })
        .collect();
    if let Err(error) = save_fleet(&home, &slim) {
        crate::dlog::err("secretary.fleet", &error);
    }
    if let Some(repo) = crate::update::repo_path() {
        let _ = fs::write(home.join("state/repo.txt"), repo.to_string_lossy().as_bytes());
    }
}

pub(crate) fn write_owned_fleet(threads: &[crate::agent::ThreadInfo]) -> Result<(), String> {
    use crate::agent::SessionStatus;
    let home = crate::secretary::home_dir();
    let rows = threads
        .iter()
        .filter(|thread| !thread.status.is_exited())
        .map(|thread| {
            let status = match thread.status {
                SessionStatus::Running => "running",
                SessionStatus::WaitingApproval => "waiting",
                _ => "idle",
            };
            serde_json::json!({
                "id": thread.thread_id.0,
                "name": thread.prompt_title.as_deref().unwrap_or(&thread.thread_id.0),
                "runtime": thread.provider.0,
                "session": thread.native_session_id,
                "status": status,
                "started": thread.started_at_ms,
            })
        })
        .collect::<Vec<_>>();
    save_fleet(&home, &rows)
}

fn save_fleet(home: &Path, rows: &[Value]) -> Result<(), String> {
    let dir = home.join("state");
    let path = dir.join("fleet.json");
    let bytes = serde_json::to_vec_pretty(rows).map_err(|error| error.to_string())?;
    if fs::read(&path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    crate::events::save_atomic(&dir, &path, &bytes).map_err(str::to_owned)
}

pub fn write_issues(rows: &[crate::feedback::FeedbackIssue]) {
    let home = crate::secretary::home_dir();
    let _ = fs::create_dir_all(home.join("state"));
    let slim: Vec<serde_json::Value> = rows
        .iter()
        .take(20)
        .map(|i| {
            serde_json::json!({
                "number": i.number,
                "title": i.title,
                "state": i.state,
                "url": i.url,
            })
        })
        .collect();
    let _ = fs::write(
        home.join("state/issues.json"),
        serde_json::to_string_pretty(&slim).unwrap_or_else(|_| "[]".into()),
    );
}

static LOCK: Mutex<()> = Mutex::new(());

pub fn capable(id: &str) -> bool {
    matches!(
        id,
        "auto" | "pi" | "xai" | "codex" | "claude" | ""
    )
}

pub fn run(append: &str, user: &str, model: &str, provider: &str) -> Result<String, String> {
    if !available() {
        return Err("pi がありません。npm i -g @mariozechner/pi-coding-agent で入れてください".into());
    }
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    ensure()?;
    let home = crate::secretary::home_dir();
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(home.join("bin")).chain(std::env::split_paths(&inherited_path)),
    )
    .map_err(|error| error.to_string())?;
    let cont = home.join(".pi/session").exists();
    let mut args: Vec<String> = vec![
        "-p".into(),
        "--mode".into(),
        "json".into(),
        "--approve".into(),
        "--name".into(),
        "hisyocode-secretary".into(),
        "--tools".into(),
        "read,write,edit,bash".into(),
    ];
    args.extend(skill_args(crate::skills::enabled_skill_files()?));
    if cont {
        args.push("--continue".into());
    }
    if !provider.is_empty() {
        args.push("--provider".into());
        args.push(provider.into());
    }
    if !model.trim().is_empty() {
        args.push("--model".into());
        args.push(model.trim().into());
    }
    if !append.trim().is_empty() {
        args.push("--append-system-prompt".into());
        args.push(append.into());
    }
    args.push(user.into());
    let raw = spawn(&home, &path, &args)?;
    if raw.trim().is_empty() {
        return Err("pi から応答がありませんでした".into());
    }
    let _ = fs::write(home.join(".pi/session"), "1");
    Ok(extract(&raw))
}

pub(crate) fn propose_work_split(prompt: &str, model: &str, provider: &str) -> Result<String, String> {
    let workspace = tempfile::tempdir().map_err(|error| error.to_string())?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut args = vec!["-p".into(), "--mode".into(), "json".into(), "--no-session".into(),
        "--no-tools".into(), "--no-extensions".into(), "--no-skills".into(), "--no-context-files".into()];
    if !provider.is_empty() {
        args.extend(["--provider".into(), provider.into()]);
    }
    if !model.trim().is_empty() {
        args.extend(["--model".into(), model.into()]);
    }
    args.push(prompt.into());
    spawn(workspace.path(), &path, &args).map(|raw| extract(&raw))
}

pub fn provider_flag(id: &str) -> &'static str {
    match id {
        "xai" => "xai",
        "codex" => "openai",
        "claude" => "anthropic",
        _ => "",
    }
}

fn spawn(home: &Path, path: &OsStr, args: &[String]) -> Result<String, String> {
    let mut cmd = crate::sys::cmd("pi");
    cmd.args(args)
        .current_dir(home)
        .env("PATH", path)
        .env("HISYOCODE_HOME", home)
        .env("PI_NO_UPDATE", "1")
        .stdin(Stdio::null());
    run_pi(&mut cmd, Duration::from_secs(180))
}

fn run_pi(cmd: &mut std::process::Command, timeout: Duration) -> Result<String, String> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out = std::thread::spawn(move || std::io::read_to_string(stdout));
    let err = std::thread::spawn(move || std::io::read_to_string(stderr));
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if start.elapsed() >= timeout => break Err("pi の応答が時間内に終わりません".into()),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => break Err(error.to_string()),
        }
    };
    if status.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let stdout = out.join().expect("pi stdout reader");
    let stderr = err.join().expect("pi stderr reader");
    let status = status?;
    let stdout = stdout.map_err(|e| e.to_string())?;
    if !stdout.trim().is_empty() {
        Ok(stdout.trim().to_owned())
    } else if status.success() {
        Err("pi から応答がありませんでした".into())
    } else {
        Err(stderr.map_err(|e| e.to_string())?.trim().to_owned())
    }
}

fn extract(raw: &str) -> String {
    let mut last = String::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
            let t = text_of(&v);
            if !t.is_empty() && (ty.contains("text") || ty.contains("message") || ty.contains("assistant") || ty.is_empty())
            {
                last = t;
            }
        } else if !line.starts_with('{') {
            last = line.into();
        }
    }
    if last.is_empty() {
        raw.trim().into()
    } else {
        last
    }
}

fn text_of(v: &Value) -> String {
    if let Some(s) = v.get("text").and_then(|x| x.as_str()) {
        return s.into();
    }
    if let Some(s) = v.pointer("/message/content").and_then(|x| x.as_str()) {
        return s.into();
    }
    if let Some(s) = v.pointer("/delta/text").and_then(|x| x.as_str()) {
        return s.into();
    }
    if let Some(arr) = v.pointer("/message/content").and_then(|x| x.as_array()) {
        return arr
            .iter()
            .filter_map(|x| x.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("");
    }
    String::new()
}

fn skill_args(paths: Vec<PathBuf>) -> Vec<String> {
    let mut args = vec!["--no-skills".into()];
    for path in paths {
        args.push("--skill".into());
        args.push(path.to_string_lossy().into_owned());
    }
    args
}

fn write_changed(path: &Path, body: &str) -> Result<(), String> {
    if fs::read(path).is_ok_and(|old| old == body.as_bytes()) {
        return Ok(());
    }
    crate::events::save_atomic(path.parent().unwrap(), path, body.as_bytes()).map_err(str::to_owned)
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)
        .map_err(|error| error.to_string())?
        .permissions();
    if permissions.mode() & 0o100 == 0 {
        permissions.set_mode(permissions.mode() | 0o100);
        fs::set_permissions(path, permissions).map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), String> {
    Ok(())
}

fn which(bin: &str) -> bool {
    crate::sys::has_bin(bin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn reads_both_full_pipes_before_pi_exits() {
        let mut pi = crate::sys::cmd("python3");
        pi.args(["-c", "import sys; sys.stderr.write('e' * 1048576); sys.stdout.write('a' * 1048576)"]);
        assert_eq!(run_pi(&mut pi, Duration::from_secs(10)).unwrap(), "a".repeat(1048576));
    }

    #[test]
    fn secretary_pi_passes_explicit_skill_file_arguments() {
        let args = skill_args(vec![
            PathBuf::from("home with spaces/skills/hisyocode-ops/SKILL.md"),
            PathBuf::from("home with spaces/skills/my-skill/SKILL.md"),
        ]);
        assert_eq!(
            args,
            [
                "--no-skills",
                "--skill",
                "home with spaces/skills/hisyocode-ops/SKILL.md",
                "--skill",
                "home with spaces/skills/my-skill/SKILL.md",
            ]
        );
    }
}
