#![cfg(unix)]
#[path = "../../test_home.rs"]
mod test_home;

use hisyocode_core::agent::{Adapter, CodexAdapter, StartParams};
use std::{fs, os::unix::fs::PermissionsExt, sync::mpsc};

#[test]
fn named_sessions_keep_separate_cli_homes_and_fail_closed() {
    let home = hisyocode_core::sys::home_dir();
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let cli = bin.join("codex");
    fs::write(&cli, r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
home = Path(os.environ["CODEX_HOME"])
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg: continue
    method = msg["method"]
    if method == "initialize": result = {}
    elif method == "account/read": result = {"account": {"type": "chatgpt"} if (home / "signed-in").exists() else None}
    elif method.startswith("thread/"): result = {"thread": {"id": home.name}, "model": "test"}
    elif method == "turn/start":
        (home / "received").write_text(msg["params"]["threadId"])
        result = {"turn": {"id": "turn-test"}}
    else: result = {}
    print(json.dumps({"id": msg["id"], "result": result}), flush=True)
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    std::env::set_var(
        "PATH",
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap(),
    );
    let profiles = home.join(".hisyocode/codex-profiles");
    for name in ["a", "b", "signed-out"] {
        fs::create_dir_all(profiles.join(name)).unwrap();
        if name != "signed-out" {
            fs::write(profiles.join(name).join("signed-in"), "").unwrap();
        }
    }
    let legacy = serde_json::json!({"cwd":home,"permission_mode":"Supervised"});
    let params: StartParams = serde_json::from_value(legacy).unwrap();
    assert!(params.account_profile.is_none());
    let default_home = home.join("default-account");
    fs::create_dir(&default_home).unwrap();
    std::env::set_var("CODEX_HOME", &default_home);
    let default = CodexAdapter::new().start(params.clone(), mpsc::channel().0).unwrap();
    default.send("legacy").unwrap();
    assert_eq!(fs::read_to_string(default_home.join("received")).unwrap(), "default-account");
    default.stop().unwrap();
    let start = |name: &str| {
        let mut params = params.clone();
        params.account_profile = Some(name.into());
        CodexAdapter::new().start(params, mpsc::channel().0)
    };
    let a = start("a").unwrap();
    let b = start("b").unwrap();
    b.send("b").unwrap();
    a.send("a").unwrap();
    for name in ["a", "b"] {
        assert_eq!(
            fs::read_to_string(profiles.join(name).join("received")).unwrap(),
            name
        );
    }
    a.stop().unwrap();
    b.stop().unwrap();
    fs::remove_dir_all(profiles.join("b")).unwrap();
    assert!(start("b").is_err());
    assert!(start("signed-out").is_err());
    assert!(start("../a").is_err());
}
