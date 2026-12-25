use super::*;

fn stdio(name: &str, project: Option<PathBuf>, claude: bool, codex: bool) -> Server {
    Server {
        name: name.into(), project, claude, codex,
        transport: Transport::Stdio { command: "printf".into(), args: vec!["%s".into(), "one argument".into()] },
    }
}

#[test]
fn agent_mcp_merges_global_and_project_configuration_and_removes_owned_entries() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let project = home.join("project");
    fs::create_dir_all(project.join(".codex")).unwrap();
    let other = home.join("other");
    fs::create_dir(&other).unwrap();
    let claude = home.join(".claude.json");
    fs::write(&claude, r#"{"extra":{"keep":123},"mcpServers":{"manual":{"command":"example"}}}"#).unwrap();
    let codex = home.join(".codex/config.toml");
    fs::create_dir_all(codex.parent().unwrap()).unwrap();
    fs::write(&codex, format!(
        "model = 'chosen'\n[mcp_servers.manual]\ncommand = 'existing'\n[projects.{}]\ntrust_level = 'trusted'\n",
        toml::Value::String(project.to_string_lossy().into_owned())
    )).unwrap();
    let project_config = project.join(".codex/config.toml");
    fs::write(&project_config, "approval_policy = 'on-request'\n").unwrap();

    let global = save(home, &Location::Native, None, stdio("global", None, true, false), SecretEdits::default()).unwrap();
    let scoped = save(home, &Location::Native, None, stdio("scoped", Some(project.clone()), true, true), SecretEdits::default()).unwrap();
    let discovered = super::super::discover(home, &Location::Native, Some(&project)).unwrap();
    assert!(discovered.claude.iter().any(|server| server.name == "scoped" && server.source == super::super::Source::Project));
    assert!(discovered.codex.iter().any(|server| server.name == "scoped" && server.source == super::super::Source::Project));
    assert_eq!(list(home, &Location::Native, Some(&other)).unwrap().iter().map(|entry| &entry.id).collect::<Vec<_>>(), [&global.id]);

    let mut native: Value = serde_json::from_slice(&fs::read(&claude).unwrap()).unwrap();
    native["mcpServers"]["global"]["startupOption"] = json!(true);
    native["mcpServers"]["global"]["env"]["MANUAL"] = json!("kept");
    fs::write(&claude, serde_json::to_vec(&native).unwrap()).unwrap();
    let mut updated = stdio("global", None, true, true);
    if let Transport::Stdio { args, .. } = &mut updated.transport {
        args.push("edited".into());
    }
    let result = save(home, &Location::Native, Some(&global.id), updated, SecretEdits::default()).unwrap();
    assert!(result.server.codex);
    let native: Value = serde_json::from_slice(&fs::read(&claude).unwrap()).unwrap();
    assert_eq!(native["mcpServers"]["global"]["startupOption"], true);
    assert_eq!(native["mcpServers"]["global"]["env"]["MANUAL"], "kept");
    assert_eq!(native["mcpServers"]["global"]["args"][2], "edited");
    let conflict = save(home, &Location::Native, None, stdio("manual", None, true, true), SecretEdits::default());
    assert_eq!(conflict.err(), Some(EXISTS));
    let renamed = save(home, &Location::Native, Some(&scoped.id), stdio("new-name", Some(project.clone()), false, true), SecretEdits::default()).unwrap();
    let layer: toml::Table = fs::read_to_string(&project_config).unwrap().parse().unwrap();
    assert!(layer["mcp_servers"].get("scoped").is_none());
    assert_eq!(layer["mcp_servers"]["new-name"]["command"].as_str(), Some("printf"));
    remove(home, &renamed.id).unwrap();
    remove(home, &global.id).unwrap();

    let native: Value = serde_json::from_slice(&fs::read(claude).unwrap()).unwrap();
    assert_eq!(native["extra"]["keep"], 123);
    assert_eq!(native["mcpServers"], json!({"manual":{"command":"example"}}));
    let native: toml::Table = fs::read_to_string(codex).unwrap().parse().unwrap();
    assert_eq!(native["model"].as_str(), Some("chosen"));
    assert_eq!(native["mcp_servers"].as_table().unwrap().len(), 1);
    let layer: toml::Table = fs::read_to_string(project_config).unwrap().parse().unwrap();
    assert_eq!(layer["approval_policy"].as_str(), Some("on-request"));
    assert!(layer["mcp_servers"].as_table().unwrap().is_empty());
}

