use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecideReq {
    pub runtime: String,
    pub session_id: String,
    pub cwd: String,
    pub action: String,
    #[serde(default)]
    pub call_id: String,
}

pub fn decide(req: DecideReq) -> Result<String, String> {
    if req.call_id.trim().is_empty() {
        return Err("承認の対象が特定できません".into());
    }
    Err("外の端末には承認を送れません".into())
}

pub fn apply_mode(runtime: &str, mode: &str) -> Result<(), String> {
    apply_mode_at(runtime, mode, &crate::agent::location::Location::Native)
}

pub fn apply_mode_at(
    runtime: &str,
    mode: &str,
    location: &crate::agent::location::Location,
) -> Result<(), String> {
    let mode = mode.trim();
    if mode.is_empty() || !matches!(runtime, "claude" | "codex") {
        return Ok(());
    }
    let paths = crate::provider_paths::ProviderPaths::resolve(&crate::sys::home_dir(), location)
        .map_err(|err| err.to_string())?;
    match runtime {
        "claude" => set_claude_mode(paths.claude(), mode),
        _ => set_codex_mode(&crate::sys::home_dir(), paths.codex(), mode),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcHit {
    pub pid: String,
    pub tty: String,
}

// Devin はセッションごとの session_locks/<id>.lock が正確な pid を持つ。
// ps のコマンド名・cwd 推測だと同じディレクトリの別セッションを選ぶことがあるので、
// Devin ではロックの pid だけを使う(ロックが無ければ対象プロセス無し)。
fn devin_lock_hit(session: &str) -> Option<ProcHit> {
    if session.is_empty() {
        return None;
    }
    let lock = crate::sys::home_dir()
        .join(".local/share/devin/cli/session_locks")
        .join(format!("{session}.lock"));
    let pid = fs::read_to_string(lock).ok()?.trim().parse::<u32>().ok()?;
    // pid の使い回しで別プロセスを掴まないよう devin 系コマンドだけを信用する
    let cmdline = fs::read_to_string(format!("/proc/{pid}/cmdline")).ok()?;
    if !cmdline.contains("devin") {
        return None;
    }
    let out = crate::sys::cmd("ps")
        .args(["-o", "tty=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let tty = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // tty が無くても pid は正確。kill は pid で効く。
    Some(ProcHit {
        pid: pid.to_string(),
        tty,
    })
}

pub fn find_proc(runtime: &str, session: &str, cwd: &str) -> Option<ProcHit> {
    find_unique_proc(runtime, session, cwd).ok()
}

pub fn find_unique_proc(runtime: &str, session: &str, cwd: &str) -> Result<ProcHit, String> {
    // Devin はロックの pid だけで一意。他はスコアが並んだら拒否する。
    if runtime == "devin" {
        return devin_lock_hit(session).ok_or_else(|| "動いているターミナルが見つかりません".into());
    }
    find_ranked(runtime, session, cwd).and_then(pick_unique)
}

fn find_ranked(runtime: &str, session: &str, cwd: &str) -> Result<Vec<(i32, ProcHit)>, String> {
    let needle = match runtime {
        "claude" => "claude",
        "codex" => "codex",
        "opencode" => "opencode",
        "cursor" => "cursor",
        "grok" => "grok",
        _ => runtime,
    };
    let out = crate::sys::cmd("ps")
        .args(["-axo", "pid=,tty=,command="])
        .output()
        .map_err(|err| err.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let cwd = cwd.trim_end_matches('/');
    let mut ranked: Vec<(i32, ProcHit)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, char::is_whitespace);
        let Some(pid) = parts.next().map(str::trim).filter(|pid| !pid.is_empty()) else {
            continue;
        };
        let Some(tty) = parts.next().map(str::trim) else {
            continue;
        };
        let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
        if !cmd.contains(needle) {
            continue;
        }
        if cmd.contains("hisyocode") || cmd.contains("grep") {
            continue;
        }
        if tty.is_empty() || tty == "?" || tty == "??" || tty == "-" {
            continue;
        }
        let mut score = 1;
        if !session.is_empty() && cmd.contains(&session.to_ascii_lowercase()) {
            score += 5;
        }
        if !cwd.is_empty() {
            if let Some(pc) = proc_cwd(pid) {
                let pc_trim = pc.trim_end_matches('/');
                let cwd_trim = cwd.trim_end_matches('/');
                let pc_path = Path::new(pc_trim);
                let cwd_path = Path::new(cwd_trim);
                if pc_path == cwd_path {
                    score += 8;
                } else if pc_path.starts_with(cwd_path) || cwd_path.starts_with(pc_path) {
                    score += 3;
                }
            }
        }
        ranked.push((score, ProcHit { pid: pid.to_string(), tty: tty.to_string() }));
    }
    Ok(ranked)
}

/// 名前だけの一致(スコア1)は捨てる。最高点が並んだら対象を特定できない。
pub(crate) fn pick_unique(mut ranked: Vec<(i32, ProcHit)>) -> Result<ProcHit, String> {
    ranked.retain(|(score, _)| *score >= 4);
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.pid.cmp(&b.1.pid)));
    match ranked.as_slice() {
        [] => Err("動いているターミナルが見つかりません".into()),
        [(_, hit)] => Ok(hit.clone()),
        [first, second, ..] if first.0 == second.0 => Err("対象の端末を一意に特定できません".into()),
        [(_, hit), ..] => Ok(hit.clone()),
    }
}

fn proc_cwd(pid: &str) -> Option<String> {
    let proc = PathBuf::from(format!("/proc/{pid}/cwd"));
    if let Ok(p) = fs::read_link(proc) {
        return Some(p.to_string_lossy().into());
    }
    let mut cmd = crate::sys::cmd("lsof");
    cmd.args(["-Fn", "-a", "-p", pid, "-d", "cwd"]);
    let out = timed(cmd, 800)?;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("n") {
            return Some(p.to_string());
        }
    }
    None
}

