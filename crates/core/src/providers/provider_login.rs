//! 公式 CLI のログインを対話端末で起動する。認証ファイルは読まない。

use crate::providers::account_profiles::{self, ProfilePaths};
use crate::agent::location::{self, CommandSpec, HostOs, LaunchSpec, Location};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderLogin {
    Claude,
    Codex,
    OpenCode,
    Agy,
    Grok,
    Sakana,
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
        "sakana" | "sakana code" => Some(ProviderLogin::Sakana),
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
        ProviderLogin::Sakana => ("HISYOCODE_SAKANA", "sakana", &["login"], "Sakana Code のログイン"),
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

pub fn logout_cmd(kind: ProviderLogin) -> LoginCmd {
    let (env, program, args, label): (&str, &str, &[&str], &str) = match kind {
        ProviderLogin::Claude => ("HISYOCODE_CLAUDE", "claude", &["auth", "logout"], "Claude のログアウト"),
        ProviderLogin::Codex => ("HISYOCODE_CODEX", "codex", &["logout"], "Codex のログアウト"),
        ProviderLogin::OpenCode => ("HISYOCODE_OPENCODE", "opencode", &["auth", "logout"], "OpenCode のログアウト"),
        ProviderLogin::Agy => ("HISYOCODE_AGY", "agy", &["logout"], "Antigravity のログアウト"),
        ProviderLogin::Grok => ("HISYOCODE_GROK", "grok", &["logout"], "Grok のログアウト"),
        ProviderLogin::Sakana => ("HISYOCODE_SAKANA", "sakana", &["logout"], "Sakana Code のログアウト"),
        ProviderLogin::Cursor => ("HISYOCODE_CURSOR", "cursor-agent", &["logout"], "Cursor のログアウト"),
        ProviderLogin::Devin => ("HISYOCODE_DEVIN", "devin", &["auth", "logout"], "Devin のログアウト"),
    };
    LoginCmd {
        program: bin(env, program),
        args: args.iter().map(|arg| (*arg).into()).collect(),
        official_name: program,
        label,
    }
}

pub fn logout_interactive(kind: ProviderLogin) -> bool {
    matches!(kind, ProviderLogin::OpenCode)
}

#[derive(Clone, Copy)]
pub enum AccountAction {
    Login,
    Status,
    Logout,
}

pub struct AccountCommand {
    pub launch: LaunchSpec,
    pub remove_env: &'static [&'static str],
}

pub fn account_launch(
    provider: &str,
    place: &Location,
    profile: &ProfilePaths,
    action: AccountAction,
) -> Result<AccountCommand, String> {
    let kind = from_name(provider).filter(|_| account_profiles::supported(provider))
        .ok_or("このプロバイダーではアカウントを選べません")?;
    let cli = login_cmd(kind);
    let args: &[&str] = match (kind, action) {
        (ProviderLogin::Codex, AccountAction::Login) => &["-c", account_profiles::CODEX_FILE_AUTH, "login"],
        (ProviderLogin::Codex, AccountAction::Status) => &["-c", account_profiles::CODEX_FILE_AUTH, "login", "status"],
        (ProviderLogin::Codex, AccountAction::Logout) => &["-c", account_profiles::CODEX_FILE_AUTH, "logout"],
        (ProviderLogin::Claude, AccountAction::Login) => &["auth", "login", "--claudeai"],
        (ProviderLogin::Claude, AccountAction::Status) => &["--setting-sources", "user", "auth", "status", "--json"],
        (ProviderLogin::Claude, AccountAction::Logout) => &["auth", "logout"],
        _ => unreachable!("profile provider"),
    };
    let (program, cwd, env) = match place {
        Location::Native => (cli.program, Some(profile.host.to_string_lossy().into_owned()), Vec::new()),
        Location::Wsl { distro } => {
            let path = match action {
                AccountAction::Status => location::wsl_login_path_cached(distro),
                AccountAction::Login | AccountAction::Logout => location::try_wsl_login_path(distro)
                    .map_err(|err| err.to_string())?,
            };
            (cli.official_name.into(), Some(profile.cli_path().into()), path.map(|path| vec![("PATH".into(), path)]).unwrap_or_default())
        },
    };
    let mut spec = CommandSpec { program, args: args.iter().map(|arg| (*arg).into()).collect(), cwd, env };
    #[cfg(windows)]
    if *place == Location::Native {
        let (program, mut args) = native_cli(&spec.program)
            .ok_or_else(|| format!("{} がありません", cli.official_name))?;
        args.append(&mut spec.args);
        spec.program = program.to_string_lossy().into_owned();
        spec.args = args;
    }
    profile.configure(provider, place, &mut spec);
    let launch = location::build_launch(place, &spec, HostOs::current()).map_err(|err| err.to_string())?;
    Ok(AccountCommand { launch, remove_env: account_profiles::native_env_remove(provider) })
}

pub fn available(cmd: &LoginCmd) -> bool {
    program_path(&cmd.program).is_some()
}

pub fn native_launch(cmd: &LoginCmd, cwd: std::path::PathBuf) -> Result<location::LaunchSpec, String> {
    #[cfg(windows)]
    if let Some((node, mut args)) = native_cli(&cmd.program) {
        args.extend(cmd.args.iter().cloned());
        return Ok(location::LaunchSpec { program: node.to_string_lossy().into_owned(), args, cwd: Some(cwd), env: Vec::new() });
    }
    if !available(cmd) {
        return Err(format!("{} がありません", cmd.official_name));
    }
    Ok(location::LaunchSpec { program: cmd.program.clone(), args: cmd.args.clone(), cwd: Some(cwd), env: Vec::new() })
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
    let names = windows_program_names(program, &windows_pathext(), true);
    #[cfg(not(windows))]
    let names = vec![program.to_string()];
    let path = std::env::var_os("PATH");
    let found = find_program(program, &names, path.as_deref());
    #[cfg(windows)]
    if found.is_none() && program.eq_ignore_ascii_case("cursor-agent") {
        let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("cursor-agent");
        return names.iter().map(|name| dir.join(name)).find(|path| path.is_file());
    }
    found
}

