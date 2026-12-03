#[path = "../../test_home.rs"]
mod test_home;

use std::{fs, path::Path, process::Command};

use hisyocode_core::{
    agent::{location::Location, AgentEvent, ThreadEvent, ThreadId},
    event_replay::{self, ThreadMeta},
    plugins, scan,
    session_hooks::{self, Filesystems, Provider},
    session_prompts::{self, Query},
};

#[test]
fn native_provider_overrides_reach_scan_tabs_replay_and_writes() {
    const CHILD: &str = "HISYOCODE_PROVIDER_PATHS_TEST_CHILD";
    if let Some(home) = std::env::var_os(CHILD) {
        let home = Path::new(&home);
        // This integration binary links the library without its unit-test HOME guard.
        // The shared initializer gives this process its own sandbox before the test.
        for (key, tail) in [
            ("HOME", ""),
            ("CLAUDE_CONFIG_DIR", "claude-profile"),
            ("CODEX_HOME", "codex-profile"),
            ("XDG_DATA_HOME", "xdg"),
            ("OPENCODE_DB", "profile.sqlite"),
        ] {
            std::env::set_var(
                key,
                if key == "OPENCODE_DB" {
                    tail.into()
                } else {
                    home.join(tail)
                },
            );
        }
        check_overrides(home);
        return;
    }

    let home = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_provider_overrides_reach_scan_tabs_replay_and_writes",
            "--test-threads=1",
        ])
        .env(CHILD, home.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn check_overrides(home: &Path) {
    let raw = include_str!("fixtures/claude/windows-owned-stream.jsonl");
    let first: ThreadEvent = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
    let AgentEvent::Started {
        native_session_id, ..
    } = &first.event
    else {
        panic!()
    };
    let thread = &first.thread_id.0;
    let claude = home.join("claude-profile");
    let codex = home.join("codex-profile");
    write(
        &claude.join(format!("projects/-tmp-hs-flow/{native_session_id}.jsonl")),
        include_str!("fixtures/claude/windows-owned-user.jsonl"),
    );
    write(&claude.join("CLAUDE.md"), "Claude profile instructions");
    write(
        &claude.join("settings.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"profile-hook"}]}]}}"#,
    );
    write(&codex.join("AGENTS.md"), "Codex profile instructions");
    write(&codex.join("config.toml"), "model = \"gpt-profile\"\n");
    write(
        &codex.join("hooks.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"profile-hook"}]}]}}"#,
    );
    write(
        &codex.join("sessions/rollout-00000000-0000-4000-8000-000000000001.jsonl"),
        r#"{"type":"session_meta","payload":{"id":"00000000-0000-4000-8000-000000000001","cwd":"/tmp/hs-flow"}}"#,
    );
    let db = home.join("xdg/opencode/profile.sqlite");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE session (id TEXT, title TEXT);
         INSERT INTO session VALUES ('ses_profile', 'OpenCode profile');
         CREATE TABLE message (session_id TEXT, time_created INTEGER, data TEXT);",
        )
        .unwrap();

    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO message VALUES ('ses_profile', 15, ?1)",
            [r#"{"role":"assistant","tokens":{"input":12,"output":4}}"#],
        )
        .unwrap();
    let mut usage_session = event_replay::session_from_events(
        "test",
        None,
        &[ThreadEvent {
            thread_id: ThreadId("test".into()),
            seq: 1,
            at_ms: 10,
            event: AgentEvent::TurnStarted {
                turn_id: "turn".into(),
            },
        }],
    );
    usage_session.id.0 = "ses_profile".into();
    usage_session.updated_at = Some(20);
    scan::complete_opencode_usage(home, &mut usage_session).unwrap();
    assert_eq!(usage_session.turns[0].usage.as_ref().unwrap().input, 12);

    let listed = scan::collect();
    assert!(listed
        .iter()
        .any(|row| row.runtime == "claude" && row.session_id == *native_session_id));
    let codex_row = listed.iter().find(|row| row.runtime == "codex").unwrap();
    assert_eq!(codex_row.model, "gpt-profile");
    assert_eq!(scan::detail(&codex_row.id).unwrap().model, "gpt-profile");
    assert!(listed
        .iter()
        .any(|row| row.runtime == "opencode" && row.session_id == "ses_profile"));
    let filesystem = Filesystems::default().resolve(home.to_owned(), &Location::Native).unwrap();
    for (provider, prompt_provider, directory) in [
        (Provider::Claude, session_prompts::Provider::Claude, &claude),
        (Provider::Codex, session_prompts::Provider::Codex, &codex),
    ] {
        let rows = session_hooks::Reader::default().read(&[provider], &filesystem, &Location::Native, None);
        assert!(
            rows.iter().any(|row| row.source.starts_with(directory)),
            "{provider:?}: {} hooks",
            rows.len()
        );
        let prompts = session_prompts::Reader::default().read(
            home,
            &Query {
                provider: prompt_provider,
                location: Location::Native,
                cwd: None,
                thread: "test".into(),
                native_id: None,
            },
            &filesystem,
        );
        assert!(prompts
            .instructions
            .iter()
            .any(|row| row.text.contains("profile instructions")));
    }

    write(
        &hisyocode_core::events::log_path(home, thread).unwrap(),
        raw,
    );
    event_replay::save_meta(
        home,
        &ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: thread.clone(),
            agent: "claude".into(),
            cwd: Some("/tmp/hs-flow".into()),
            location: Some(Location::Native),
            title: None,
            native_session_id: Some(native_session_id.clone()),
            model: None,
            parent: None,
        },
    )
    .unwrap();
    let replayed = event_replay::replay(home, thread).unwrap();
    assert!(replayed.title.unwrap().contains("claude-ok"));

    plugins::save_plugin_settings("claude", None, None, true, Some("acceptEdits".into())).unwrap();
    plugins::save_plugin_settings("codex", None, None, true, Some("on-request".into())).unwrap();
    let claude_settings: serde_json::Value =
        serde_json::from_slice(&fs::read(claude.join("settings.json")).unwrap()).unwrap();
    assert_eq!(
        claude_settings.pointer("/permissions/defaultMode").unwrap(),
        "acceptEdits"
    );
    assert!(fs::read_to_string(codex.join("config.toml"))
        .unwrap()
        .contains("approval_policy = \"on-request\""));
    assert!(!home.join(".claude/settings.json").exists());
    assert!(!home.join(".codex/config.toml").exists());
}