#[test]
fn agent_mcp_secrets_are_private_and_lease_serializes_config_edits() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir(home.join(".hisyocode")).unwrap();
        fs::set_permissions(home.join(".hisyocode"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut secrets = SecretEdits::default();
    secrets.set.insert("API_KEY".into(), "fixture-sensitive '$payload'".into());
    assert!(!format!("{secrets:?}").contains("fixture-sensitive"));
    let scoped = save(home, &Location::Native, None, stdio("secret", Some(home.to_owned()), true, true), secrets).unwrap();
    assert_eq!(scoped.secret_keys, BTreeSet::from(["API_KEY".into()]));
    let store = store_path(home);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&store).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(store.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
    }
    let guard = lease(home).unwrap();
    let lock_path = store.with_extension("lease");
    let check = fs::OpenOptions::new().read(true).write(true).open(lock_path).unwrap();
    assert!(matches!(check.try_lock(), Err(fs::TryLockError::WouldBlock)));
    drop(guard);
    // ほかのテストが子プロセスを起動する瞬間に lease の fd が引き継がれ、少しのあいだロックが残ることがある。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match check.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => panic!("lease lock was not released: {error}"),
        }
    }
    drop(check);
    let env = launch_env(home, &Location::Native, home, Provider::Codex);
    assert_eq!(env.len(), 1);
    let config = fs::read_to_string(home.join(".claude.json")).unwrap();
    assert!(config.contains(&env[0].0));
    assert!(!config.contains("fixture-sensitive"));
    let config = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(config.contains(&env[0].0));
    assert!(!config.contains("fixture-sensitive"));
    #[cfg(unix)]
    {
        let table: toml::Table = config.parse().unwrap();
        let server = &table["mcp_servers"]["secret"];
        let mut cmd = crate::sys::cmd(server["command"].as_str().unwrap());
        cmd.args(server["args"].as_array().unwrap().iter().map(|arg| arg.as_str().unwrap()));
        cmd.envs(env.clone());
        assert_eq!(cmd.output().unwrap().stdout, b"one argument");
        let script = server["args"][1].as_str().unwrap();
        let output = crate::sys::cmd("/bin/sh")
            .args(["-c", script, "mcp-test", "/bin/sh", "-c", "printf %s \"$API_KEY\""])
            .envs(env).output().unwrap();
        assert_eq!(output.stdout, b"fixture-sensitive '$payload'");
    }
    let mut secrets = SecretEdits::default();
    secrets.set.insert("API_KEY".into(), "replacement".into());
    save(home, &Location::Native, Some(&scoped.id), scoped.server.clone(), secrets).unwrap();
    assert_eq!(launch_env(home, &Location::Native, home, Provider::Claude)[0].1, "replacement");
    let removed = SecretEdits { remove: BTreeSet::from(["API_KEY".into()]), ..Default::default() };
    let clean = save(home, &Location::Native, Some(&scoped.id), scoped.server, removed).unwrap();
    assert!(clean.secret_keys.is_empty());
    assert!(launch_env(home, &Location::Native, home, Provider::Claude).is_empty());
    assert!(!fs::read_to_string(store).unwrap().contains("replacement"));
    assert!(!fs::read_to_string(registry_path(home)).unwrap().contains("fixture-sensitive"));
}

