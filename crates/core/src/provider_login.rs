//! 公式 CLI のログインを対話端末で起動する。認証ファイルは読まない。

use crate::agent::location;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderLogin {
    Claude,
    Codex,
    OpenCode,
    Agy,
    Grok,
    Cursor,
    Devin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginCmd {
    pub program: String,
    pub args: Vec<String>,
    pub official_name: &'static str,
    pub label: &'static str,
}

pub fn from_name(raw: &str) -> Option<ProviderLogin> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" => Some(ProviderLogin::Claude),
        "codex" => Some(ProviderLogin::Codex),
        "opencode" => Some(ProviderLogin::OpenCode),
        "agy" | "antigravity" => Some(ProviderLogin::Agy),
        "grok" => Some(ProviderLogin::Grok),
        "cursor" | "cursor-agent" => Some(ProviderLogin::Cursor),
        "devin" => Some(ProviderLogin::Devin),
        _ => None,
    }
}

pub fn login_cmd(kind: ProviderLogin) -> LoginCmd {
    let (env, program, args, label): (&str, &str, &[&str], &str) = match kind {
        ProviderLogin::Claude => (
            "HISYOCODE_CLAUDE",
            "claude",
            &["auth", "login"],
            "Claude のログイン",
        ),
        ProviderLogin::Codex => ("HISYOCODE_CODEX", "codex", &["login"], "Codex のログイン"),
        ProviderLogin::OpenCode => (
            "HISYOCODE_OPENCODE",
            "opencode",
            &["auth", "login"],
            "OpenCode のログイン",
        ),
        ProviderLogin::Agy => (
            "HISYOCODE_AGY",
            "agy",
            &["acp", "--login"],
            "Antigravity のログイン",
        ),
        ProviderLogin::Grok => ("HISYOCODE_GROK", "grok", &["login"], "Grok のログイン"),
        ProviderLogin::Cursor => (
            "HISYOCODE_CURSOR",
            "cursor-agent",
            &["login"],
            "Cursor のログイン",
        ),
        ProviderLogin::Devin => (
            "HISYOCODE_DEVIN",
            "devin",
            &["auth", "login"],
            "Devin のログイン",
        ),
    };
    LoginCmd {
        program: bin(env, program),
        args: args.iter().map(|arg| (*arg).into()).collect(),
        official_name: program,
        label,
    }
}

pub fn available(cmd: &LoginCmd) -> bool {
    program_path(&cmd.program).is_some()
}

