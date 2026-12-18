//! プロバイダーの状態は公式 CLI の出力だけで判定する。

use crate::account_profiles::ProfilePaths;
use crate::agent::location::{self, HostOs, Location};
use crate::provider_login::{self, AccountAction, AccountCommand, ProviderLogin};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    Authenticated,
    Unauthenticated,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub provider: String,
    pub location: Location,
    pub installed: Option<bool>,
    pub version: Option<String>,
    pub auth: AuthState,
    pub message: String,
}

#[derive(Clone, Copy)]
struct ProviderProbe {
    kind: ProviderLogin,
    name: &'static str,
    binary: &'static str,
    auth_args: Option<&'static [&'static str]>,
}

const PROVIDERS: &[ProviderProbe] = &[
    ProviderProbe {
        kind: ProviderLogin::Codex,
        name: "Codex",
        binary: "codex",
        auth_args: Some(&["login", "status"]),
    },
    ProviderProbe {
        kind: ProviderLogin::Claude,
        name: "Claude",
        binary: "claude",
        auth_args: Some(&["auth", "status"]),
    },
    ProviderProbe {
        kind: ProviderLogin::OpenCode,
        name: "OpenCode",
        binary: "opencode",
        auth_args: Some(&["auth", "list"]),
    },
    ProviderProbe {
        kind: ProviderLogin::Agy,
        name: "Antigravity",
        binary: "agy",
        auth_args: None,
    },
    ProviderProbe {
        kind: ProviderLogin::Grok,
        name: "Grok",
        binary: "grok",
        auth_args: None,
    },
    ProviderProbe {
        kind: ProviderLogin::Sakana,
        name: "Sakana Code",
        binary: "sakana",
        auth_args: Some(&["doctor"]),
    },
    ProviderProbe {
        kind: ProviderLogin::Cursor,
        name: "Cursor",
        binary: "cursor-agent",
        auth_args: Some(&["status", "--format", "json"]),
    },
    ProviderProbe {
        kind: ProviderLogin::Devin,
        name: "Devin",
        binary: "devin",
        auth_args: Some(&["auth", "status"]),
    },
];

pub fn providers() -> impl Iterator<Item = (&'static str, ProviderLogin)> {
    PROVIDERS.iter().map(|item| (item.name, item.kind))
}

pub fn probe_all() -> Vec<ProviderStatus> {
    let locations = location::list_location_choices(HostOs::current());
    locations
        .iter()
        .flat_map(|location| {
            PROVIDERS
                .iter()
                .map(move |provider| probe_provider(provider, location))
        })
        .collect()
}

pub fn probe(kind: ProviderLogin, location: &Location) -> ProviderStatus {
    let provider = PROVIDERS
        .iter()
        .find(|provider| provider.kind == kind)
        .expect("provider is listed");
    probe_provider(provider, location)
}

pub fn logout(kind: ProviderLogin, location: &Location) -> Result<(), String> {
    let started = Instant::now();
    let mut command = provider_login::logout_cmd(kind);
    let result = (|| {
        if matches!(location, Location::Wsl { .. }) {
            command.program = command.official_name.into();
        }
        if matches!(location, Location::Native) && !provider_login::available(&command) {
            return Err(format!("{} がありません", command.official_name));
        }
        match run_in_captured(location, &command.program, &command.args.iter().map(String::as_str).collect::<Vec<_>>(), None) {
            Some(output) if output.success => Ok(()),
            _ => Err("ログアウトできませんでした".into()),
        }
    })();
    crate::dlog::kv("provider.logout", &[
        ("provider", command.official_name),
        ("location", &format!("{location:?}")),
        ("result", if result.is_ok() { "ok" } else { "error" }),
        ("elapsed_ms", &started.elapsed().as_millis().to_string()),
    ]);
    result
}

fn probe_provider(provider: &ProviderProbe, location: &Location) -> ProviderStatus {
    let mut command = provider_login::login_cmd(provider.kind);
    if matches!(location, Location::Wsl { .. }) {
        command.program = provider.binary.into();
    }
    if matches!(location, Location::Native) && !provider_login::available(&command) {
        return ProviderStatus {
            provider: provider.name.into(),
            location: location.clone(),
            installed: Some(false),
            version: None,
            auth: AuthState::Unknown,
            message: "未導入".into(),
        };
    }
    let version = run(location, &command.program, &["--version"]);
    let Some(version_result) = version else {
        return ProviderStatus {
            provider: provider.name.into(),
            location: location.clone(),
            installed: None,
            version: None,
            auth: AuthState::Unknown,
            message: "確認できません".into(),
        };
    };
    if !version_result.success {
        return ProviderStatus {
            provider: provider.name.into(),
            location: location.clone(),
            installed: Some(false),
            version: None,
            auth: AuthState::Unknown,
            message: "未導入".into(),
        };
    }
    let version_text = clean_version(&version_result.output);
    let Some(auth_args) = provider.auth_args else {
        if provider.kind == ProviderLogin::Agy {
            let status = run(location, &command.program, &["models"]);
            let (auth, message) = status.map(|output| parse_agy_models(&output.output, output.success))
                .unwrap_or((AuthState::Unknown, "ログイン状態は不明"));
            return ProviderStatus { provider: provider.name.into(), location: location.clone(), installed: Some(true), version: version_text, auth, message: message.into() };
        }
        return ProviderStatus {
            provider: provider.name.into(),
            location: location.clone(),
            installed: Some(true),
            version: version_text,
            auth: AuthState::Unknown,
            message: "ログイン状態を確認する公式コマンドがありません".into(),
        };
    };
    let status = run(location, &command.program, auth_args);
    let mut auth = status
        .as_ref()
        .map(|result| parse_auth(provider.kind, &result.output, result.success))
        .unwrap_or(AuthState::Unknown);
    if provider.kind == ProviderLogin::Cursor
        && status.as_ref().is_some_and(|result| cursor_needs_models(auth, &result.output))
    {
        auth = run(location, &command.program, &["models"])
            .map(|result| parse_cursor_models(&result.output, result.success))
            .unwrap_or(AuthState::Unknown);
    }
    let message = match auth {
        AuthState::Authenticated => "ログイン中",
        AuthState::Unauthenticated => "未ログイン",
        AuthState::Unknown => "ログイン状態は不明",
    };
    ProviderStatus {
        provider: provider.name.into(),
        location: location.clone(),
        installed: Some(true),
        version: version_text,
        auth,
        message: message.into(),
    }
}