fn http(name: &str, url: &str, project: Option<PathBuf>) -> Server {
    Server {
        name: name.into(), project, claude: true, codex: true,
        transport: Transport::Http { url: url.into(), oauth: OAuthSettings::default() },
    }
}

fn header() -> SecretEdits {
    SecretEdits { set: BTreeMap::from([("Authorization".into(), "Bearer fixture".into())]), ..Default::default() }
}

#[test]
fn codex_secrets_follow_trusted_layers_profile_and_native_enabled_setting() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let repo = home.join("repo");
    let sub = repo.join("src");
    let nested = sub.join("nested");
    fs::create_dir_all(nested.join(".git")).unwrap();
    fs::create_dir(repo.join(".git")).unwrap();
    for dir in [&nested, &repo] {
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    }
    let saved = save(home, &Location::Native, None, http("remote", "https://mcp.example/v1", Some(repo.clone())), header()).unwrap();
    let launch = |cwd: &Path, profile| super::super::codex_launch(home, &Location::Native, cwd, profile, None).unwrap();
    assert!(launch(&sub, None).1.is_empty());
    let config = home.join(".codex/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let trust = format!(
        "[shell_environment_policy]\nexclude = ['KEEP_ME']\n[projects.{}]\ntrust_level = 'trusted'\n",
        toml::Value::String(repo.to_string_lossy().into_owned()),
    );
    fs::write(&config, &trust).unwrap();
    let (args, env) = launch(&sub, None);
    assert_eq!(env, vec![(format!("{ENV_PREFIX}{}_417574686F72697A6174696F6E", saved.id), "Bearer fixture".into())]);
    assert!(args.iter().any(|arg| arg.starts_with("shell_environment_policy.exclude=")
        && arg.contains("KEEP_ME") && arg.contains(&env[0].0)));
    assert!(launch(&nested, None).1.is_empty());
    let profile = home.join("profile");
    fs::create_dir(&profile).unwrap();
    assert!(launch(&sub, Some(&profile)).1.is_empty());
    fs::write(profile.join("config.toml"), &trust).unwrap();
    assert_eq!(launch(&sub, Some(&profile)).1, env);

    let path = repo.join(".codex/config.toml");
    let raw = fs::read_to_string(&path).unwrap();
    fs::write(&path, raw.replace("enabled = true", "enabled = false")).unwrap();
    assert!(launch(&sub, None).1.is_empty());
    fs::write(&path, &raw).unwrap();
    fs::write(&config, format!("{trust}[projects.{}]\ntrust_level = 'untrusted'\n",
        toml::Value::String(sub.to_string_lossy().into_owned()),
    )).unwrap();
    assert!(launch(&sub, None).1.is_empty());
}

#[test]
fn runtime_endpoint_must_match_the_secret_binding_and_use_the_alias() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    save(home, &Location::Native, None, http("remote", "https://mcp.example/", None), header()).unwrap();
    for (provider, file) in [(Provider::Codex, ".codex/config.toml"), (Provider::Claude, ".claude.json")] {
        let path = home.join(file);
        let raw = fs::read_to_string(&path).unwrap();
        fs::write(&path, raw.replace("https://mcp.example/", "https://MCP.EXAMPLE:443")).unwrap();
        assert_eq!(launch_env(home, &Location::Native, home, provider).len(), 1);
        for url in ["https://other.example/", "http://mcp.example/", "https://mcp.example/other"] {
            fs::write(&path, raw.replace("https://mcp.example/", url)).unwrap();
            assert!(launch_env(home, &Location::Native, home, provider).is_empty());
        }
        fs::write(&path, raw.replace(ENV_PREFIX, "UNRELATED_")).unwrap();
        assert!(launch_env(home, &Location::Native, home, provider).is_empty());
    }
}

