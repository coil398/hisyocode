use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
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
        return Err("承認の対象が特定できない".into());
    }
    let keys = keys_for(&req.runtime, &req.action)?;
    let hit = find_unique_proc(&req.runtime, &req.session_id, &req.cwd)?;
    write_tty(&hit.tty, keys)?;
    Ok(format!("送った · {}", hit.tty))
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
        _ => set_codex_mode(paths.codex(), mode),
    }
}

fn keys_for(runtime: &str, action: &str) -> Result<&'static str, String> {
    Ok(match (runtime, action) {
        ("codex", "allow") | ("codex", "once") => "y\r",
        ("codex", "always") => "a\r",
        ("codex", "deny") => "n\r",
        ("claude", "allow") | ("claude", "once") => "1\r",
        ("claude", "always") => "2\r",
        ("claude", "deny") => "3\r",
        ("opencode", "allow") | ("opencode", "once") => "y\r",
        ("opencode", "always") => "a\r",
        ("opencode", "deny") => "n\r",
        ("cursor", "allow") | ("cursor", "once") => "y\r",
        ("cursor", "always") => "a\r",
        ("cursor", "deny") => "n\r",
        _ => return Err("この操作は未対応".into()),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcHit {
    pub pid: String,
    pub tty: String,
}

pub fn write_tty_pub(tty: &str, keys: &str) -> Result<(), String> {
    write_tty(tty, keys)
}

// Devin はセッションごとの session_locks/<id>.lock が正確な pid を持つ。
// ps のコマンド名・cwd 推測だと同じディレクトリの別セッション端末に書き込むので、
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
    // tty が無くても pid は正確。kill は pid で効く。stop のキー送信は write_tty が弾く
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
        return devin_lock_hit(session).ok_or_else(|| "動いているターミナルが見つからない".into());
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
        [] => Err("動いているターミナルが見つからない".into()),
        [(_, hit)] => Ok(hit.clone()),
        [first, second, ..] if first.0 == second.0 => Err("対象の端末を一意に特定できない".into()),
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

fn write_tty(tty: &str, keys: &str) -> Result<(), String> {
    if tty.is_empty() || tty.contains('?') {
        return Err("割り込めるターミナルがない".into());
    }
    let path = if tty.starts_with('/') {
        PathBuf::from(tty)
    } else {
        PathBuf::from(format!("/dev/{tty}"))
    };
    if !path.exists() {
        return Err(format!("{}: そのような端末はない", path.display()));
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(keys.as_bytes()).map_err(|e| e.to_string())?;
    Ok(())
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

fn set_codex_mode(config_dir: &Path, mode: &str) -> Result<(), String> {
    let path = config_dir.join("config.toml");
    let raw = fs::read_to_string(&path).unwrap_or_default();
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
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(path, next).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(pid: &str, tty: &str) -> ProcHit {
        ProcHit { pid: pid.into(), tty: tty.into() }
    }

    #[test]
    fn pick_unique_refuses_ties_and_weak_scores() {
        assert_eq!(
            pick_unique(vec![(1, hit("1", "pts/1"))]).unwrap_err(),
            "動いているターミナルが見つからない"
        );
        let one = pick_unique(vec![(8, hit("1", "pts/1")), (3, hit("2", "pts/2"))]).unwrap();
        assert_eq!(one.pid, "1");
        assert_eq!(
            pick_unique(vec![(8, hit("1", "pts/1")), (8, hit("2", "pts/2"))]).unwrap_err(),
            "対象の端末を一意に特定できない"
        );
        let best = pick_unique(vec![(13, hit("1", "pts/1")), (8, hit("2", "pts/2"))]).unwrap();
        assert_eq!(best.pid, "1");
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
        assert_eq!(err, "承認の対象が特定できない");
    }
}
