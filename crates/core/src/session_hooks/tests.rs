use super::*;

fn write(root: &Path, name: &str, content: &str) {
    let file = root.join(name);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
}

#[test]
fn claude_merges_scopes_and_reads_only_enabled_plugins() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cwd = home.join("repo");
    let system = home.join("system");
    write(
        home,
        ".claude/settings.json",
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"user"}]}]},"enabledPlugins":{"one@test":true,"two@test":true}}"#,
    );
    write(
        &cwd,
        ".claude/settings.json",
        r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"project"}]}]}}"#,
    );
    write(
        &cwd,
        ".claude/settings.local.json",
        r#"{"enabledPlugins":{"two@test":false}}"#,
    );
    write(
        &system,
        "managed-settings.d/10-hooks.json",
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"managed"}]}]}}"#,
    );
    write(
        home,
        ".claude/plugins/installed_plugins.json",
        &serde_json::json!({
            "plugins": {
                "one@test": [{"scope": "user", "installPath": home.join("one")}],
                "two@test": [{"scope": "user", "installPath": home.join("two")}],
            }
        })
        .to_string(),
    );
    write(
        home,
        "one/hooks/hooks.json",
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"one"}]}]}}"#,
    );
    write(
        home,
        "two/hooks/hooks.json",
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"two"}]}]}}"#,
    );

    let rows =
        Reader::default().read_sources(Provider::Claude, home, Some(&cwd), Some(&system), None);
    let actions: Vec<_> = rows.iter().map(|row| row.action.as_str()).collect();
    assert_eq!(actions, ["user", "project", "managed", "one"]);
    assert_eq!(
        rows.iter().map(|row| row.scope.clone()).collect::<Vec<_>>(),
        [
            Scope::User,
            Scope::Project,
            Scope::Managed,
            Scope::Plugin("one@test".into())
        ],
    );
    assert!(rows.iter().all(|row| row.provider == Provider::Claude));
    assert_eq!(rows[1].matcher.as_deref(), Some("Bash"));
    assert_eq!(rows[1].source, cwd.join(".claude/settings.json"));
}

#[test]
fn codex_reads_inline_and_json_hooks_and_respects_project_trust() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cwd = home.join("repo");
    write(
        home,
        ".codex/hooks.json",
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"user"}]}]}}"#,
    );
    write(
        &cwd,
        ".codex/config.toml",
        r#"
notify = ["project-notify"]
[[hooks.PreToolUse]]
matcher = "Bash"
[[hooks.PreToolUse.hooks]]
type = "command"
command = "project"
"#,
    );
    write(
        home,
        ".codex/config.toml",
        r#"notify = ["notify-user", "arg"]"#,
    );
    let mut reader = Reader::default();
    let rows = reader.read_sources(Provider::Codex, home, Some(&cwd), None, None);
    assert_eq!(
        rows.iter()
            .map(|row| row.action.as_str())
            .collect::<Vec<_>>(),
        ["notify-user arg", "user"]
    );
    let mut trusted = toml::Table::new();
    trusted.insert(
        "projects".into(),
        toml::Value::Table(toml::Table::from_iter([(
            cwd.to_string_lossy().into_owned(),
            toml::Value::Table(toml::Table::from_iter([(
                "trust_level".into(),
                "trusted".into(),
            )])),
        )])),
    );
    fs::remove_file(home.join(".codex/config.toml")).unwrap();
    write(
        home,
        ".codex/config.toml",
        &toml::to_string(&trusted).unwrap(),
    );
    let rows = Reader::default().read_sources(Provider::Codex, home, Some(&cwd), None, None);
    assert_eq!(
        rows.iter()
            .map(|row| row.action.as_str())
            .collect::<Vec<_>>(),
        ["user", "project"]
    );
}

#[test]
fn codex_requirements_override_user_hook_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let system = home.join("system");
    write(home, ".codex/config.toml", "[features]\nhooks = false");
    write(
        home,
        ".codex/hooks.json",
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"user"}]}]}}"#,
    );
    write(
        &system,
        "requirements.toml",
        r#"
allow_managed_hooks_only = true
[features]
hooks = true
[[hooks.PreToolUse]]
matcher = "Bash"
[[hooks.PreToolUse.hooks]]
type = "command"
command = "managed"
"#,
    );
    let rows = Reader::default().read_sources(Provider::Codex, home, None, Some(&system), None);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, "managed");
}

#[test]
fn antigravity_and_cursor_use_their_own_layouts() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let cwd = home.join("repo");
    write(
        &cwd,
        ".agents/hooks.json",
        r#"{"boot":{"SessionStart":[{"command":"boot"}]},"off":{"enabled":false,"Stop":[{"command":"off"}]}}"#,
    );
    write(
        home,
        ".cursor/hooks.json",
        r#"{"version":1,"hooks":{"afterFileEdit":[{"command":"format"}]}}"#,
    );
    let mut reader = Reader::default();
    let agy = reader.read_sources(Provider::Antigravity, home, Some(&cwd), None, None);
    assert_eq!(agy.len(), 1);
    assert_eq!(agy[0].event, "SessionStart");
    let cursor = reader.read_sources(Provider::Cursor, home, Some(&cwd), None, None);
    assert_eq!(cursor.len(), 1);
    assert_eq!(cursor[0].event, "afterFileEdit");
}

#[test]
fn cached_hooks_follow_mtime_and_file_removal() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let name = ".cursor/hooks.json";
    write(home, name, r#"{"hooks":{"stop":[{"command":"first"}]}}"#);
    let mut reader = Reader::default();
    let read =
        |reader: &mut Reader| reader.read_sources(Provider::Cursor, home, None, None, None);
    assert_eq!(read(&mut reader)[0].action, "first");
    let path = home.join(name);
    let old_mtime = fs::metadata(&path).unwrap().modified().unwrap();
    write(home, name, r#"{"hooks":{"stop":[{"command":"second"}]}}"#);
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old_mtime + std::time::Duration::from_secs(2))
        .unwrap();
    assert_eq!(read(&mut reader)[0].action, "second");
    fs::remove_file(path).unwrap();
    assert!(read(&mut reader).is_empty());
}