fn cursor_needs_models(auth: AuthState, output: &str) -> bool {
    auth == AuthState::Authenticated
        && output.to_ascii_lowercase().contains("unable to fetch user details")
}

fn parse_cursor_models(output: &str, success: bool) -> AuthState {
    if success {
        AuthState::Authenticated
    } else if output.to_ascii_lowercase().contains("authentication required") {
        AuthState::Unauthenticated
    } else {
        AuthState::Unknown
    }
}

fn parse_agy_models(output: &str, success: bool) -> (AuthState, &'static str) {
    let lower = output.to_ascii_lowercase();
    if !success
        && [
            "not logged in",
            "not authenticated",
            "sign in",
            "login required",
            "unauthorized",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return (AuthState::Unauthenticated, "未ログイン");
    }
    if success
        && output.lines().any(|line| {
            let mut fields = line.split_whitespace();
            fields.next().is_some_and(|id| id.contains('-')) && fields.next().is_some()
        })
    {
        return (AuthState::Authenticated, "ログイン中");
    }
    (AuthState::Unknown, "ログイン状態は不明")
}

fn claude_account_auth(success: bool, stdout: &str) -> AuthState {
    match serde_json::from_str::<serde_json::Value>(stdout) {
        Ok(value) if success && value["loggedIn"] == true => {
            if value["authMethod"] == "claude.ai" && value["apiProvider"] == "firstParty" {
                AuthState::Authenticated
            } else {
                AuthState::Unauthenticated
            }
        }
        Ok(value) if value["loggedIn"] == false => AuthState::Unauthenticated,
        _ => AuthState::Unknown,
    }
}

// Only Claude launch uses cached authentication. Explicit account checks refresh it.
const CLAUDE_AUTH_TTL: Duration = Duration::from_secs(5 * 60);
type ClaudeAccountKey = (Option<String>, PathBuf);
enum ClaudeAuth {
    Checking(u64),
    Authenticated(Instant),
}
static CLAUDE_AUTH: LazyLock<Mutex<HashMap<ClaudeAccountKey, ClaudeAuth>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_ACCOUNT_CHECK: AtomicU64 = AtomicU64::new(0);

fn claude_account_key(place: &Location, host: &Path) -> ClaudeAccountKey {
    let distro = match place {
        Location::Native => None,
        Location::Wsl { distro } => Some(distro.clone()),
    };
    (distro, host.to_owned())
}

pub(crate) fn invalidate_account_status(provider: &str, place: &Location, host: &Path) {
    if provider == "claude" {
        CLAUDE_AUTH.lock().unwrap_or_else(|err| err.into_inner())
            .remove(&claude_account_key(place, host));
    }
}

pub(crate) fn invalidate_account_path(provider: &str, host: &Path) {
    if provider == "claude" {
        CLAUDE_AUTH.lock().unwrap_or_else(|err| err.into_inner())
            .retain(|(_, path), _| path != host);
    }
}

pub(crate) fn cached_account_status(provider: &str, place: &Location, profile: &ProfilePaths) -> AuthState {
    if provider == "claude" && CLAUDE_AUTH.lock().unwrap_or_else(|err| err.into_inner())
        .get(&claude_account_key(place, &profile.host))
        .is_some_and(|entry| matches!(entry, ClaudeAuth::Authenticated(at) if at.elapsed() < CLAUDE_AUTH_TTL))
    {
        return AuthState::Authenticated;
    }
    account_status(provider, place, profile)
}

pub fn account_status(provider: &str, place: &Location, profile: &ProfilePaths) -> AuthState {
    let check = (provider == "claude").then(|| {
        let key = claude_account_key(place, &profile.host);
        let id = NEXT_ACCOUNT_CHECK.fetch_add(1, Ordering::Relaxed);
        CLAUDE_AUTH.lock().unwrap_or_else(|err| err.into_inner())
            .insert(key.clone(), ClaudeAuth::Checking(id));
        (key, id)
    });
    let started = Instant::now();
    let auth = provider_login::account_launch(provider, place, profile, AccountAction::Status)
        .ok().and_then(run_account)
        .map_or(AuthState::Unknown, |result| match provider {
            "claude" => claude_account_auth(result.success, &result.stdout),
            "codex" => {
                let raw = format!("{}{}", result.stdout, result.stderr);
                match parse_auth(ProviderLogin::Codex, &raw, result.success) {
                    AuthState::Authenticated if result.success && raw.to_ascii_lowercase().contains("chatgpt") => AuthState::Authenticated,
                    AuthState::Authenticated => AuthState::Unauthenticated,
                    auth => auth,
                }
            }
            _ => AuthState::Unknown,
        });
    if let Some((key, id)) = check {
        let mut cache = CLAUDE_AUTH.lock().unwrap_or_else(|err| err.into_inner());
        // Logout, auth failure, or a newer probe may have superseded this probe.
        if matches!(cache.get(&key), Some(ClaudeAuth::Checking(current)) if *current == id) {
            if auth == AuthState::Authenticated {
                cache.retain(|_, entry| {
                    !matches!(entry, ClaudeAuth::Authenticated(at) if at.elapsed() >= CLAUDE_AUTH_TTL)
                });
                cache.insert(key, ClaudeAuth::Authenticated(Instant::now()));
            } else {
                cache.remove(&key);
            }
        }
    }
    crate::dlog::kv("provider.account.status", &[
        ("provider", provider),
        ("location", &format!("{place:?}")),
        ("auth", &format!("{auth:?}")),
        ("elapsed_ms", &started.elapsed().as_millis().to_string()),
    ]);
    auth
}

