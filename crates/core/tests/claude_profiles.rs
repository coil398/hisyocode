#![cfg(unix)]
#[path = "../../test_home.rs"]
mod test_home;

use hisyocode_core::agent::{Adapter, ClaudeAdapter, StartParams};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::mpsc,
    time::{Duration, Instant},
};

#[test]
fn claude_pins_auth_and_stream_processes_through_resume() {
    let home = hisyocode_core::sys::home_dir();
    let cli = home.join("claude");
    fs::write(&cli, r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args = sys.argv[1:]
directory = Path(os.environ["CLAUDE_CONFIG_DIR"])
if directory.name != "default":
    assert "ANTHROPIC_API_KEY" not in os.environ
    assert "CLAUDE_SECURESTORAGE_CONFIG_DIR" not in os.environ
if "status" in args:
    assert args[-3:] == ["auth", "status", "--json"]
    print(json.dumps({"loggedIn": (directory / "signed-in").exists(), "authMethod": "claude.ai", "apiProvider": "bedrock" if directory.name == "cloud" else "firstParty"}))
else:
    assert "--input-format" in args
    for line in sys.stdin:
        msg = json.loads(line)
        if msg.get("type") == "user":
            with (directory / "received").open("a") as out:
                print(msg["message"]["content"][0]["text"], args[args.index("--resume")+1] if "--resume" in args else "new", file=out)
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    std::env::set_var(
        "PATH",
        std::env::join_paths(std::iter::once(home.clone()).chain(std::env::split_paths(&path)))
            .unwrap(),
    );
    std::env::set_var("ANTHROPIC_API_KEY", "dummy");
    std::env::set_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", "dummy");
    let default = home.join("default");
    fs::create_dir(&default).unwrap();
    std::env::set_var("CLAUDE_CONFIG_DIR", &default);
    let profiles = home.join(".hisyocode/claude-profiles");
    for name in ["work", "personal", "logged-out", "cloud"] {
        fs::create_dir_all(profiles.join(name)).unwrap();
        if name != "logged-out" {
            fs::write(profiles.join(name).join("signed-in"), "").unwrap();
        }
    }
    let start = |name: Option<&str>, resume: Option<&str>| {
        let params: StartParams = serde_json::from_value(serde_json::json!({
            "cwd": home, "permission_mode": "Supervised", "account_profile": name, "resume_native_id": resume,
        })).unwrap();
        ClaudeAdapter::new().start(params, mpsc::channel().0)
    };
    let work = start(Some("work"), None).unwrap();
    let personal = start(Some("personal"), None).unwrap();
    let legacy = start(None, None).unwrap();
    let check = |dir: &std::path::Path, text: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fs::read_to_string(dir.join("received"))
            .unwrap_or_default()
            .contains(text)
        {
            assert!(
                Instant::now() < deadline,
                "missing message in {}",
                dir.display()
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    };
    work.send("first").unwrap();
    personal.send("second").unwrap();
    legacy.send("legacy").unwrap();
    check(&profiles.join("work"), "first new");
    check(&profiles.join("personal"), "second new");
    check(&default, "legacy new");
    work.stop().unwrap();
    personal.stop().unwrap();
    legacy.stop().unwrap();
    let resumed = start(Some("work"), Some("work-session")).unwrap();
    resumed.send("again").unwrap();
    check(&profiles.join("work"), "again work-session");
    resumed.stop().unwrap();
    fs::remove_dir_all(profiles.join("work")).unwrap();
    assert!(start(Some("work"), Some("work-session")).is_err());
    assert!(start(Some("logged-out"), None).is_err());
    assert!(start(Some("cloud"), None).is_err());
    assert_eq!(
        fs::read_to_string(default.join("received")).unwrap(),
        "legacy new\n"
    );
}