/// WSL 用のログイン端末起動引数。
pub fn wsl_launch(distro: &str, cwd: &str, cmd: &LoginCmd) -> Result<location::LaunchSpec, String> {
    let quoted = std::iter::once(cmd.official_name)
        .chain(cmd.args.iter().map(String::as_str))
        .map(|part| shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ");
    location::wsl_shell_launch(distro, cwd, &quoted).map_err(|err| err.to_string())
}

pub fn terminal_command(cmd: &LoginCmd) -> String {
    #[cfg(windows)]
    {
        std::iter::once(cmd.program.as_str())
            .chain(cmd.args.iter().map(String::as_str))
            .map(|part| format!("\"{}\"", part.replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(" ")
    }
    #[cfg(not(windows))]
    {
        std::iter::once(cmd.program.as_str())
            .chain(cmd.args.iter().map(String::as_str))
            .map(shell_quote)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn bin(env_name: &str, fallback: &str) -> String {
    std::env::var(env_name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

pub(crate) fn program_path(program: &str) -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    let names = if Path::new(program).extension().is_none() {
        let extensions = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".into());
        let mut names: Vec<String> = extensions
            .split(';')
            .chain([".PS1"])
            .filter(|ext| ext.starts_with('.') && ext[1..].bytes().all(|c| c.is_ascii_alphanumeric()))
            .map(|ext| format!("{program}{ext}"))
            .collect();
        names.push(program.to_string());
        names
    } else {
        vec![program.to_string()]
    };
    #[cfg(not(windows))]
    let names = vec![program.to_string()];
    if Path::new(program).is_absolute() || program.contains('/') || program.contains('\\') {
        return names.into_iter().map(std::path::PathBuf::from).find(|path| path.is_file());
    }
    let path = std::env::var_os("PATH")?;
    let found = std::env::split_paths(&path).flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|path| path.is_file());
    #[cfg(windows)]
    if found.is_none() && program.eq_ignore_ascii_case("cursor-agent") {
        let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("cursor-agent");
        return names.iter().map(|name| dir.join(name)).find(|path| path.is_file());
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_provider_uses_its_official_login_command() {
        for (name, args) in [
            ("claude", vec!["auth", "login"]),
            ("codex", vec!["login"]),
            ("opencode", vec!["auth", "login"]),
            ("agy", vec!["acp", "--login"]),
            ("grok", vec!["login"]),
            ("cursor", vec!["login"]),
            ("devin", vec!["auth", "login"]),
        ] {
            let kind = from_name(name).expect("provider");
            assert_eq!(login_cmd(kind).args, args);
        }
        assert_eq!(from_name("Antigravity"), Some(ProviderLogin::Agy));
    }

    #[test]
    fn cursor_windows_shims_resolve_the_packaged_executable() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("cursor-agent.cmd");
        std::fs::write(&shim, b"").unwrap();
        let ps1 = shim.with_extension("ps1");
        std::fs::write(&ps1, b"").unwrap();
        for version in ["2026.9.30-a1", "2026.11.2-07-08-09-a2", "2026.12.1-a3.new"] {
            let path = dir.path().join("versions").join(version);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("node.exe"), []).unwrap();
            std::fs::write(path.join("index.js"), []).unwrap();
        }
        let actual = dir.path().join("versions").join("2026.11.2-07-08-09-a2");
        for launcher in [&shim, &ps1] {
            assert_eq!(cursor_native_target(launcher), Some((
                actual.join("node.exe"), vec![actual.join("index.js").to_string_lossy().into_owned()],
            )));
        }
        let exe = shim.with_extension("exe");
        std::fs::write(&exe, []).unwrap();
        assert_eq!(cursor_native_target(&shim), Some((exe, vec![])));
    }

    #[test]
    fn wsl_login_builds_shell_command_for_the_requested_distro() {
        let cmd = login_cmd(ProviderLogin::Claude);
        let spec = wsl_launch("Ubuntu", "/home/user/project", &cmd).unwrap();
        assert_eq!(spec.program, "wsl.exe");
        assert_eq!(
            spec.args[..4],
            ["-d", "Ubuntu", "--cd", "/home/user/project"]
        );
        assert_eq!(
            spec.args[4..],
            ["--exec", "bash", "-lc", "'claude' 'auth' 'login'"]
        );
    }
}

/// npm の Windows shim は Node で実行し、外部コンソールを経由しない。
#[cfg(windows)]
pub(crate) fn native_cli(program: &str) -> Option<(std::path::PathBuf, Vec<String>)> {
    let path = program_path(program)?;
    if path.extension().is_none_or(|ext| !ext.eq_ignore_ascii_case("exe")) {
        let name = path.file_stem()?.to_str()?;
        let lower = name.to_ascii_lowercase();
        if lower == "cursor-agent" || lower == "agent" {
            return cursor_native_target(&path);
        }
        let modules = path.parent()?.join("node_modules");
        let package = match lower.as_str() {
            "codex" => "@openai/codex",
            "claude" => "@anthropic-ai/claude-code",
            "opencode" if modules.join("@opencode/cli").is_dir() => "@opencode/cli",
            "opencode" => "opencode-ai",
            _ => return None,
        };
        let package = modules.join(package);
        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(package.join("package.json")).ok()?,
        ).ok()?;
        let entry = manifest["bin"]
            .as_str()
            .or_else(|| manifest["bin"][lower.as_str()].as_str())
            .or_else(|| manifest["bin"][name].as_str())?;
        let script = package.join(entry);
        let node = program_path("node.exe")?;
        return script.is_file().then(|| (node, vec![script.to_string_lossy().into_owned()]));
    }
    Some((path, Vec::new()))
}

/// Resolve the installed Cursor package behind the Windows launchers.
#[cfg(any(windows, test))]
fn cursor_native_target(shim: &Path) -> Option<(std::path::PathBuf, Vec<String>)> {
    if !shim.extension().is_some_and(|ext| ["cmd", "bat", "ps1"].iter().any(|name| ext.eq_ignore_ascii_case(name))) {
        return None;
    }
    let executable = shim.with_extension("exe");
    if executable.is_file() { return Some((executable, Vec::new())); }
    let root = shim.parent()?;
    let node_entry = |dir: &Path| {
        let node = dir.join("node.exe");
        let entry = dir.join("index.js");
        (node.is_file() && entry.is_file()).then(|| (node, vec![entry.to_string_lossy().into_owned()]))
    };
    if let Some(command) = node_entry(root) { return Some(command); }
    std::fs::read_dir(root.join("versions")).ok()?.flatten().filter_map(|entry| {
        let name = entry.file_name();
        let version = cursor_package_version(name.to_str()?)?;
        Some((version, node_entry(&entry.path())?))
    }).max_by_key(|(version, _)| *version).map(|(_, command)| command)
}

#[cfg(any(windows, test))]
fn cursor_package_version(name: &str) -> Option<[u32; 6]> {
    let (stamp, commit) = name.rsplit_once('-')?;
    if commit.is_empty() || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) { return None; }
    let mut stamp = stamp.split('-');
    let mut date = stamp.next()?.split('.');
    let mut parts = [0; 6];
    for part in &mut parts[..3] { *part = date.next()?.parse().ok()?; }
    if date.next().is_some() { return None; }
    if let Some(hour) = stamp.next() {
        parts[3] = hour.parse().ok()?;
        parts[4] = stamp.next()?.parse().ok()?;
        parts[5] = stamp.next()?.parse().ok()?;
    }
    stamp.next().is_none().then_some(parts)
}