pub fn account_logout(provider: &str, place: &Location, profile: &ProfilePaths) -> Result<(), String> {
    let started = Instant::now();
    let result = provider_login::account_launch(provider, place, profile, AccountAction::Logout)
        .and_then(|cmd| match run_account(cmd) {
            Some(result) if result.success => Ok(()),
            _ => Err("ログアウトできませんでした".into()),
        });
    invalidate_account_status(provider, place, &profile.host);
    crate::dlog::kv("provider.account.logout", &[
        ("provider", provider),
        ("location", &format!("{place:?}")),
        ("result", if result.is_ok() { "ok" } else { "error" }),
        ("elapsed_ms", &started.elapsed().as_millis().to_string()),
    ]);
    result
}

fn run_account(cmd: AccountCommand) -> Option<CapturedOutput> {
    let mut command = crate::sys::cmd(&cmd.launch.program);
    for key in cmd.remove_env {
        command.env_remove(key);
    }
    location::apply_to_command(&cmd.launch, &mut command);
    capture(command)
}

pub(crate) struct CommandOutput {
    pub success: bool,
    pub output: String,
}

pub(crate) fn run(location: &Location, program: &str, args: &[&str]) -> Option<CommandOutput> {
    run_in(location, program, args, None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliMcpServer {
    pub name: String,
    pub transport: Option<String>,
    pub target: Option<String>,
    pub source: Option<String>,
    pub connection: Option<crate::agent::McpConnection>,
    pub status: Option<String>,
    pub error: Option<String>,
}

pub fn mcp_list(location: &Location, provider: &str, cwd: Option<&std::path::Path>) -> Result<Vec<CliMcpServer>, String> {
    let program = match provider {
        "opencode" | "devin" | "agy" | "grok" => provider,
        "antigravity" => "agy",
        "cursor" => "cursor-agent",
        _ => return Err("このセッションの MCP は読めません".into()),
    };
    let error = || format!("{program} の MCP 一覧を読み込めませんでした");
    let _timer = crate::dlog::slow("provider.mcp.list");
    let result = (|| {
        if program == "grok" {
            let help = run_in(location, program, &["--help"], cwd)
                .filter(|output| output.success).ok_or_else(error)?;
            if !help.output.lines().any(|line| line.split_whitespace().next() == Some("mcp")) {
                return Err("このセッションの MCP は読めません".into());
            }
        }
        run_in_captured(location, program, &["mcp", "list"], cwd)
            .filter(|output| output.success).map(|output| parse_mcp_list(&output.stdout)).ok_or_else(error)
    })();
    crate::dlog::kv("provider.mcp.list", &[
        ("provider", provider),
        ("result", if result.is_ok() { "ok" } else { "error" }),
    ]);
    result
}

fn run_in(
    location: &Location, program: &str, args: &[&str], cwd: Option<&std::path::Path>,
) -> Option<CommandOutput> {
    let captured = run_in_captured(location, program, args, cwd)?;
    Some(CommandOutput {
        success: captured.success,
        output: captured.stdout + &captured.stderr,
    })
}

fn run_in_captured(
    location: &Location, program: &str, args: &[&str], cwd: Option<&std::path::Path>,
) -> Option<CapturedOutput> {
    let command = match location {
        Location::Native => {
            #[cfg(windows)]
            let resolved = provider_login::native_cli(program)?;
            #[cfg(windows)]
            let mut cmd = {
                let mut cmd = crate::sys::cmd(&resolved.0);
                cmd.args(resolved.1);
                cmd
            };
            #[cfg(not(windows))]
            let mut cmd = crate::sys::cmd(program);
            cmd.args(args);
            if let Some(cwd) = cwd { cmd.current_dir(cwd); }
            cmd
        }
        Location::Wsl { distro } => {
            let mut cmd = crate::sys::cmd("wsl.exe");
            if let Some(cwd) = cwd {
                let launch = location::build_launch(location, &location::CommandSpec {
                    program: program.into(),
                    args: args.iter().map(|arg| (*arg).into()).collect(),
                    cwd: Some(cwd.to_string_lossy().into_owned()),
                    env: Vec::new(),
                }, location::HostOs::current()).ok()?;
                location::apply_to_command(&launch, &mut cmd);
            } else if let Some(path) = location::wsl_login_path(distro) {
                let path_env = format!("PATH={path}");
                cmd.args(["-d", distro, "--exec", "env", path_env.as_str(), program]);
                cmd.args(args);
            } else {
                cmd.args([
                    "-d",
                    distro,
                    "--exec",
                    "bash",
                    "-lc",
                    "exec \"$@\"",
                    "hisyocode",
                    program,
                ]);
                cmd.args(args);
            }
            cmd
        }
    };
    capture(command)
}

pub fn parse_mcp_list(raw: &str) -> Vec<CliMcpServer> {
    use crate::agent::McpConnection;

    let cleaned = strip_ansi(raw).replace('\r', "");
    let lines: Vec<String> = cleaned.lines().map(str::trim).filter(|line| {
        !line.is_empty()
            && !line.chars().all(|ch| matches!(ch, '-' | '=' | '─' | '━'))
            && !line.to_ascii_lowercase().starts_with("wsl:")
    }).map(str::to_owned).collect();
    if lines.is_empty() || lines.iter().all(|line| is_empty_mcp_message(line)) {
        return Vec::new();
    }

    let header = split_columns(&lines[0]);
    if header.len() >= 2 && header[0].eq_ignore_ascii_case("NAME") {
        let columns: Vec<_> = header.iter().map(|column| column.to_ascii_lowercase()).collect();
        let mut servers = Vec::new();
        for line in &lines[1..] {
            let fields = split_table_row(line, columns.len());
            if fields.is_empty() || fields[0].is_empty() { continue; }
            let mut server = cli_server(fields[0].to_owned());
            for (column, value) in columns[1..].iter().zip(&fields[1..]) {
                match column.as_str() {
                    "type" | "transport" => server.transport = nonempty(value),
                    "status" | "state" => set_cli_status(&mut server, value),
                    "command/url" | "command" | "url" | "target" | "endpoint" => server.target = nonempty(value),
                    "source" | "scope" => server.source = nonempty(value),
                    _ => {}
                }
            }
            servers.push(server);
        }
        if !servers.is_empty() { return servers; }
    }

    let mut servers: Vec<CliMcpServer> = Vec::new();
    let mut in_bullet_block = false;
    for line in &lines {
        if is_empty_mcp_message(line) || line.to_ascii_lowercase().starts_with("total:") { continue; }
        let symbol = line.chars().next().unwrap_or_default();
        if symbol == '•' {
            let rest = line[symbol.len_utf8()..].trim_start();
            let (name, status) = split_bullet_status(rest);
            if name.is_empty() { in_bullet_block = false; continue; }
            let mut server = cli_server(name.to_owned());
            if !status.is_empty() { set_cli_status(&mut server, status); }
            servers.push(server);
            in_bullet_block = true;
            continue;
        }
        if matches!(symbol, '✓' | '✔' | '✗' | '✖' | '×' | '⚠' | '○' | '●' | '◐' | '◌') {
            let rest = line[symbol.len_utf8()..].trim_start();
            let (name, status) = split_status_row(rest);
            if name.is_empty() { continue; }
            let mut server = cli_server(name.to_owned());
            set_cli_status(&mut server, status);
            if server.connection.is_none() || status.trim().is_empty() {
                server.connection = match symbol {
                    '✓' | '✔' => Some(McpConnection::Connected),
                    '✗' | '✖' | '×' => Some(McpConnection::Failed),
                    '⚠' => Some(McpConnection::NeedsAuth),
                    _ => server.connection,
                };
            }
            servers.push(server);
            in_bullet_block = false;
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim();
            let meta_key = key.trim().to_ascii_lowercase();
            if in_bullet_block {
              if let Some(server) = servers.last_mut() {
                match key.trim().to_ascii_lowercase().as_str() {
                    "source" | "scope" => { server.source = nonempty(value); continue; }
                    "type" | "transport" => { server.transport = nonempty(value); continue; }
                    "command" | "url" | "endpoint" | "target" => { server.target = nonempty(value); continue; }
                    "status" => { set_cli_status(server, value); continue; }
                    _ => {}
                }
              }
            }
            let name = key.trim();
            let key_is_meta = matches!(meta_key.as_str(), "source" | "scope" | "type" | "transport" | "command" | "url" | "endpoint" | "target" | "status");
            let (connection, _, _) = parse_cli_mcp_status(value);
            let status_like = connection.is_some() || matches!(value.to_ascii_lowercase().as_str(), "enabled" | "active" | "on");
            if !in_bullet_block && !value.is_empty()
                && !matches!(meta_key.as_str(), "wsl" | "error" | "warning" | "total")
                && !value.starts_with("//")
                && !(servers.is_empty() && key_is_meta && !status_like)
                && (!name.is_empty() && (!name.chars().any(char::is_whitespace) || status_like))
            {
                let mut server = cli_server(name.to_owned());
                set_cli_status(&mut server, value);
                servers.push(server);
                in_bullet_block = false;
                continue;
            }
            if !in_bullet_block && value.is_empty() { in_bullet_block = false; }
        }
    }
    if !servers.is_empty() { return servers; }
    lines.into_iter()
        .filter(|line| !is_empty_mcp_message(line) && !line.chars().any(char::is_whitespace))
        .map(cli_server)
        .collect()
}

fn split_bullet_status(raw: &str) -> (&str, &str) {
    if let Some(open) = raw.find(" (") {
        if raw.ends_with(')') { return (raw[..open].trim(), raw[open + 2..raw.len() - 1].trim()); }
    }
    for (index, ch) in raw.char_indices() {
        if ch == ' ' {
            let rest = raw[index..].trim_start();
            if raw[index..].len() - rest.len() >= 2 { return (raw[..index].trim(), rest); }
        }
    }
    (raw.trim(), "")
}

fn cli_server(name: String) -> CliMcpServer {
    CliMcpServer { name, transport: None, target: None, source: None, connection: None, status: None, error: None }
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn set_cli_status(server: &mut CliMcpServer, raw: &str) {
    let (connection, status, error) = parse_cli_mcp_status(raw);
    server.connection = connection;
    server.status = status;
    server.error = error;
}

fn is_empty_mcp_message(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    lower.starts_with("no mcp servers") || lower.starts_with("0 mcp servers")
}

fn split_columns(line: &str) -> Vec<&str> {
    split_table_row(line, usize::MAX)
}

fn split_table_row(line: &str, count: usize) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut start = 0;
    let mut chars = line.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch != ' ' && ch != '\t' { continue; }
        let gap_start = index;
        let mut gap_end = index + ch.len_utf8();
        let mut has_tab = ch == '\t';
        while let Some(&(next_index, next)) = chars.peek() {
            if next != ' ' && next != '\t' { break; }
            chars.next();
            gap_end = next_index + next.len_utf8();
            has_tab |= next == '\t';
        }
        if (has_tab || gap_end - gap_start >= 2) && fields.len() + 1 < count {
            let value = line[start..gap_start].trim();
            if !value.is_empty() { fields.push(value); }
            start = gap_end;
        }
    }
    let last = line[start..].trim();
    if !last.is_empty() { fields.push(last); }
    if fields.len() < count {
        let tokens: Vec<_> = line.split_whitespace().collect();
        if tokens.len() >= count {
            let mut token_count = 0;
            let mut token_start = None;
            let mut end = None;
            for (index, ch) in line.char_indices() {
                if ch.is_whitespace() {
                    if token_start.take().is_some() {
                        token_count += 1;
                        if token_count == count - 1 {
                            end = Some(index);
                            break;
                        }
                    }
                } else if token_start.is_none() {
                    token_start = Some(index);
                }
            }
            if let Some(end) = end {
                let mut result_fields: Vec<_> = line[..end].split_whitespace().collect();
                result_fields.push(line[end..].trim());
                return result_fields;
            }
        }
    }
    fields
}

fn split_status_row(raw: &str) -> (&str, &str) {
    for (index, ch) in raw.char_indices() {
        if ch == '\t' { return (raw[..index].trim(), raw[index..].trim()); }
        if ch == ' ' {
            let rest = raw[index..].trim_start();
            let gap = raw[index..].len() - rest.len();
            if gap >= 2 { return (raw[..index].trim(), rest); }
        }
    }
    raw.split_once(char::is_whitespace).map_or((raw.trim(), ""), |(name, status)| (name.trim(), status.trim()))
}

fn parse_cli_mcp_status(raw: &str) -> (Option<crate::agent::McpConnection>, Option<String>, Option<String>) {
    use crate::agent::McpConnection;
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "enabled" | "active" | "on" => (None, None, None),
        "connected" | "ready" | "running" | "ok" => (Some(McpConnection::Connected), None, None),
        "connecting" | "pending" | "starting" | "loading" => (Some(McpConnection::Pending), None, None),
        "disabled" | "off" | "inactive" => (Some(McpConnection::Disabled), None, None),
        "needs authentication" | "needs auth" | "needs_auth" | "auth required" | "unauthorized"
        | "requires_authentication" | "requires authentication" | "requires auth" => (Some(McpConnection::NeedsAuth), None, None),
        "failed" | "error" | "disconnected" => (Some(McpConnection::Failed), None, None),
        _ if lower.contains("disabled") => (Some(McpConnection::Disabled), Some(trimmed.into()), None),
        _ if lower.contains("blocked") => (Some(McpConnection::Disabled), Some("ブロック".into()), nonempty(trimmed)),
        _ if lower.contains("needs approval") => (Some(McpConnection::NeedsAuth), Some("承認が必要".into()), nonempty(trimmed)),
        _ if lower.starts_with("failed:") || lower.starts_with("error:") => {
            (Some(McpConnection::Failed), None, nonempty(trimmed.split_once(':').map_or("", |(_, detail)| detail)))
        }
        _ if trimmed.is_empty() => (None, None, None),
        _ => (None, Some(trimmed.into()), None),
    }
}