#[test]
fn plain_http_credentials_require_explicit_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    for url in ["http://mcp.example", "http://192.168.1.1", "http://127.0.0.2", "http://127.1", "http://2130706433"] {
        assert_eq!(save(home, &Location::Native, None, http("bad", url, None), header()).err(), Some(INVALID));
        let mut server = http("bad_oauth", url, None);
        if let Transport::Http { oauth, .. } = &mut server.transport { oauth.client_id = "public".into(); }
        assert_eq!(save(home, &Location::Native, None, server, SecretEdits::default()).err(), Some(INVALID));
    }
    for (index, url) in ["http://localhost:9876", "http://127.0.0.1", "http://[::1]/mcp"].into_iter().enumerate() {
        save(home, &Location::Native, None, http(&format!("local_{index}"), url, None), header()).unwrap();
    }
    save(home, &Location::Native, None, http("public", "http://mcp.example", None), SecretEdits::default()).unwrap();
}

#[cfg(unix)]
#[test]
fn recorded_config_path_survives_home_link_changes_and_scope_move() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let original = home.join("original");
    let switched = home.join("switched");
    let project = home.join("project");
    for dir in [&original, &switched, &project] { fs::create_dir(dir).unwrap(); }
    let link = home.join(".codex");
    symlink(&original, &link).unwrap();
    let mut saved = save(home, &Location::Native, None, stdio("same", None, false, true), SecretEdits::default()).unwrap();
    let manual = "[mcp_servers.same]\ncommand = 'manual' # keep\n";
    fs::write(switched.join("config.toml"), manual).unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&switched, &link).unwrap();
    saved.server.project = Some(project.clone());
    save(home, &Location::Native, Some(&saved.id), saved.server, SecretEdits::default()).unwrap();
    assert!(fs::read_to_string(original.join("config.toml")).unwrap().parse::<toml::Table>().unwrap()["mcp_servers"].get("same").is_none());
    assert_eq!(fs::read_to_string(switched.join("config.toml")).unwrap(), manual);
    remove(home, &saved.id).unwrap();
    assert_eq!(fs::read_to_string(switched.join("config.toml")).unwrap(), manual);
}

#[test]
fn removal_with_an_old_registry_does_not_infer_config_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let saved = save(home, &Location::Native, None, stdio("same", None, true, true), SecretEdits::default()).unwrap();
    let mut entries = read(home).unwrap();
    entries[0].targets.clear();
    fs::write(registry_path(home), serde_json::to_vec(&entries).unwrap()).unwrap();
    let configs = [home.join(".claude.json"), home.join(".codex/config.toml")];
    let before = configs.each_ref().map(|path| fs::read(path).unwrap());
    remove(home, &saved.id).unwrap();
    for (path, expected) in configs.iter().zip(before) {
        assert_eq!(fs::read(path).unwrap(), expected);
    }
    assert!(list(home, &Location::Native, None).unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn project_config_rejects_both_parent_and_file_symlink_escapes() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let project = home.join("project");
    let outside = home.join("outside");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&outside).unwrap();
    let sentinel = outside.join("config.toml");
    fs::write(&sentinel, "# keep\n").unwrap();
    let codex = project.join(".codex");
    symlink(&outside, &codex).unwrap();
    let save_scoped = || save(home, &Location::Native, None, stdio("scoped", Some(project.clone()), true, true), SecretEdits::default());
    assert_eq!(save_scoped().err(), Some(SAVE_ERROR));
    fs::remove_file(&codex).unwrap();
    fs::create_dir(&codex).unwrap();
    symlink(&sentinel, codex.join("config.toml")).unwrap();
    assert_eq!(save_scoped().err(), Some(SAVE_ERROR));
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "# keep\n");
    assert!(!home.join(".claude.json").exists());
}

