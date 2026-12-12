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
    let auth = status
        .as_ref()
        .map(|result| parse_auth(provider.kind, &result.output, result.success))
        .unwrap_or(AuthState::Unknown);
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

pub fn mcp_list(location: &Location, provider: &str, cwd: Option<&std::path::Path>) -> Result<String, String> {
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
        run_in(location, program, &["mcp", "list"], cwd)
            .filter(|output| output.success).map(|output| output.output).ok_or_else(error)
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
    let captured = capture(command)?;
    Some(CommandOutput {
        success: captured.success,
        output: captured.stdout + &captured.stderr,
    })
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
    fn antigravity_models_output_identifies_auth_state() {
        assert_eq!(parse_agy_models("Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\n", true), (AuthState::Authenticated, "ログイン中"));
        assert_eq!(parse_agy_models("Error: login required\n", false), (AuthState::Unauthenticated, "未ログイン"));
        assert_eq!(parse_agy_models("Fetching available models...\n", true), (AuthState::Unknown, "ログイン状態は不明"));
    }

    #[test]
    fn parses_official_cli_status_samples_without_exposing_account_details() {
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
}