fn strip_ansi(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' { output.push(ch); continue; }
        match chars.next() {
            Some('[') => { for next in chars.by_ref() { if ('@'..='~').contains(&next) { break; } } }
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\x07' { break; }
                    if next == '\x1b' && chars.peek() == Some(&'\\') { chars.next(); break; }
                }
            }
            Some(_) | None => {}
        }
    }
    output
}

struct CapturedOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

fn capture(mut command: std::process::Command) -> Option<CapturedOutput> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out = thread::spawn(move || read_pipe(stdout));
    let err = thread::spawn(move || read_pipe(stderr));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < TIMEOUT => thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    }?;
    Some(CapturedOutput {
        success: status.success(),
        stdout: out.join().ok()?,
        stderr: err.join().ok()?,
    })
}

fn read_pipe(pipe: Option<impl std::io::Read>) -> String {
    let mut text = String::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_string(&mut text);
    }
    text
}

fn clean_version(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(line.chars().take(100).collect())
}

pub fn parse_auth(kind: ProviderLogin, raw: &str, success: bool) -> AuthState {
    if kind == ProviderLogin::Sakana {
        return raw.lines().find_map(|line| {
            let key_status = line.trim_start().strip_prefix("api key")?.trim_start();
            if key_status.starts_with("found (") {
                Some(AuthState::Authenticated)
            } else if key_status.starts_with("MISSING") {
                Some(AuthState::Unauthenticated)
            } else {
                None
            }
        }).unwrap_or(AuthState::Unknown);
    }
    if kind == ProviderLogin::OpenCode && success {
        let cleaned = strip_ansi(raw).to_ascii_lowercase();
        if cleaned.trim().is_empty() || cleaned.contains("no credentials")
            || cleaned.lines().any(|line| {
                let words = line.split_whitespace().collect::<Vec<_>>();
                words.windows(2).any(|pair| pair == ["0", "credentials"])
            })
        {
            return AuthState::Unauthenticated;
        }
    }
    let text = raw.to_ascii_lowercase();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
        for key in ["loggedIn", "isLoggedIn", "authenticated", "is_logged_in", "logged_in"] {
            if let Some(logged_in) = value.get(key).and_then(serde_json::Value::as_bool) {
                return if logged_in {
                    AuthState::Authenticated
                } else {
                    AuthState::Unauthenticated
                };
            }
        }
    }
    let condensed: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if [
        "\"authenticated\":false",
        "\"isloggedin\":false",
        "\"is_logged_in\":false",
        "\"loggedin\":false",
        "\"logged_in\":false",
    ]
    .iter()
    .any(|needle| condensed.contains(needle))
        || text.contains("not logged in")
        || text.contains("unauthenticated")
        || text.contains("not authenticated")
        || text.contains("signed out")
        || text.contains("no credentials")
        || text.contains("no credentials stored")
        || text.contains("not logged")
    {
        return AuthState::Unauthenticated;
    }
    if [
        "\"authenticated\":true",
        "\"isloggedin\":true",
        "\"is_logged_in\":true",
        "\"loggedin\":true",
        "\"logged_in\":true",
    ]
    .iter()
    .any(|needle| condensed.contains(needle))
        || text.contains("authenticated")
        || text.contains("logged in")
        || text.contains("signed in")
    {
        return AuthState::Authenticated;
    }
    if kind == ProviderLogin::OpenCode && success {
        if text.trim().is_empty() || text.contains("no credentials") {
            return AuthState::Unauthenticated;
        }
        if text.lines().any(|line| !line.trim().is_empty()) {
            return AuthState::Authenticated;
        }
    }
    AuthState::Unknown
}

