use super::*;

#[test]
fn preapproved_hisyocode_tool_match_is_exact_and_accepts_antigravity_server_suffix() {
    for server in [HISYOCODE_SERVER, "hisyocode_d9f9d021"] {
        for tool in [
            "hisyocode_project_memory_read",
            "hisyocode_project_memory_save",
            "hisyocode_project_status",
            "hisyocode_project_task_start",
            "hisyocode_project_task_send",
            "hisyocode_project_task_close",
            "hisyocode_providers_list",
        ] {
            assert!(is_preapproved_hisyocode_tool(server, tool), "{server} / {tool}");
        }
    }
    for (server, tool) in [
        (HISYOCODE_SERVER, "hisyocode_project_memory_delete"),
        (HISYOCODE_SERVER, "other_tool"),
        ("other", "hisyocode_project_memory_read"),
        ("hisyocode_d9f9d02z", "hisyocode_project_memory_read"),
        ("hisyocode_d9f9d021x", "hisyocode_project_memory_read"),
    ] {
        assert!(!is_preapproved_hisyocode_tool(server, tool), "{server} / {tool}");
    }
}

fn write(path: &Path, value: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn server(source: Source, name: &str) -> Server {
    Server {
        source,
        name: name.into(),
    }
}

fn fixture(home: &Path) -> PathBuf {
    let project = home.join("repo");
    let plugin = home.join("fixture-plugin");
    let nested = project.join("src");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir(project.join(".git")).unwrap();
    fs::write(project.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    write(
        &home.join(".claude.json"),
        json!({
            "mcpServers": {
                "personal": {"type": "http", "url": "https://example.invalid", "headers": {"X-Test": "fixture"}},
                "same": {"command": "user"}
            },
            "projects": {
                project.to_string_lossy(): {
                    "mcpServers": {"local": {"command": "local"}}
                }
            },
            "claudeAiMcpEverConnected": ["claude.ai Fixture"]
        }),
    );
    write(
        &project.join(".mcp.json"),
        json!({"mcpServers": {
            "same": {"command": "project"},
            "project": {"command": "project"},
            "rejected": {"command": "rejected"}
        }}),
    );
    write(
        &nested.join(".claude/settings.local.json"),
        json!({"disabledMcpjsonServers": ["rejected"]}),
    );
    write(
        &home.join(".claude/settings.json"),
        json!({"enabledPlugins": {"plugin@market": true, "off@market": false}}),
    );
    write(
        &home.join(".claude/plugins/installed_plugins.json"),
        json!({
            "version": 2, "plugins": {
                "plugin@market": [{"scope": "user", "installPath": plugin}],
                "off@market": [{"scope": "user", "installPath": plugin}]
            }
        }),
    );
    write(
        &plugin.join(".mcp.json"),
        json!({"manifest": {"command": "${CLAUDE_PLUGIN_ROOT}/server"}}),
    );
    write(
        &plugin.join(".claude-plugin/plugin.json"),
        json!({
            "name": "fixture-plugin",
            "mcpServers": ["./additional.json", {"inline": {"type": "http", "url": "https://inline.invalid"}}]
        }),
    );
    write(
        &plugin.join("additional.json"),
        json!({"additional": {"command": "additional"}}),
    );
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(
        home.join(".codex/config.toml"),
        format!("[mcp_servers.personal]\nurl = 'https://example.invalid'\n[projects.{}]\ntrust_level = 'trusted'\n",
            toml::Value::String(project.to_string_lossy().into_owned())),
    )
    .unwrap();
    fs::create_dir_all(project.join(".codex")).unwrap();
    fs::write(
        project.join(".codex/config.toml"),
        "[mcp_servers.project]\ncommand = 'fixture'\n",
    )
    .unwrap();
    nested
}

#[test]
fn discovers_claude_and_codex_mcp_sources_from_config_files() {
    let home = tempfile::tempdir().unwrap();
    let cwd = fixture(home.path());
    let inventory = discover(home.path(), &Location::Native, Some(&cwd)).unwrap();
    assert_eq!(
        inventory.claude,
        [
            server(Source::User, "personal"),
            server(Source::User, "same"),
            server(Source::Project, "local"),
            server(Source::Project, "project"),
            server(Source::Project, "rejected"),
            server(Source::Project, "same"),
            server(Source::Plugin, "plugin:fixture-plugin:additional"),
            server(Source::Plugin, "plugin:fixture-plugin:inline"),
            server(Source::Plugin, "plugin:fixture-plugin:manifest"),
            server(Source::ClaudeAi, "claude.ai Fixture"),
        ]
    );
    assert_eq!(
        inventory.codex,
        [
            server(Source::User, "personal"),
            server(Source::Project, "project"),
        ]
    );
}

#[test]
fn session_servers_report_state_and_target_without_secrets() {
    let home = tempfile::tempdir().unwrap();
    let cwd = fixture(home.path());
    let mut prefs = crate::ui_prefs::UiPrefs::default();
    prefs.mcp.set_enabled(Provider::Claude, server(Source::Project, "project"), false);
    crate::ui_prefs::save(home.path(), &prefs).unwrap();
    let rows = session_servers(home.path(), &Location::Native, Some(&cwd), Provider::Claude, None).unwrap();
    let find = |source, name: &str| rows.iter().find(|row| row.server == server(source, name)).unwrap();
    assert_eq!(find(Source::Project, "project").state, State::Off);
    assert_eq!(find(Source::Project, "rejected").state, State::Disabled);
    assert_eq!(find(Source::Project, "same").state, State::On);
    assert_eq!(find(Source::User, "same").state, State::Shadowed);
    assert_eq!(find(Source::ClaudeAi, "claude.ai Fixture").state, State::ConnectorsOff);
    let personal = find(Source::User, "personal");
    assert_eq!(personal.transport.as_deref(), Some("http"));
    assert_eq!(personal.target.as_deref(), Some("https://example.invalid"));
    assert_eq!(find(Source::Project, "local").target.as_deref(), Some("local"));
    let codex = session_servers(home.path(), &Location::Native, Some(&cwd), Provider::Codex, None).unwrap();
    assert_eq!(codex.len(), 2);
}

#[test]
fn wsl_claude_config_uses_a_linux_path_for_the_cli() {
    let paths = Paths {
        location: Location::Wsl { distro: "Ubuntu".into() },
        home: location::wsl_unc("/home/user", "Ubuntu").unwrap().into(),
        cwd: None,
        claude_config: None,
        codex_home: None,
    };
    let config = paths.home.join(".hisyocode/mcp-config/claude.fixture.json");
    let linux = "/home/user/.hisyocode/mcp-config/claude.fixture.json";
    assert_eq!(paths.cli_path(&config), linux);
    assert_eq!(
        paths.host_path(linux).unwrap(),
        PathBuf::from(r"\\wsl.localhost\Ubuntu\home\user\.hisyocode\mcp-config\claude.fixture.json"),
    );
}

#[test]
fn endpoint_token_includes_the_mcp_caller_only_during_launch() {
    let home = tempfile::tempdir().unwrap();
    let cwd = fixture(home.path());
    set_hisyocode_endpoint(Some(Endpoint {
        url: "http://127.0.0.1:17475/mcp".into(),
        supervised_token: "hym_fixture".into(),
        full_token: "hym_full_fixture".into(),
    }));
    let params = StartParams {
        project: None,
        side_session: false, account_profile: None, cwd, additional_folders: Vec::new(),
        model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None,
        resume_native_id: None, service_tier: None, fork_from_native_id: None,
        effort: None, location: Location::Native,
    };
    assert_eq!(with_mcp_caller("k1", || agent_endpoint(&params).unwrap().token), "hym_fixture.k1");
    assert_eq!(agent_endpoint(&params).unwrap().token, "hym_fixture");
    let caller = || crate::agent::location::agent_env(&Location::Native).unwrap().into_iter()
        .find(|(key, _)| key == CALLER_ENV).map(|(_, value)| value);
    assert_eq!(with_mcp_caller("k1", caller).as_deref(), Some("k1"));
    assert_eq!(caller(), None);
    set_hisyocode_endpoint(None);
}

#[test]
fn started_agents_receive_hisyocode_mcp_server() {
    let home = tempfile::tempdir().unwrap();
    let cwd = fixture(home.path());
    let endpoint = Endpoint {
        url: "http://127.0.0.1:17475/mcp".into(),
        supervised_token: "hym_fixture".into(),
        full_token: "hym_full_fixture".into(),
    };
    set_hisyocode_endpoint(Some(endpoint.clone()));
    let mut params = StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: cwd.clone(),
        additional_folders: Vec::new(),
        model: None,
        permission_mode: PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: None,
        service_tier: None,
        fork_from_native_id: None,
        effort: None,
        location: Location::Native,
    };
    let config_of = |launch: &ClaudeLaunch| {
        let at = launch.args.iter().position(|arg| arg == "--mcp-config").unwrap();
        read_json(Path::new(&launch.args[at + 1]))
    };

    // No servers turned off: only hisyocode's config is added.
    for side_session in [false, true] {
        for permission in [PermissionMode::Supervised, PermissionMode::AutoEdits,
            PermissionMode::AutoReview, PermissionMode::Auto, PermissionMode::FullAccess] {
            let expected = if side_session && permission != PermissionMode::Supervised {
                "hym_full_fixture"
            } else {
                "hym_fixture"
            };
            params.side_session = side_session;
            params.permission_mode = permission;
            let own = agent_endpoint(&params).unwrap();
            assert_eq!(own.token, expected);
            let launch = claude_launch(home.path(), &params.location, &cwd, None, Some(&own)).unwrap();
            let config = config_of(&launch);
            assert_eq!(config["mcpServers"]["hisyocode"]["url"], endpoint.url);
            assert_eq!(config["mcpServers"]["hisyocode"]["headers"]["Authorization"], format!("Bearer {expected}"));
            assert!(!launch.args.iter().any(|arg| arg == "--strict-mcp-config"));
            assert!(!launch.args.iter().any(|arg| arg.contains(expected)));
        }
    }
    let own = agent_endpoint(&params).unwrap();

    // Strict mode keeps hisyocode next to the selected servers.
    let mut prefs = crate::ui_prefs::UiPrefs::default();
    prefs.mcp.set_enabled(Provider::Claude, server(Source::User, "personal"), false);
    crate::ui_prefs::save(home.path(), &prefs).unwrap();
    let launch = claude_launch(home.path(), &Location::Native, &cwd, None, Some(&own)).unwrap();
    assert_eq!(launch.args.iter().filter(|arg| *arg == "--mcp-config").count(), 1);
    let config = config_of(&launch);
    assert!(config["mcpServers"]["hisyocode"].is_object());
    assert!(config["mcpServers"]["personal"].is_null());

    let args = codex_args(home.path(), &Location::Native, &cwd, None, Some(&own)).unwrap();
    assert_eq!(args, [
        "-c", r#"mcp_servers.hisyocode.url="http://127.0.0.1:17475/mcp""#,
        "-c", r#"mcp_servers.hisyocode.bearer_token_env_var="HISYOCODE_MCP_TOKEN""#,
        "-c", "mcp_servers.hisyocode.enabled=true",
    ]);

    let rows = session_servers(home.path(), &Location::Native, Some(&cwd), Provider::Codex, None).unwrap();
    assert_eq!(rows[0].server.source, Source::Hisyocode);

    params.location = Location::Wsl { distro: "fixture".into() };
    WSL_MIRRORED.set(Some(false));
    assert!(agent_endpoint(&params).is_none());
    WSL_MIRRORED.set(Some(true));
    let own = agent_endpoint(&params).unwrap();
    assert_eq!(own.token, endpoint.full_token);
    assert_eq!(codex_args(home.path(), &params.location, &cwd, None, Some(&own)).unwrap(), args);
    WSL_MIRRORED.set(None);
    set_hisyocode_endpoint(None);
    params.location = Location::Native;
    let own = agent_endpoint(&params);
    assert!(codex_args(home.path(), &params.location, &cwd, None, own.as_ref()).unwrap().is_empty());
}

#[test]
fn default_claude_launch_skips_wsl_path_resolution_without_an_endpoint() {
    let home = tempfile::tempdir().unwrap();
    let location = Location::Wsl { distro: "missing-fixture-distro".into() };
    let launch = claude_launch(home.path(), &location, Path::new("/work"), None, None).unwrap();
    assert!(launch.args.is_empty());
    assert!(launch.config.is_none());
}

#[test]
fn default_claude_launch_writes_only_the_hisyocode_endpoint() {
    let home = tempfile::tempdir().unwrap();
    let cwd = fixture(home.path());
    let endpoint = LaunchEndpoint { url: "http://localhost:1234/mcp".into(), token: "fixture".into() };
    let launch = claude_launch(home.path(), &Location::Native, &cwd, None, Some(&endpoint)).unwrap();
    let path = launch.config.as_deref().unwrap();
    assert_eq!(launch.args, ["--mcp-config", path.to_str().unwrap()]);
    assert_eq!(
        read_json(path),
        json!({"mcpServers": {HISYOCODE_SERVER: hisyocode_definition(&endpoint)}}),
    );
}

#[test]
fn strict_claude_config_keeps_enabled_definitions_private() {
    let home = tempfile::tempdir().unwrap();
    let cwd = fixture(home.path());
    let mut prefs = crate::ui_prefs::UiPrefs::default();
    for selected in [
        server(Source::User, "personal"),
        server(Source::Project, "project"),
        server(Source::Plugin, "plugin:fixture-plugin:inline"),
    ] {
        prefs.mcp.set_enabled(Provider::Claude, selected, false);
    }
    crate::ui_prefs::save(home.path(), &prefs).unwrap();

    let launch = claude_launch(home.path(), &Location::Native, &cwd, None, None).unwrap();
    let path = launch.config.as_deref().unwrap();
    assert_eq!(&launch.args[..2], ["--strict-mcp-config", "--mcp-config"]);
    assert_eq!(Path::new(&launch.args[2]), path);
    assert!(path.starts_with(home.path().join(".hisyocode/mcp-config")));
    let generated = read_json(path);
    let definitions = generated["mcpServers"].as_object().unwrap();
    assert_eq!(
        definitions
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        [
            "local",
            "plugin:fixture-plugin:additional",
            "plugin:fixture-plugin:manifest",
            "same",
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(definitions["same"]["command"], "project");
    let plugin_root = home.path().join("fixture-plugin");
    let manifest = &definitions["plugin:fixture-plugin:manifest"];
    assert_eq!(
        manifest["command"],
        format!("{}/server", plugin_root.display())
    );
    assert_eq!(
        manifest["env"]["CLAUDE_PLUGIN_ROOT"],
        plugin_root.to_string_lossy().as_ref()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let path = path.to_owned();
    drop(launch);
    assert!(!path.exists());
}

#[test]
fn named_claude_forwards_only_enabled_mcp_registered_in_current_folder() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let project = root.join("project");
    let other = root.join("other");
    let profile = root.join("profile");
    for dir in [&project, &other, &profile] {
        fs::create_dir_all(dir).unwrap();
    }
    let slack = json!({"type":"http","url":"https://slack.example/mcp","oauth":{"clientId":"fixture"}});
    write(&project.join(".mcp.json"), json!({
        "mcpServers": {"unapproved": {"command":"never-start"}}
    }));
    write(&profile.join(".claude.json"), json!({
        "mcpServers": {"user": {"command":"user-only"}},
        "projects": {
            (project.to_string_lossy()): {
                "mcpServers": {
                    "slack": slack,
                    "off": {"command":"disabled"},
                    "rejected": {"command":"rejected"}
                },
                "disabledMcpServers": ["rejected"]
            },
            (other.to_string_lossy()): {"mcpServers": {"other": {"command":"other"}}}
        }
    }));
    let mut prefs = crate::ui_prefs::UiPrefs::default();
    prefs.mcp.set_enabled(Provider::Claude, server(Source::Project, "off"), false);
    crate::ui_prefs::save(root, &prefs).unwrap();

    let launch = claude_launch(root, &Location::Native, &project, Some(&profile), None).unwrap();
    assert_eq!(launch.args[0], "--mcp-config");
    assert!(!launch.args.iter().any(|s| s == "--strict-mcp-config"));
    let cfg = launch.config.as_deref().unwrap();
    assert_eq!(read_json(cfg), json!({"mcpServers": {"slack": slack}}));
    assert_eq!(launch.args[2], "--settings");
    assert_eq!(serde_json::from_str::<Value>(&launch.args[3]).unwrap(),
        json!({"deniedMcpServers": [{"serverName":"off"}]}));

    let launch = claude_launch(root, &Location::Native, &other, Some(&profile), None).unwrap();
    assert_eq!(read_json(launch.config.as_deref().unwrap()),
        json!({"mcpServers":{"other":{"command":"other"}}}));
    let different_profile = root.join("different-profile");
    let launch = claude_launch(root, &Location::Native, &project, Some(&different_profile), None).unwrap();
    assert!(launch.config.is_none());
}

#[test]
fn stale_configs_are_removed_and_running_ones_kept() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::resolve(home.path(), &Location::Native, None).unwrap();
    let used = private_config(&paths, b"{}").unwrap();
    let dir = used.parent().unwrap().to_owned();
    // 終了を待ち終えた子の pid は、もう生きていない。
    let mut child = crate::sys::cmd(if cfg!(windows) { "whoami" } else { "true" }).spawn().unwrap();
    let dead = dir.join(format!("claude-{}-abc.json", child.id()));
    child.wait().unwrap();
    let old = dir.join("claude-abc123.json");
    let other = dir.join("note.json");
    for path in [&dead, &old, &other] { fs::write(path, "{}").unwrap(); }

    remove_stale_configs(home.path());

    assert!(used.exists() && other.exists());
    assert!(!dead.exists() && !old.exists());
}

fn denied_names(launch: &ClaudeLaunch) -> Vec<String> {
    let Some(at) = launch.args.iter().position(|arg| arg == "--settings") else { return Vec::new() };
    serde_json::from_str::<Value>(&launch.args[at + 1]).unwrap()["deniedMcpServers"].as_array().unwrap()
        .iter().map(|rule| rule["serverName"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn deny_rules_keep_hisyocode_and_enabled_same_named_servers() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let project = root.join("project");
    let profile = root.join("profile");
    let account = json!({"mcpServers": {
        "hisyocode": {"command": "manual"}, "context7": {"command": "user"},
        "docs": {"command": "user"}, "gone": {"command": "user"}
    }});
    write(&root.join(".claude.json"), account.clone());
    write(&profile.join(".claude.json"), account);
    write(&project.join(".mcp.json"), json!({"mcpServers": {
        "context7": {"command": "project"}, "docs": {"command": "project"}
    }}));
    let mut prefs = crate::ui_prefs::UiPrefs::default();
    prefs.mcp.claude_ai = true;
    for off in [
        server(Source::User, "hisyocode"), server(Source::User, "context7"),
        server(Source::Project, "docs"), server(Source::User, "gone"),
    ] {
        prefs.mcp.set_enabled(Provider::Claude, off, false);
    }
    crate::ui_prefs::save(root, &prefs).unwrap();
    let own = LaunchEndpoint { url: "http://localhost:1234/mcp".into(), token: "fixture".into() };
    for profile in [Some(profile.as_path()), None] {
        let launch = claude_launch(root, &Location::Native, &project, profile, Some(&own)).unwrap();
        assert_eq!(denied_names(&launch), ["gone"], "{profile:?}");
        // フォルダの定義をオフにしたら、ユーザーの定義を渡して優先させる。
        assert_eq!(read_json(launch.config.as_deref().unwrap()), json!({"mcpServers": {
            "hisyocode": hisyocode_definition(&own), "docs": {"command": "user"}
        }}), "{profile:?}");
        let launch = claude_launch(root, &Location::Native, &project, profile, None).unwrap();
        assert_eq!(denied_names(&launch), ["gone", "hisyocode"], "{profile:?}");
    }
}

#[test]
fn codex_keeps_hisyocode_enabled_when_the_same_named_user_server_is_off() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join(".codex")).unwrap();
    fs::write(home.path().join(".codex/config.toml"), "[mcp_servers.hisyocode]\nurl = 'http://manual.invalid'\n").unwrap();
    let mut prefs = crate::ui_prefs::UiPrefs::default();
    prefs.mcp.set_enabled(Provider::Codex, server(Source::User, "hisyocode"), false);
    crate::ui_prefs::save(home.path(), &prefs).unwrap();
    let own = LaunchEndpoint { url: "http://localhost:1234/mcp".into(), token: "fixture".into() };
    let args = codex_args(home.path(), &Location::Native, home.path(), None, Some(&own)).unwrap();
    // Codex は `-c` を順に重ねる。
    let mut config = toml::Table::new();
    for value in args.iter().skip(1).step_by(2) {
        merge_codex_config(&mut config, value.parse().unwrap());
    }
    assert_eq!(config["mcp_servers"]["hisyocode"]["enabled"].as_bool(), Some(true));
}

#[test]
fn an_enabled_user_server_is_shown_and_started_when_the_folder_one_is_off() {
    let home = tempfile::tempdir().unwrap();
    let cwd = fixture(home.path());
    let mut prefs = crate::ui_prefs::UiPrefs::default();
    prefs.mcp.set_enabled(Provider::Claude, server(Source::Project, "same"), false);
    crate::ui_prefs::save(home.path(), &prefs).unwrap();
    let rows = session_servers(home.path(), &Location::Native, Some(&cwd), Provider::Claude, None).unwrap();
    let state = |source| rows.iter().find(|row| row.server == server(source, "same")).unwrap().state;
    assert_eq!(state(Source::Project), State::Off);
    assert_eq!(state(Source::User), State::On);
    let launch = claude_launch(home.path(), &Location::Native, &cwd, None, None).unwrap();
    assert_eq!(read_json(launch.config.as_deref().unwrap())["mcpServers"]["same"]["command"], "user");
}

#[test]
fn session_servers_read_the_selected_account() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let accounts = root.join(".hisyocode");
    write(&root.join(".claude.json"), json!({"mcpServers": {"a": {"command": "a"}}}));
    write(&accounts.join("claude-profiles/work/.claude.json"), json!({"mcpServers": {"b": {"command": "b"}}}));
    fs::create_dir_all(root.join(".codex")).unwrap();
    fs::write(root.join(".codex/config.toml"), "[mcp_servers.a]\ncommand = 'a'\n").unwrap();
    fs::create_dir_all(accounts.join("codex-profiles/work")).unwrap();
    fs::write(accounts.join("codex-profiles/work/config.toml"), "[mcp_servers.b]\ncommand = 'b'\n").unwrap();
    for provider in [Provider::Claude, Provider::Codex] {
        for (account, expected) in [(None, "a"), (Some("work"), "b")] {
            let rows = session_servers(root, &Location::Native, Some(root), provider, account).unwrap();
            let names: Vec<_> = rows.iter().map(|row| row.server.name.as_str()).collect();
            assert_eq!(names, [expected], "{provider:?}");
        }
    }
}

#[test]
fn claude_launch_matrix_preserves_connector_and_local_choices() {
    let home = tempfile::tempdir().unwrap();
    let cwd = fixture(home.path());
    let local = server(Source::User, "personal");
    let connector = server(Source::ClaudeAi, "claude.ai Fixture");
    for connectors_on in [false, true] {
        for local_on in [false, true] {
            for connector_on in [false, true] {
                let mut prefs = crate::ui_prefs::UiPrefs::default();
                prefs.mcp.claude_ai = connectors_on;
                prefs
                    .mcp
                    .set_enabled(Provider::Claude, local.clone(), local_on);
                prefs
                    .mcp
                    .set_enabled(Provider::Claude, connector.clone(), connector_on);
                crate::ui_prefs::save(home.path(), &prefs).unwrap();
                let launch = claude_launch(home.path(), &Location::Native, &cwd, None, None).unwrap();
                assert_eq!(
                    launch.env,
                    if connectors_on {
                        vec![]
                    } else {
                        vec![(CLAUDE_CONNECTORS.into(), "false".into())]
                    }
                );
                if !connectors_on && !local_on {
                    assert_eq!(launch.args[0], "--strict-mcp-config");
                    assert!(launch.config.is_some());
                } else if connectors_on && !(local_on && connector_on) {
                    assert_eq!(launch.args[0], "--settings");
                    assert!(launch.config.is_none());
                    let args: Value = serde_json::from_str(&launch.args[1]).unwrap();
                    let denied: BTreeSet<_> = args["deniedMcpServers"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|rule| rule["serverName"].as_str().unwrap())
                        .collect();
                    assert_eq!(
                        denied,
                        [
                            (!local_on).then_some(local.name.as_str()),
                            (!connector_on).then_some(connector.name.as_str())
                        ]
                        .into_iter()
                        .flatten()
                        .collect()
                    );
                } else {
                    assert!(launch.args.is_empty());
                    assert!(launch.config.is_none());
                }
            }
        }
    }
}

#[test]
fn codex_plugin_switch_disables_just_that_plugins_server_on_launch() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let plugin = server(Source::Plugin, "plugin:example@fixture:docs.server");
    let mut prefs = crate::ui_prefs::load(root);
    prefs.mcp.set_enabled(Provider::Codex, plugin.clone(), false);
    crate::ui_prefs::save(root, &prefs).unwrap();

    let rows = session_servers(root, &Location::Native, None, Provider::Codex, None).unwrap();
    assert!(rows.iter().any(|row| row.server == plugin && row.state == State::Off));
    assert_eq!(plugin.display_name(Provider::Codex), "docs.server");
    let args = codex_args(root, &Location::Native, root, None, None).unwrap();
    assert_eq!(args[0], "-c");
    let config: toml::Table = args[1].parse().unwrap();
    assert_eq!(config["plugins"]["example@fixture"]["mcp_servers"]["docs.server"]["enabled"].as_bool(), Some(false));
    assert!(config["plugins"]["example@fixture"].get("enabled").is_none());
}

