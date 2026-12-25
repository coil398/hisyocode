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
    let home = crate::providers::account_profiles::AccountHome::for_location(directory.path(), &Location::Native).unwrap();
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
    let home = crate::providers::account_profiles::AccountHome::for_location(directory.path(), &Location::Native).unwrap();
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