#[cfg(test)]
mod tests {
    #[test]
    fn claude_account_auth_requires_the_selected_first_party_auth_method() {
        use super::{AuthState, claude_account_auth};
        let status = |method, provider, logged_in| {
            serde_json::json!({"authMethod": method, "apiProvider": provider, "loggedIn": logged_in}).to_string()
        };
        let browser = status("claude.ai", "firstParty", true);
        assert_eq!(claude_account_auth(true, &browser), AuthState::Authenticated);
        assert_eq!(claude_account_auth(true, &status("oauth_token", "firstParty", true)), AuthState::Unauthenticated);
        assert_eq!(claude_account_auth(true, &status("claude.ai", "gateway", true)), AuthState::Unauthenticated);
        assert_eq!(claude_account_auth(true, &status("claude.ai", "firstParty", false)), AuthState::Unauthenticated);
        assert_eq!(claude_account_auth(false, &browser), AuthState::Unknown);
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn logout_executes_the_cli_and_reports_failures() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "HISYOCODE_LOGOUT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let dir = std::env::temp_dir().join(format!("hisyocode-logout-test-{}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            let cli = dir.join("claude");
            std::fs::write(&cli, "#!/bin/sh\n[ \"$*\" = 'auth logout' ] || exit 9\nexit 0\n").unwrap();
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
            let output = crate::sys::cmd(std::env::current_exe().unwrap())
                .args(["--exact", concat!(module_path!(), "::logout_executes_the_cli_and_reports_failures").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::"))])
                .env(CHILD, "1")
                .env("HISYOCODE_CLAUDE", &cli)
                .env("PATH", &dir)
                .output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
            return;
        }
        assert_eq!(logout(ProviderLogin::Claude, &Location::Native), Ok(()));
        let cli = PathBuf::from(std::env::var_os("HISYOCODE_CLAUDE").unwrap());
        std::fs::write(&cli, "#!/bin/sh\n[ \"$*\" = 'auth logout' ] || exit 9\nexit 4\n").unwrap();
        assert_eq!(logout(ProviderLogin::Claude, &Location::Native), Err("ログアウトできませんでした".into()));
        std::env::set_var("HISYOCODE_CLAUDE", "/missing/hisyocode-logout-cli");
        assert_eq!(logout(ProviderLogin::Claude, &Location::Native), Err("claude がありません".into()));
    }

    #[test]
    fn claude_launch_uses_a_fresh_authenticated_profile() {
        let directory = tempfile::tempdir().unwrap();
        let home = crate::account_profiles::AccountHome::for_location(directory.path(), &Location::Native).unwrap();
        let profile = home.create("claude", "work").unwrap();
        let key = claude_account_key(&Location::Native, &profile.host);
        CLAUDE_AUTH.lock().unwrap_or_else(|err| err.into_inner())
            .insert(key.clone(), ClaudeAuth::Authenticated(Instant::now()));

        // The profile cannot be probed after its working directory disappears.
        std::fs::remove_dir(&profile.host).unwrap();
        assert_eq!(cached_account_status("claude", &Location::Native, &profile), AuthState::Authenticated);
        assert_eq!(account_status("claude", &Location::Native, &profile), AuthState::Unknown);
        assert!(!CLAUDE_AUTH.lock().unwrap_or_else(|err| err.into_inner()).contains_key(&key));
    }

    #[test]
    fn creating_and_deleting_claude_profiles_clears_auth_for_all_locations() {
        let directory = tempfile::tempdir().unwrap();
        let home = crate::account_profiles::AccountHome::for_location(directory.path(), &Location::Native).unwrap();
        let profile = home.create("claude", "work").unwrap();
        let seed_cache = || {
            let mut cache = CLAUDE_AUTH.lock().unwrap_or_else(|err| err.into_inner());
            cache.insert((None, profile.host.clone()), ClaudeAuth::Authenticated(Instant::now()));
            cache.insert((Some("test".into()), profile.host.clone()), ClaudeAuth::Checking(0));
        };
        let assert_cleared = || {
            let cache = CLAUDE_AUTH.lock().unwrap_or_else(|err| err.into_inner());
            assert!(cache.keys().all(|(_, path)| path != &profile.host));
        };

        seed_cache();
        home.delete("claude", "work").unwrap();
        assert_cleared();
        seed_cache();
        assert_eq!(home.create("claude", "work").unwrap().host, profile.host);
        assert_cleared();
    }

    #[test]
    fn cursor_models_resolves_incomplete_status() {
        let incomplete = r#"{ "isAuthenticated": true, "message": "Logged in (unable to fetch user details)" }"#;
        let normal = r#"{ "isAuthenticated": true, "message": "Logged in" }"#;
        assert!(cursor_needs_models(parse_auth(ProviderLogin::Cursor, incomplete, true), incomplete));
        assert!(!cursor_needs_models(parse_auth(ProviderLogin::Cursor, normal, true), normal));
        assert!(!cursor_needs_models(AuthState::Unauthenticated, incomplete));
        assert_eq!(parse_cursor_models("Error: Authentication required.", false), AuthState::Unauthenticated);
        assert_eq!(parse_cursor_models("models", true), AuthState::Authenticated);
        assert_eq!(parse_cursor_models("network unavailable", false), AuthState::Unknown);
    }

    #[test]
    fn antigravity_models_output_identifies_auth_state() {
        assert_eq!(parse_agy_models("Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\n", true), (AuthState::Authenticated, "ログイン中"));
        assert_eq!(parse_agy_models("Error: login required\n", false), (AuthState::Unauthenticated, "未ログイン"));
        assert_eq!(parse_agy_models("Fetching available models...\n", true), (AuthState::Unknown, "ログイン状態は不明"));
    }

    #[test]
    fn parses_official_cli_status_samples_without_exposing_account_details() {
        assert_eq!(parse_auth(ProviderLogin::Sakana, "  api key    found (login)\n  engine     BROKEN", false), AuthState::Authenticated);
        assert_eq!(parse_auth(ProviderLogin::Sakana, "  api key    MISSING — run `sakana login`", false), AuthState::Unauthenticated);
        assert_eq!(parse_auth(ProviderLogin::Sakana, "doctor failed before checking the key", false), AuthState::Unknown);
        assert_eq!(
            parse_auth(
                ProviderLogin::Claude,
                r#"{ "loggedIn": true, "email": "sample@example.test" }"#,
                true
            ),
            AuthState::Authenticated
        );
        assert_eq!(
            parse_auth(ProviderLogin::Codex, "Logged in", true),
            AuthState::Authenticated
        );
        assert_eq!(
            parse_auth(ProviderLogin::Cursor, r#"{ "isLoggedIn": false }"#, true),
            AuthState::Unauthenticated
        );
        assert_eq!(
            parse_auth(ProviderLogin::Devin, "Not authenticated", false),
            AuthState::Unauthenticated
        );
        assert_eq!(
            parse_auth(ProviderLogin::Claude, "unexpected output", true),
            AuthState::Unknown
        );
    }

    #[test]
    fn parses_opencode_auth_list_credentials() {
        let empty = "┌  Credentials ~/.local/share/opencode/auth.json\n│\n└  0 credentials";
        let ansi_empty = "\x1b[32m┌  Credentials ~/.local/share/opencode/auth.json\x1b[0m\n│\n└  0 credentials";
        let authenticated = "┌  Credentials ~/.local/share/opencode/auth.json\n│\n●  OpenAI api\n│\n└  1 credential";
        assert_eq!(parse_auth(ProviderLogin::OpenCode, empty, true), AuthState::Unauthenticated);
        assert_eq!(parse_auth(ProviderLogin::OpenCode, ansi_empty, true), AuthState::Unauthenticated);
        assert_eq!(parse_auth(ProviderLogin::OpenCode, authenticated, true), AuthState::Authenticated);
    }

    #[test]
    fn parses_cli_mcp_tables_and_status_rows() {
        use super::parse_mcp_list;
        use crate::agent::McpConnection;

        let agy = parse_mcp_list("NAME       TYPE   STATUS    COMMAND/URL\ncontext7   stdio  enabled   npx -y @upstash/context7-mcp\nhisyocode  http   disabled  http://127.0.0.1:17475/mcp\nnotion     stdio  enabled   npx -y mcp-remote https://mcp.notion.com/mcp\n");
        assert_eq!(agy.len(), 3);
        assert_eq!(agy[0].name, "context7");
        assert_eq!(agy[0].transport.as_deref(), Some("stdio"));
        assert_eq!(agy[0].target.as_deref(), Some("npx -y @upstash/context7-mcp"));
        assert_eq!(agy[0].connection, None);
        assert_eq!(agy[1].connection, Some(McpConnection::Disabled));
        assert_eq!(agy[2].target.as_deref(), Some("npx -y mcp-remote https://mcp.notion.com/mcp"));

        let opencode = parse_mcp_list("✓ context7           connected\n✗ FigmaDeveloperMCP  failed: Connection closed: MCP server process exited with code 1: API key required\n⚠ hisyocode          needs authentication\n○ disabled-server    disabled\n");
        assert_eq!(opencode.len(), 4);
        assert_eq!(opencode[0].connection, Some(McpConnection::Connected));
        assert_eq!(opencode[1].connection, Some(McpConnection::Failed));
        assert_eq!(opencode[1].error.as_deref(), Some("Connection closed: MCP server process exited with code 1: API key required"));
        assert_eq!(opencode[2].connection, Some(McpConnection::NeedsAuth));
        assert_eq!(opencode[3].connection, Some(McpConnection::Disabled));

        let cursor = parse_mcp_list("file-system: ready\nsource: ready\nmy server: ready\nmy-custom-db: not loaded (needs approval)\n");
        assert_eq!(cursor.len(), 4);
        assert_eq!(cursor[0].connection, Some(McpConnection::Connected));
        assert_eq!(cursor[1].name, "source");
        assert_eq!(cursor[1].connection, Some(McpConnection::Connected));
        assert_eq!(cursor[2].name, "my server");
        assert_eq!(cursor[2].connection, Some(McpConnection::Connected));
        assert_eq!(cursor[3].status.as_deref(), Some("承認が必要"));
        assert_eq!(cursor[3].error.as_deref(), Some("not loaded (needs approval)"));

        let devin = parse_mcp_list("Configured MCP servers\n\n  • FigmaDeveloperMCP\n    Command: <redacted>\n    Source: ~/dotfiles/.config/opencode/opencode.json\n\n  • FigmaMCP\n    URL: <redacted>\n    Source: ~/dotfiles/.config/opencode/opencode.json\n\n  • context7\n    Command: npx -y @upstash/context7-mcp\n    Source: ~/dotfiles/.config/devin/mcp_config.json\n\n  • hisyocode\n    URL: http://127.0.0.1:17475/mcp\n    Source: ~/dotfiles/.config/devin/mcp_config.json\n\n  • notion\n    Command: npx -y mcp-remote https://mcp.notion.com/mcp\n    Source: ~/dotfiles/.config/devin/mcp_config.json\n\n  • paused (disabled by user)\n");
        assert_eq!(devin.len(), 6);
        assert_eq!(devin.iter().map(|server| server.name.as_str()).collect::<Vec<_>>(), ["FigmaDeveloperMCP", "FigmaMCP", "context7", "hisyocode", "notion", "paused"]);
        assert_eq!(devin[0].target.as_deref(), Some("<redacted>"));
        assert_eq!(devin[0].source.as_deref(), Some("~/dotfiles/.config/opencode/opencode.json"));
        assert_eq!(devin[1].target.as_deref(), Some("<redacted>"));
        assert_eq!(devin[2].target.as_deref(), Some("npx -y @upstash/context7-mcp"));
        assert_eq!(devin[3].target.as_deref(), Some("http://127.0.0.1:17475/mcp"));
        assert_eq!(devin[3].source.as_deref(), Some("~/dotfiles/.config/devin/mcp_config.json"));
        assert_eq!(devin[4].target.as_deref(), Some("npx -y mcp-remote https://mcp.notion.com/mcp"));
        assert_eq!(devin[5].connection, Some(McpConnection::Disabled));
        assert!(devin.iter().all(|server| server.name != "Command"));
    }

    #[test]
    fn table_row_fallback_preserves_the_final_spaced_column() {
        assert_eq!(
            super::split_table_row("foo   bar baz qux quux", 4),
            vec!["foo", "bar", "baz", "qux quux"],
        );
    }

    #[test]
    fn strips_terminal_noise_and_recognizes_empty_cli_mcp_output() {
        use super::parse_mcp_list;
        assert_eq!(parse_mcp_list("\x1b[31mNAME       TYPE   STATUS   COMMAND/URL\x1b[0m\r\nwsl: Processing /etc/fstab with mount -a failed.\r\ncontext7   stdio  enabled  npx -y @upstash/context7-mcp\x1b]0;title\x07\r\n").len(), 1);
        assert!(parse_mcp_list("No MCP servers configured.\n").is_empty());
        assert!(parse_mcp_list("No MCP servers configured\n").is_empty());
        assert!(parse_mcp_list("No MCP servers\n").is_empty());
        assert!(parse_mcp_list("0 MCP servers\n").is_empty());
        assert!(parse_mcp_list("No MCP servers configured (expected in .cursor/mcp.json or ~/.cursor/mcp.json)\n").is_empty());
        assert!(parse_mcp_list("No MCP servers configured. Use 'devin mcp add' to add servers.\n").is_empty());
    }

    #[test]
    fn parses_cursor_auth_and_opencode_unknown_symbol_status() {
        use super::parse_mcp_list;
        use crate::agent::McpConnection;

        let cursor = parse_mcp_list("oauth-server: requires_authentication\n");
        assert_eq!(cursor.len(), 1);
        assert_eq!(cursor[0].connection, Some(McpConnection::NeedsAuth));

        let opencode = parse_mcp_list("○ custom-server  needs_client_registration\n○ disabled-server  disabled\n");
        assert_eq!(opencode.len(), 2);
        assert_eq!(opencode[0].connection, None);
        assert_eq!(opencode[0].status.as_deref(), Some("needs_client_registration"));
        assert_eq!(opencode[1].connection, Some(McpConnection::Disabled));
    }
}
