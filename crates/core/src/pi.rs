use serde_json::Value;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const HISYOCODE: &str = include_str!("../secretary-agent/hisyocode");
const SYSTEM: &str = include_str!("../secretary-agent/SYSTEM.md");
const AGENTS: &str = include_str!("../secretary-agent/AGENTS.md");
const SKILL_OPS: &str = include_str!("../secretary-agent/skills/ops/SKILL.md");
const SKILL_MEM: &str = include_str!("../secretary-agent/skills/memory/SKILL.md");
const SKILL_VOICE: &str = include_str!("../secretary-agent/skills/voice/SKILL.md");

pub fn available() -> bool {
    which("pi")
}

pub fn seed() -> Result<(), String> {
    let home = crate::secretary::home_dir();
    for d in [
        ".pi",
        "bin",
        "state",
        "work",
        "memories/journal",
        "skills/hisyocode-ops",
        "skills/hisyocode-memory",
        "skills/hisyocode-voice",
        "skills/hisyocode-extend",
        "skills/hisyocode-db",
        "skills/hisyocode-inspect",
        "skills/hisyocode-guide",
        "skills/hisyocode-bug",
    ] {
        fs::create_dir_all(home.join(d)).map_err(|e| e.to_string())?;
    }
    fs::write(home.join(".pi/SYSTEM.md"), SYSTEM).map_err(|e| e.to_string())?;
    fs::write(home.join("AGENTS.md"), AGENTS).map_err(|e| e.to_string())?;
    write_if_absent(&home.join("skills/hisyocode-ops/SKILL.md"), SKILL_OPS);
    write_if_absent(&home.join("skills/hisyocode-memory/SKILL.md"), SKILL_MEM);
    write_if_absent(&home.join("skills/hisyocode-voice/SKILL.md"), SKILL_VOICE);
    fs::write(
        home.join("skills/hisyocode-extend/SKILL.md"),
        include_str!("../secretary-agent/skills/extend/SKILL.md"),
    )
    .map_err(|e| e.to_string())?;
    fs::write(
        home.join("skills/hisyocode-db/SKILL.md"),
        include_str!("../secretary-agent/skills/db/SKILL.md"),
    )
    .map_err(|e| e.to_string())?;
    fs::write(
        home.join("skills/hisyocode-inspect/SKILL.md"),
        include_str!("../secretary-agent/skills/inspect/SKILL.md"),
    )
    .map_err(|e| e.to_string())?;
    fs::write(
        home.join("skills/hisyocode-bug/SKILL.md"),
        include_str!("../secretary-agent/skills/bug/SKILL.md"),
    )
    .map_err(|e| e.to_string())?;
    let _ = fs::create_dir_all(home.join("skills/hisyocode-guide/docs"));
    fs::write(
        &home.join("skills/hisyocode-guide/SKILL.md"),
        include_str!("../secretary-agent/skills/guide/SKILL.md"),
    )
    .map_err(|e| e.to_string())?;
    let _ = fs::remove_file(home.join("skills/hisyocode-guide/docs/使い方.md"));
    fs::write(
        home.join("skills/hisyocode-guide/docs/usage.md"),
        include_str!("../secretary-agent/skills/guide/docs/usage.md"),
    )
    .map_err(|e| e.to_string())?;
    write_bin(&home.join("bin/hisyocode"), HISYOCODE)?;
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
    let _ = fs::write(
        home.join("state/fleet.json"),
        serde_json::to_string_pretty(&slim).unwrap_or_else(|_| "[]".into()),
    );
    if let Some(repo) = crate::update::repo_path() {
        let _ = fs::write(home.join("state/repo.txt"), repo.to_string_lossy().as_bytes());
    }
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
        return Err("pi がない。npm i -g @mariozechner/pi-coding-agent".into());
    }
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    seed()?;
    let home = crate::secretary::home_dir();
    write_fleet(&crate::scan::last_list());
    let path = format!("{}:{}", home.join("bin").display(), std::env::var("PATH").unwrap_or_default());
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
        return Err("pi が空を返した".into());
    }
    let _ = fs::write(home.join(".pi/session"), "1");
    Ok(extract(&raw))
}

pub fn provider_flag(id: &str) -> &'static str {
    match id {
        "xai" => "xai",
        "codex" => "openai",
        "claude" => "anthropic",
        _ => "",
    }
}

fn spawn(home: &Path, path: &str, args: &[String]) -> Result<String, String> {
    let mut cmd = crate::sys::cmd("pi");
    cmd.args(args)
        .current_dir(home)
        .env("PATH", path)
        .env("HISYOCODE_HOME", home)
        .env("PI_NO_UPDATE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let mut out = String::new();
                if let Some(mut o) = child.stdout.take() {
                    let _ = o.read_to_string(&mut out);
                }
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    let _ = e.read_to_string(&mut err);
                }
                let text = out.trim().to_string();
                if !text.is_empty() {
                    return Ok(text);
                }
                if st.success() {
                    return Err("pi が空を返した".into());
                }
                return Err(err.trim().to_string());
            }
            Ok(None) if start.elapsed() > Duration::from_secs(180) => {
                let _ = child.kill();
                return Err("pi が長い".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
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

fn write_if_absent(path: &Path, body: &str) {
    if !path.exists() {
        let _ = fs::write(path, body);
    }
}

fn write_bin(path: &Path, body: &str) -> Result<(), String> {
    fs::write(path, body).map_err(|e| e.to_string())?;
    let _ = crate::sys::cmd("chmod").args(["+x", &path.to_string_lossy()]).status();
    Ok(())
}

fn which(bin: &str) -> bool {
    crate::sys::has_bin(bin)
}
