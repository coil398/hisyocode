#![cfg(unix)]
#[path = "../../test_home.rs"]
mod test_home;

use hisyocode_core::agent::{Adapter, CodexAdapter, CodexSpeed, PromptPart, StartParams, TurnOptions};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, sync::mpsc};

#[test]
fn codex_speed_reaches_start_resume_and_turn_requests() {
    let home = hisyocode_core::sys::home_dir();
    let cli = home.join("codex");
    fs::write(&cli, r#"#!/usr/bin/env python3
import json, os, sys
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg: continue
    method, params = msg["method"], msg["params"]
    result = {}
    if method == "model/list":
        tiers = [{"id": id} for id in ["priority", "ultrafast"]]
        result = {"data": [{"model": "supported", "displayName": "Supported",
                            "isDefault": True, "serviceTiers": tiers}]}
    if method in ["thread/start", "thread/resume", "turn/start"]:
        with open(os.path.join(os.environ["HOME"], "requests"), "a") as log:
            print(json.dumps([method, params]), file=log)
        result = {"thread": {"id": "native"}, "model": params.get("model", "supported")}
    print(json.dumps({"id": msg["id"], "result": result}), flush=True)
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    std::env::set_var("PATH", std::env::join_paths(std::iter::once(home.clone()).chain(std::env::split_paths(&path))).unwrap());
    let parts = [PromptPart::Text("test".into())];
    for resume in [false, true] {
        for (speed, expected) in [
            (None, None),
            (Some(CodexSpeed::Normal), Some(Value::Null)),
            (Some(CodexSpeed::Priority), Some(json!("priority"))),
            (Some(CodexSpeed::Ultrafast), Some(json!("ultrafast"))),
        ] {
            let mut params: StartParams = serde_json::from_value(json!({
                "cwd": home, "permission_mode": "Supervised", "model": "supported"
            })).unwrap();
            params.service_tier = speed;
            params.resume_native_id = resume.then(|| "native".into());
            let live = CodexAdapter::new().start(params, mpsc::channel().0).unwrap();
            let mut options = TurnOptions { service_tier: speed, effort: Some("high".into()), ..Default::default() };
            live.send_prompt_with_options(&parts, &options).unwrap();
            options.model = Some("unsupported".into());
            live.send_prompt_with_options(&parts, &options).unwrap();
            live.stop().unwrap();
            let log = home.join("requests");
            let records: Vec<Value> = fs::read_to_string(&log).unwrap().lines()
                .map(|line| serde_json::from_str(line).unwrap()).collect();
            fs::remove_file(log).unwrap();
            assert_eq!(records.len(), 3);
            assert_eq!(records[0][0], if resume { "thread/resume" } else { "thread/start" });
            assert_eq!(records[1][0], "turn/start");
            assert_eq!(records[1][1]["effort"], "high");
            for record in &records[..2] {
                assert_eq!(record[1].get("serviceTier"), expected.as_ref());
            }
            assert_eq!(records[2][1]["model"], "unsupported");
            assert_eq!(records[2][1].get("serviceTier"), speed.map(|_| Value::Null).as_ref());
        }
    }
}