#[test]
fn pending_add_recovers_when_only_the_provider_file_was_published() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let _guard = lease(home).unwrap();
    let mut entry = Entry {
        id: uuid::Uuid::new_v4().simple().to_string(), location: Location::Native,
        server: http("remote", "https://mcp.example/", None), targets: BTreeMap::new(),
        credentials: Credentials { secrets: header().set, ..Default::default() },
    };
    for provider in [Provider::Claude, Provider::Codex] {
        entry.targets.insert(provider, target(home, &entry, provider).unwrap().0);
    }
    let pending = Pending { previous: None, desired: Some((entry.clone(), entry.credentials.clone())) };
    fs::write(pending_path(home), serde_json::to_vec(&pending).unwrap()).unwrap();
    let (path, key) = target(home, &entry, Provider::Codex).unwrap();
    let bytes = patch_document(None, BTreeMap::from([(key, DefinitionEdit {
        old: None, new: Some(entry.definition(Provider::Codex).unwrap()),
    })]), false).unwrap();
    codex_config_file::replace(&path, &bytes).unwrap();
    drop(_guard);
    assert!(!registry_path(home).exists());
    let restored = list(home, &Location::Native, None).unwrap().pop().unwrap();
    assert_eq!(restored.id, entry.id);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert!(!pending_path(home).exists());
    assert_eq!(launch_env(home, &Location::Native, home, Provider::Claude).len(), 1);
    assert_eq!(launch_env(home, &Location::Native, home, Provider::Codex).len(), 1);
}

#[test]
fn managed_activation_clears_stale_off_and_later_panel_off_is_respected() {
    use super::super::{Server as SelectedServer, State};
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let profile = home.join("profile");
    fs::create_dir(&profile).unwrap();
    let server = SelectedServer { source: Source::User, name: "remote".into() };
    let mut prefs = crate::ui_prefs::load(home);
    for provider in [Provider::Claude, Provider::Codex] {
        prefs.mcp.set_enabled(provider, server.clone(), false);
    }
    crate::ui_prefs::save(home, &prefs).unwrap();
    let saved = save(home, &Location::Native, None, http("remote", "https://mcp.example/", None), header()).unwrap();
    let mut prefs = crate::ui_prefs::load(home);
    for provider in [Provider::Claude, Provider::Codex] {
        assert!(prefs.mcp.enabled(provider, &server));
        assert_eq!(launch_env(home, &Location::Native, home, provider).len(), 1);
        let rows = super::super::session_servers(home, &Location::Native, Some(home), provider, None).unwrap();
        assert!(rows.iter().any(|row| row.server == server && row.state == State::On));
        prefs.mcp.set_enabled(provider, server.clone(), false);
    }
    crate::ui_prefs::save(home, &prefs).unwrap();
    save(home, &Location::Native, Some(&saved.id), saved.server.clone(), SecretEdits::default()).unwrap();
    for provider in [Provider::Claude, Provider::Codex] {
        assert!(launch_env(home, &Location::Native, home, provider).is_empty());
        let rows = super::super::session_servers(home, &Location::Native, Some(home), provider, None).unwrap();
        assert!(rows.iter().any(|row| row.server == server && row.state == State::Off));
    }
    let claude = super::super::claude_launch(home, &Location::Native, home, None, None).unwrap();
    assert!(claude.args.iter().any(|arg| arg == "--strict-mcp-config"));
    assert_eq!(super::super::read_json(&claude.config.unwrap())["mcpServers"], json!({}));
    let (args, _) = super::super::codex_launch(home, &Location::Native, home, None, None).unwrap();
    assert!(args.iter().any(|arg| arg.contains("remote") && arg.contains("enabled = false")));
    let claude = super::super::claude_launch(home, &Location::Native, home, Some(&profile), None).unwrap();
    assert!(claude.config.is_none());
    assert!(claude.env.iter().all(|(name, _)| !name.starts_with(ENV_PREFIX)));
    let (args, env) = super::super::codex_launch(home, &Location::Native, home, Some(&profile), None).unwrap();
    assert!(args.is_empty() && env.is_empty());

    let mut disabled = saved.server.clone();
    disabled.claude = false;
    save(home, &Location::Native, Some(&saved.id), disabled, SecretEdits::default()).unwrap();
    save(home, &Location::Native, Some(&saved.id), saved.server, SecretEdits::default()).unwrap();
    assert_eq!(launch_env(home, &Location::Native, home, Provider::Claude).len(), 1);
    assert!(launch_env(home, &Location::Native, home, Provider::Codex).is_empty());
}