fn timed(mut cmd: Command, ms: u64) -> Option<String> {
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => {
                let mut s = String::new();
                if let Some(mut o) = child.stdout.take() {
                    let _ = std::io::Read::read_to_string(&mut o, &mut s);
                }
                return Some(s);
            }
            Ok(Some(_)) => return None,
            Ok(None) if start.elapsed() > Duration::from_millis(ms) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return None,
        }
    }
}

fn set_claude_mode(config_dir: &Path, mode: &str) -> Result<(), String> {
    let path = config_dir.join("settings.json");
    let mut v = if let Ok(raw) = fs::read_to_string(&path) {
        serde_json::from_str::<serde_json::Value>(&raw).unwrap_or(serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    if let Some(obj) = v.as_object_mut() {
        let perms = obj
            .entry("permissions")
            .or_insert_with(|| serde_json::json!({}));
        if !perms.is_object() {
            *perms = serde_json::json!({});
        }
        if let Some(perms_obj) = perms.as_object_mut() {
            perms_obj.insert("defaultMode".into(), serde_json::Value::String(mode.into()));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(path, serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

fn is_toml_key(line: &str, key: &str) -> bool {
    let trimmed = line.trim_start();
    let Some(rest) = trimmed.strip_prefix(key) else {
        return false;
    };
    let rest = rest.trim_start();
    rest.starts_with('=')
}

fn set_codex_mode(home: &Path, config_dir: &Path, mode: &str) -> Result<(), String> {
    use crate::codex_config_file;
    let path = codex_config_file::destination(&config_dir.join("config.toml")).map_err(|e| e.to_string())?;
    let _lease = codex_config_file::lease(home, &path).map_err(|e| e.to_string())?;
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.to_string()),
    };
    toml::from_str::<toml::Table>(&raw).map_err(|e| e.to_string())?;
    let line = format!("approval_policy = \"{mode}\"");
    let lines: Vec<&str> = raw.lines().collect();
    let first_section = lines
        .iter()
        .position(|l| l.trim_start().starts_with('['))
        .unwrap_or(lines.len());
    let mut replaced = false;
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 1);
    for (idx, l) in lines.iter().enumerate() {
        if idx < first_section && is_toml_key(l, "approval_policy") {
            if !replaced {
                out.push(line.clone());
                replaced = true;
            }
        } else {
            out.push((*l).to_string());
        }
    }
    if !replaced {
        let insert_at = first_section.min(out.len());
        out.insert(insert_at, line);
    }
    let next = if out.is_empty() {
        String::new()
    } else {
        format!("{}\n", out.join("\n"))
    };
    toml::from_str::<toml::Table>(&next).map_err(|e| e.to_string())?;
    codex_config_file::replace(&path, next.as_bytes()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(pid: &str, tty: &str) -> ProcHit {
        ProcHit { pid: pid.into(), tty: tty.into() }
    }

    #[test]
    fn codex_mode_and_mcp_updates_share_the_config_lease() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let config_dir = home.join(".codex");
        let path = config_dir.join("config.toml");
        let lease = crate::codex_config_file::lease(home, &path).unwrap();
        let (started, ready) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let config_dir = &config_dir;
            scope.spawn(move || {
                started.send(()).unwrap();
                done.send(set_codex_mode(home, config_dir, "never")).unwrap();
            });
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(finished.recv_timeout(Duration::from_millis(30)), Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
            crate::codex_config_file::replace(&path, b"[mcp_servers.remote]\nurl = 'https://mcp.example'\n").unwrap();
            drop(lease);
            finished.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        });
        let config: toml::Table = fs::read_to_string(&path).unwrap().parse().unwrap();
        assert_eq!(config["approval_policy"].as_str(), Some("never"));
        assert_eq!(config["mcp_servers"]["remote"]["url"].as_str(), Some("https://mcp.example"));
    }

    #[test]
    fn pick_unique_refuses_ties_and_weak_scores() {
        assert_eq!(
            pick_unique(vec![(1, hit("1", "pts/1"))]).unwrap_err(),
            "動いているターミナルが見つかりません"
        );
        let one = pick_unique(vec![(8, hit("1", "pts/1")), (3, hit("2", "pts/2"))]).unwrap();
        assert_eq!(one.pid, "1");
        assert_eq!(
            pick_unique(vec![(8, hit("1", "pts/1")), (8, hit("2", "pts/2"))]).unwrap_err(),
            "対象の端末を一意に特定できません"
        );
        let best = pick_unique(vec![(13, hit("1", "pts/1")), (8, hit("2", "pts/2"))]).unwrap();
        assert_eq!(best.pid, "1");
    }

    #[test]
    fn decide_reports_that_an_external_approval_cannot_be_delivered() {
        let err = decide(DecideReq {
            runtime: "claude".into(),
            session_id: "external".into(),
            cwd: String::new(),
            action: "allow".into(),
            call_id: "call-1".into(),
        })
        .unwrap_err();
        assert_eq!(err, "外の端末には承認を送れません");
    }

    #[test]
    fn decide_refuses_empty_call_id() {
        let err = decide(DecideReq {
            runtime: "claude".into(),
            session_id: "s".into(),
            cwd: "/tmp/example".into(),
            action: "allow".into(),
            call_id: String::new(),
        })
        .unwrap_err();
        assert_eq!(err, "承認の対象が特定できません");
    }
}