#[cfg(windows)]
fn windows_pathext() -> String {
    std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".into())
}

#[cfg(windows)]
pub(crate) fn windows_stdio_program(program: &str) -> Option<std::path::PathBuf> {
    let names = windows_program_names(program, &windows_pathext(), false);
    let path = std::env::var_os("PATH");
    find_program(program, &names, path.as_deref())
}

#[cfg(any(windows, test))]
fn windows_program_names(program: &str, extensions: &str, include_ps1: bool) -> Vec<String> {
    let allowed = |extension: &str| include_ps1 || !extension.eq_ignore_ascii_case("ps1");
    if let Some(extension) = Path::new(program).extension() {
        return if allowed(&extension.to_string_lossy()) { vec![program.to_owned()] } else { Vec::new() };
    }
    extensions.split(';')
        .chain(include_ps1.then_some(".PS1"))
        .filter(|ext| ext.strip_prefix('.').is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|c| c.is_ascii_alphanumeric()) && allowed(suffix)
        }))
        .map(|ext| format!("{program}{ext}"))
        .chain(std::iter::once(program.to_owned()))
        .collect()
}

fn find_program(
    program: &str, names: &[String], path: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    if Path::new(program).is_absolute() || program.contains('/') || program.contains('\\') {
        return names.iter().map(std::path::PathBuf::from).find(|path| path.is_file());
    }
    std::env::split_paths(path?).flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_stdio_resolves_cmd_and_exe_without_powershell() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["npx.ps1", "npx.cmd", "tool.exe", "ps-only.ps1"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let path = std::env::join_paths([dir.path()]).unwrap();
        let resolve = |program| {
            let names = windows_program_names(program, ".ps1;.exe;.cmd", false);
            find_program(program, &names, Some(&path))
        };
        assert_eq!(resolve("npx"), Some(dir.path().join("npx.cmd")));
        assert_eq!(resolve("tool"), Some(dir.path().join("tool.exe")));
        assert_eq!(resolve("ps-only"), None);
        assert_eq!(resolve("npx.PS1"), None);
        let absolute = dir.path().join("npx");
        assert_eq!(resolve(absolute.to_str().unwrap()), Some(dir.path().join("npx.cmd")));
    }

    #[cfg(unix)]
    #[test]
    fn named_login_commands_use_the_dedicated_cli_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = account_profiles::AccountHome::for_location(dir.path(), &Location::Native).unwrap();
        for (provider, env, expected) in [
            ("codex", "CODEX_HOME", vec!["-c", account_profiles::CODEX_FILE_AUTH, "login"]),
            ("claude", "CLAUDE_CONFIG_DIR", vec!["auth", "login", "--claudeai"]),
        ] {
            let profile = home.create(provider, "work").unwrap();
            let command = account_launch(provider, &Location::Native, &profile, AccountAction::Login).unwrap();
            assert_eq!(command.launch.args, expected);
            assert_eq!(command.launch.cwd.as_deref(), Some(profile.host.as_path()));
            assert!(command.launch.env.contains(&(env.into(), profile.host.to_string_lossy().into_owned())));
            if provider == "claude" {
                assert!(command.remove_env.contains(&"ANTHROPIC_API_KEY"));
            }
        }
    }

    #[test]
    fn every_provider_uses_its_official_login_command() {
        for (name, args) in [
            ("claude", vec!["auth", "login"]),
            ("codex", vec!["login"]),
            ("opencode", vec!["auth", "login"]),
            ("agy", vec!["acp", "--login"]),
            ("grok", vec!["login"]),
            ("sakana", vec!["login"]),
            ("cursor", vec!["login"]),
            ("devin", vec!["auth", "login"]),
        ] {
            let kind = from_name(name).expect("provider");
            assert_eq!(login_cmd(kind).args, args);
        }
        assert_eq!(from_name("Antigravity"), Some(ProviderLogin::Agy));
        assert_eq!(from_name("Sakana Code"), Some(ProviderLogin::Sakana));
    }

    #[test]
    fn every_provider_uses_its_official_logout_command() {
        for (kind, args, label) in [
            (ProviderLogin::Claude, vec!["auth", "logout"], "Claude のログアウト"),
            (ProviderLogin::Codex, vec!["logout"], "Codex のログアウト"),
            (ProviderLogin::OpenCode, vec!["auth", "logout"], "OpenCode のログアウト"),
            (ProviderLogin::Agy, vec!["logout"], "Antigravity のログアウト"),
            (ProviderLogin::Grok, vec!["logout"], "Grok のログアウト"),
            (ProviderLogin::Sakana, vec!["logout"], "Sakana Code のログアウト"),
            (ProviderLogin::Cursor, vec!["logout"], "Cursor のログアウト"),
            (ProviderLogin::Devin, vec!["auth", "logout"], "Devin のログアウト"),
        ] {
            let cmd = logout_cmd(kind);
            assert_eq!(cmd.args, args);
            assert_eq!(cmd.label, label);
        }
    }

    #[test]
    fn only_opencode_logout_is_interactive() {
        for kind in [ProviderLogin::Claude, ProviderLogin::Codex, ProviderLogin::Agy, ProviderLogin::Grok, ProviderLogin::Sakana, ProviderLogin::Cursor, ProviderLogin::Devin] {
            assert!(!logout_interactive(kind));
        }
        assert!(logout_interactive(ProviderLogin::OpenCode));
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