#[test]
fn claude_project_mcp_registered_in_subfolder_uses_repository_root() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let repo = home.join("repo");
    let sub = repo.join("sub");
    let sibling = repo.join("sibling");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir(&sibling).unwrap();
    assert!(crate::sys::cmd("git").arg("init").arg("--quiet").arg(&repo).status().unwrap().success());
    let saved = save(home, &Location::Native, None, http("remote", "https://mcp.example", Some(sub.clone())), header()).unwrap();
    let config = super::super::read_json(&home.join(".claude.json"));
    let root = project_path(&Paths::resolve(home, &Location::Native, Some(&repo)).unwrap()).unwrap();
    let root = root.to_string_lossy().replace('\\', "/");
    assert!(config["projects"][root]["mcpServers"]["remote"].is_object());
    assert_eq!(config["projects"].as_object().unwrap().len(), 1);
    for cwd in [&repo, &sub, &sibling] {
        let rows = super::super::session_servers(home, &Location::Native, Some(cwd), Provider::Claude, None).unwrap();
        assert!(rows.iter().any(|row| row.server.name == "remote" && row.server.source == Source::Project));
        assert_eq!(list(home, &Location::Native, Some(cwd)).unwrap()[0].id, saved.id);
        assert_eq!(launch_env(home, &Location::Native, cwd, Provider::Claude).len(), 1);
    }
    assert!(launch_env(home, &Location::Native, home, Provider::Claude).is_empty());
}

#[test]
fn codex_section_updates_preserve_other_text_and_remove_only_owned_tables() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let path = home.join(".codex/config.toml");
    fs::create_dir(path.parent().unwrap()).unwrap();
    let manual = "# keep headers, spacing and multiline text\nprofile = '''\n[mcp_servers.remote]\n# literal\n'''\n\n[mcp_servers.manual] # keep line\ncommand = 'manual'\n[mcp_servers.manual.env]\nVALUE = 'kept' # keep inline\n[other]\nfoo = 4\n";
    fs::write(&path, manual).unwrap();
    let mut saved = save(home, &Location::Native, None, http("remote", "https://mcp.example", None), header()).unwrap();
    let mut raw = fs::read_to_string(&path).unwrap();
    raw = raw.replace("[mcp_servers.remote.env_http_headers]", "[mcp_servers.\"remote\".env_http_headers] # managed headers");
    fs::write(&path, format!("{raw}\n# keep trailing comment\n[unrelated]\nbar = 3\n")).unwrap();
    saved.server.name = "renamed".into();
    save(home, &Location::Native, Some(&saved.id), saved.server, SecretEdits::default()).unwrap();
    remove(home, &saved.id).unwrap();
    let raw = fs::read_to_string(path).unwrap();
    assert!(raw.starts_with(manual));
    assert!(raw.contains("# managed headers"));
    assert!(raw.contains("# keep trailing comment\n[unrelated]\nbar = 3"));
    let parsed: toml::Table = raw.parse().unwrap();
    assert_eq!(parsed["mcp_servers"].as_table().unwrap().len(), 1);
}

#[test]
fn agent_mcp_invalid_provider_file_keeps_other_files_and_credentials_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let config = home.join(".codex/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "[invalid").unwrap();
    assert_eq!(save(home, &Location::Native, None, stdio("test", None, true, true), SecretEdits::default()).err(), Some(SAVE_ERROR));
    assert_eq!(fs::read_to_string(config).unwrap(), "[invalid");
    assert!(!home.join(".claude.json").exists());
    assert!(!store_path(home).exists());
}