#[test]
fn mcp_preferences_round_trip_and_codex_disables_only_selected_config() {
    let home = tempfile::tempdir().unwrap();
    let cwd = fixture(home.path());
    let mut prefs: crate::ui_prefs::UiPrefs = serde_json::from_str("{}").unwrap();
    let personal = server(Source::User, "personal");
    assert!(!prefs.mcp.claude_ai);
    assert!(prefs.mcp.enabled(Provider::Claude, &personal));
    assert!(prefs.mcp.enabled(Provider::Codex, &personal));
    assert!(codex_args(home.path(), &Location::Native, &cwd, None, None)
        .unwrap()
        .is_empty());
    prefs
        .mcp
        .set_enabled(Provider::Codex, personal.clone(), false);
    prefs
        .mcp
        .set_enabled(Provider::Codex, server(Source::Project, "missing"), false);
    prefs.mcp.claude_ai = true;
    crate::ui_prefs::save(home.path(), &prefs).unwrap();
    let mut loaded = crate::ui_prefs::load(home.path());
    assert_eq!(loaded, prefs);
    assert!(loaded.mcp.enabled(Provider::Claude, &personal));
    assert!(!loaded.mcp.enabled(Provider::Codex, &personal));
    let args = codex_args(home.path(), &Location::Native, &cwd, None, None).unwrap();
    assert_eq!(args[0], "-c");
    let overrides: toml::Table = args[1].parse().unwrap();
    assert_eq!(overrides["mcp_servers"].as_table().unwrap().len(), 1);
    assert_eq!(
        overrides["mcp_servers"]["personal"]["enabled"].as_bool(),
        Some(false)
    );
    loaded.mcp.set_enabled(Provider::Codex, personal, true);
    loaded
        .mcp
        .set_enabled(Provider::Codex, server(Source::Project, "project"), false);
    crate::ui_prefs::save(home.path(), &loaded).unwrap();
    assert!(!codex_args(home.path(), &Location::Native, &cwd, None, None)
        .unwrap()
        .is_empty());
    fs::write(home.path().join(".codex/config.toml"), "").unwrap();
    assert!(codex_args(home.path(), &Location::Native, &cwd, None, None)
        .unwrap()
        .is_empty());
}
