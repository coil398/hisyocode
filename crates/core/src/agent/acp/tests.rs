use super::*;
use crate::session::PermissionMode;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc;
#[cfg(unix)]
use std::time::Duration;

mod live;

#[cfg(unix)]
use live::{agy_profile, mock_live, opencode_db};

#[test]
fn permission_rule_and_antigravity_project_requests_are_recognized() {
    let devin = json!({"toolCall":{"_meta":{"cognition.ai/permissionRule":"mcp__hisyocode__hisyocode_project_memory_read"}}});
    assert!(is_preapproved_hisyocode_tool_call(&devin["toolCall"]));
    let shown = approval_from_permission("id".into(), "session".into(), &devin, &devin["toolCall"]);
    assert!(matches!(shown.kind, ApprovalKind::Other { summary } if summary == "MCP Tool hisyocode / hisyocode_project_memory_read"));
    assert_eq!(shown.detail.as_deref(), Some("MCP Tool hisyocode / hisyocode_project_memory_read"));
    let agy = json!({"toolCall":{"name":"call_mcp_tool","rawInput":{"ServerName":"hisyocode_d9f9d021","ToolName":"hisyocode_project_memory_save","Arguments":{"title":"x"}}}});
    assert!(is_preapproved_hisyocode_tool_call(&agy["toolCall"]));
    for name in [
        "hisyocode_project_memory_read",
        "hisyocode_project_memory_save",
        "hisyocode_project_status",
        "hisyocode_project_task_start",
        "hisyocode_project_task_send",
        "hisyocode_project_task_close",
        "hisyocode_providers_list",
    ] {
        let devin = json!({"_meta":{"cognition.ai/permissionRule":format!("mcp__hisyocode__{name}")}});
        assert!(is_preapproved_hisyocode_tool_call(&devin), "{name}");
        let agy = json!({"name":"call_mcp_tool","rawInput":{"ServerName":"hisyocode_d9f9d021","ToolName":name}});
        assert!(is_preapproved_hisyocode_tool_call(&agy), "{name}");
    }
    let delete = json!({"_meta":{"cognition.ai/permissionRule":"mcp__hisyocode__hisyocode_project_memory_delete"}});
    assert!(!is_preapproved_hisyocode_tool_call(&delete));
    for (server, name) in [("hisyocode", "hisyocode_project_memory_delete"), ("other", "hisyocode_project_memory_read"), ("hisyocode", "another_tool")] {
        let input = json!({"ServerName":server,"ToolName":name});
        let tool = json!({"name":"call_mcp_tool","rawInput":input});
        assert!(!is_preapproved_hisyocode_tool_call(&tool));
    }
    let command = json!({"name":"run_command","rawInput":{"ServerName":"hisyocode","ToolName":"hisyocode_project_memory_read"}});
    assert!(!is_preapproved_hisyocode_tool_call(&command));
    let args_only = json!({"name":"call_mcp_tool","args":{"ServerName":"hisyocode","ToolName":"hisyocode_project_memory_read"}});
    assert!(!is_preapproved_hisyocode_tool_call(&args_only));
    let params_meta_only = json!({"_meta":{"cognition.ai/permissionRule":"mcp__hisyocode__hisyocode_project_memory_read"},"toolCall":{}});
    assert!(!is_preapproved_hisyocode_tool_call(&params_meta_only["toolCall"]));
}

#[test]
fn tool_update_reads_mcp_ui_from_content_and_raw_output() {
    let resource = json!({"type":"resource","resource":{
        "uri":"ui://server/panel","mimeType":"text/html;profile=mcp-app","text":"<p>Panel</p>"
    }});
    let content = json!([{"type":"content","content":resource}]);
    let raw = json!({"content":[resource]});
    for (content, raw_output) in [
        (content.clone(), json!({})),
        (json!([]), raw.clone()),
        (content, raw),
    ] {
        let events = map_session_update_for_test(&json!({
            "sessionId":"session",
            "update":{
                "sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed",
                "rawOutput":raw_output,"content":content
            }
        }));
        assert!(matches!(events.as_slice(), [
            AgentEvent::Item { .. }, AgentEvent::OutputPreviews { previews, .. }
        ] if previews.len() == 1 && previews[0].source == "<p>Panel</p>"));
    }
}

#[test]
fn available_commands_keep_descriptions_and_match_the_acp_session() {
    let update = |id: &str, commands: Value| json!({
        "sessionId": id,
        "update": {"sessionUpdate": "available_commands_update", "availableCommands": commands}
    });
    let commands = json!([
        {"name":"review","description":"Review changes","input":{"hint":"path"}},
        {"name":"compact","description":"Compact context"}
    ]);
    assert!(map_session_update_for_test(&update("other-session", commands.clone())).is_empty());
    assert_eq!(
        map_session_update_for_test(&update("sess-1", commands)),
        [AgentEvent::AvailableCommands { commands: vec![
            SlashCommand { name: "review".into(), description: "Review changes".into() },
            SlashCommand { name: "compact".into(), description: "Compact context".into() },
        ]}]
    );
    assert_eq!(map_session_update_for_test(&update("sess-1", json!([]))),
        [AgentEvent::AvailableCommands { commands: vec![] }]);
}

#[test]
fn agy_closed_exit_uses_pid_log_reason_and_localizes_disk_full() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("acp-server-20261129_120000-4242.log");
    fs::write(&path, "I1129 12:00:00.000000 4242 start.cc:1] starting\nE1129 12:00:01.000000 4242 disk.cc:2] no space left on device\n").unwrap();
    let reason = agy_log_reason(dir.path(), 4242).unwrap();
    assert_eq!(reason, "no space left on device");
    assert_eq!(acp_exit_message(Some(2), Some(&reason)), "エージェントが終了（コード 2）：ディスクの空きがありません");
}

#[test]
fn extracts_agy_stop_hook_reason_from_system_messages() {
    assert_eq!(extract_agy_stop_hook_reason(
        "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\nStop hook blocked termination: [jev-stop-guard] finish the check\n</SYSTEM_MESSAGE>"
    ).as_deref(), Some("[jev-stop-guard] finish the check"));
    assert_eq!(extract_agy_stop_hook_reason(
        "<SYSTEM_MESSAGE>Stop hook blocked termination:</SYSTEM_MESSAGE>"
    ).as_deref(), Some(""));
    assert_eq!(extract_agy_stop_hook_reason("ordinary system message"), None);
}

#[test]
fn agy_transcript_path_rejects_invalid_native_ids() {
    for native_id in ["", "a/b", "a\\b", "..", "session..id"] {
        assert!(agy_transcript_path(&Location::Native, native_id).is_none(), "{native_id:?}");
    }
}

#[cfg(unix)]
fn agy_stop_test_state(native_id: &str) -> Arc<Mutex<LiveState>> {
    Arc::new(Mutex::new(LiveState {
        native_id: Some(native_id.into()),
        agy_stop_baseline: Some((native_id.into(), 0)),
        pending: HashMap::new(),
        session_allowed: HashSet::new(),
        permission_mode: PermissionMode::Supervised,
        base_permission: PermissionMode::Supervised,
        plan_mode: false,
        work_mode_before_plan: None,
        unknown: AtomicU64::new(0),
        stopped: false,
        status: ConnectionStatus::Open,
        turn: None,
        loading: None,
        can_close: false,
        config: SessionConfig::default(),
        commands: None,
        builtin_compact: false,
        next_usage_baseline: None,
    }))
}

#[cfg(unix)]
fn launch_agy_stop_mock(session_id: &str, mode: &str, log: &Path) -> LaunchSpec {
    let script = r#"
import json, os, sys
sid = os.environ['MOCK_SESSION_ID']
mode = os.environ['MOCK_STOP_MODE']
log = os.environ['MOCK_LOG']
ack = os.environ['MOCK_ACK']
def read(): return json.loads(sys.stdin.readline())
def send(value): sys.stdout.write(json.dumps({'jsonrpc':'2.0', **value}, separators=(',',':'))+'\n'); sys.stdout.flush()
def ok(msg, result): send({'id':msg['id'], 'result':result})
def note(update): send({'method':'session/update','params':{'sessionId':sid,'update':update}})
while True:
    msg = read()
    if msg is None: break
    with open(log, 'a') as f: f.write(json.dumps(msg)+'\n')
    method = msg.get('method')
    if method == 'initialize': ok(msg, {'protocolVersion':1,'agentCapabilities':{'loadSession':True,'sessionCapabilities':{'resume':{},'close':{}}},'authMethods':[]})
    elif method == 'session/new': ok(msg, {'sessionId':sid})
    elif method == 'session/resume': ok(msg, {})
    elif method == 'session/prompt':
        note({'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'first'},'messageId':'same-message'})
        if mode == 'new':
            while not os.path.exists(ack): __import__('time').sleep(0.005)
            path = os.path.join(os.environ['HOME'],'.gemini','antigravity-cli','brain',sid,'.system_generated','logs','transcript.jsonl')
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path,'a') as f: f.write(json.dumps({'step_index':2,'type':'SYSTEM_MESSAGE','content':'The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\nStop hook blocked termination: [jev-stop-guard] continue the task\n</SYSTEM_MESSAGE>'})+'\n')
            note({'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'second'},'messageId':'same-message'})
        ok(msg, {'stopReason':'end_turn'})
    elif method == 'session/close': ok(msg, {})
    elif 'id' in msg: send({'id':msg['id'],'error':{'code':-32601,'message':'method not found'}})
"#;
    LaunchSpec {
        program: "python3".into(),
        args: vec!["-u".into(), "-c".into(), script.into()],
        cwd: None,
        env: vec![
            ("MOCK_SESSION_ID".into(), session_id.into()),
            ("MOCK_STOP_MODE".into(), mode.into()),
            ("MOCK_LOG".into(), log.to_string_lossy().into()),
            ("MOCK_ACK".into(), log.with_extension("ack").to_string_lossy().into()),
        ],
    }
}

#[cfg(unix)]
struct AgyStopMockCleanup {
    brain_session: PathBuf,
    log: PathBuf,
    ack: PathBuf,
}

#[cfg(unix)]
impl Drop for AgyStopMockCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.brain_session);
        let _ = fs::remove_file(&self.log);
        let _ = fs::remove_file(&self.ack);
    }
}

#[cfg(unix)]
fn run_agy_stop_mock(resume: bool) -> Vec<AgentEvent> {
    let home = crate::sys::home_dir();
    let session_id = format!("agy-stop-{}-{}", std::process::id(), if resume { "resume" } else { "new" });
    let brain_session = home.join(".gemini/antigravity-cli/brain").join(&session_id);
    let log = home.join(format!("agy-stop-{}-{resume}.jsonl", std::process::id()));
    let ack = log.with_extension("ack");
    let _cleanup = AgyStopMockCleanup { brain_session: brain_session.clone(), log: log.clone(), ack: ack.clone() };
    let transcript = home.join(".gemini/antigravity-cli/brain").join(&session_id)
        .join(".system_generated/logs/transcript.jsonl");
    if resume {
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{\"step_index\":1,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: old reason\"}\n").unwrap();
    } else {
        let _ = fs::remove_file(&transcript);
    }
    let _ = fs::remove_file(&ack);
    let (tx, rx) = mpsc::channel();
    let mut params = sample_start("/tmp/example");
    params.resume_native_id = resume.then(|| session_id.clone());
    let live = start_live_for_test(
        launch_agy_stop_mock(&session_id, if resume { "resume" } else { "new" }, &log),
        params,
        "/tmp/example".into(),
        agy_profile(),
        tx,
    ).unwrap();
    live.send("prompt").unwrap();
    let mut events = vec![recv_until(&rx, Duration::from_secs(5), |event| matches!(
        event, AgentEvent::Delta { text, .. } if text == "first"
    ))];
    if !resume { fs::write(&ack, "ack").unwrap(); }
    loop {
        let event = rx.recv_timeout(Duration::from_secs(5)).expect("ACP event");
        let done = matches!(event, AgentEvent::TurnCompleted { .. });
        events.push(event);
        if done { break; }
    }
    live.stop().unwrap();
    events
}

#[cfg(unix)]
#[test]
fn agy_stop_hook_watcher_reads_past_a_large_transcript_line() {
    let home = crate::sys::home_dir();
    let session_id = format!("agy-stop-large-{}", std::process::id());
    let brain_session = home.join(".gemini/antigravity-cli/brain").join(&session_id);
    let log = home.join(format!("agy-stop-large-{}.jsonl", std::process::id()));
    let _cleanup = AgyStopMockCleanup {
        brain_session: brain_session.clone(),
        ack: log.with_extension("ack"),
        log,
    };
    let transcript = brain_session.join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let large_content = "x".repeat(2 * 1024 * 1024 + 2048);
    let mut contents = format!("{{\"type\":\"OTHER\",\"content\":\"{large_content}\"}}\n");
    contents.push_str("{\"step_index\":3,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: after large row\"}\n");
    fs::write(&transcript, contents).unwrap();

    let state = agy_stop_test_state(&session_id);
    let (events, rx) = mpsc::channel();
    sync_agy_stop_hook(&mut AgyStopHookWatcher::default(), &Location::Native, &state, &events);
    assert!(matches!(rx.try_recv(), Ok(AgentEvent::Item {
        kind: ItemKind::Hook { event, status: super::super::HookStatus::Blocked, .. },
        text,
        ..
    }) if event == "Stop" && text == "after large row"));
}

#[cfg(unix)]
#[test]
fn agy_stop_hook_is_emitted_when_a_pending_line_is_completed() {
    let home = crate::sys::home_dir();
    let session_id = format!("agy-stop-partial-{}", std::process::id());
    let brain_session = home.join(".gemini/antigravity-cli/brain").join(&session_id);
    let log = home.join(format!("agy-stop-partial-{}.jsonl", std::process::id()));
    let _cleanup = AgyStopMockCleanup {
        brain_session: brain_session.clone(),
        ack: log.with_extension("ack"),
        log,
    };
    let transcript = brain_session.join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(&transcript, "{\"step_index\":5,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: completed later\"").unwrap();

    let state = agy_stop_test_state(&session_id);
    let (events, rx) = mpsc::channel();
    let mut watcher = AgyStopHookWatcher::default();
    sync_agy_stop_hook(&mut watcher, &Location::Native, &state, &events);
    assert!(rx.try_recv().is_err());

    std::io::Write::write_all(
        &mut fs::OpenOptions::new().append(true).open(&transcript).unwrap(),
        b"}\n",
    ).unwrap();
    sync_agy_stop_hook(&mut watcher, &Location::Native, &state, &events);
    assert!(matches!(rx.try_recv(), Ok(AgentEvent::Item {
        kind: ItemKind::Hook { event, status: super::super::HookStatus::Blocked, .. },
        text,
        ..
    }) if event == "Stop" && text == "completed later"));
}

#[cfg(unix)]
#[test]
fn agy_stop_hook_truncate_keeps_seen_steps_but_reads_new_steps() {
    let home = crate::sys::home_dir();
    let session_id = format!("agy-stop-truncate-{}", std::process::id());
    let brain_session = home.join(".gemini/antigravity-cli/brain").join(&session_id);
    let log = home.join(format!("agy-stop-truncate-{}.jsonl", std::process::id()));
    let _cleanup = AgyStopMockCleanup {
        brain_session: brain_session.clone(),
        ack: log.with_extension("ack"),
        log,
    };
    let transcript = brain_session.join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(&transcript, "{\"step_index\":7,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: seen before truncate\"}\n").unwrap();

    let state = agy_stop_test_state(&session_id);
    let (events, rx) = mpsc::channel();
    let mut watcher = AgyStopHookWatcher::default();
    sync_agy_stop_hook(&mut watcher, &Location::Native, &state, &events);
    assert!(matches!(rx.try_recv(), Ok(AgentEvent::Item { text, .. }) if text == "seen before truncate"));

    fs::write(&transcript, "").unwrap();
    sync_agy_stop_hook(&mut watcher, &Location::Native, &state, &events);
    fs::write(&transcript, concat!(
        "{\"step_index\":7,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: replayed step\"}\n",
        "{\"step_index\":8,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Stop hook blocked termination: new step\"}\n"
    )).unwrap();
    sync_agy_stop_hook(&mut watcher, &Location::Native, &state, &events);
    assert!(matches!(rx.try_recv(), Ok(AgentEvent::Item { text, .. }) if text == "new step"));
    assert!(rx.try_recv().is_err());
}

#[cfg(unix)]
#[test]
fn agy_stop_hook_is_emitted_between_message_chunks_and_resume_skips_old_records() {
    let events = run_agy_stop_mock(false);
    let first = events.iter().position(|event| matches!(event, AgentEvent::Delta { text, .. } if text == "first")).unwrap();
    let hook = events.iter().position(|event| matches!(event,
        AgentEvent::Item { kind: ItemKind::Hook { event, status: super::super::HookStatus::Blocked, .. }, text, .. }
            if event == "Stop" && text == "[jev-stop-guard] continue the task")).unwrap();
    let second = events.iter().position(|event| matches!(event, AgentEvent::Delta { text, .. } if text == "second")).unwrap();
    assert!(first < hook && hook < second, "{events:?}");

    let resumed = run_agy_stop_mock(true);
    assert!(!resumed.iter().any(|event| matches!(event,
        AgentEvent::Item { kind: ItemKind::Hook { event, status: super::super::HookStatus::Blocked, .. }, .. } if event == "Stop"
    )), "{resumed:?}");
}

#[test]
fn non_agy_closed_exit_uses_stderr_reason() {
    assert_eq!(acp_exit_message(Some(7), Some("connection reset")), "エージェントが終了（コード 7）：connection reset");
    assert_eq!(acp_exit_message(Some(7), None), "エージェントが終了（コード 7）");
}

#[test]
fn hisyocode_mcp_is_offered_only_to_http_capable_agents() {
    use crate::mcp_selection::{set_hisyocode_endpoint, Endpoint};
    set_hisyocode_endpoint(Some(Endpoint { url: "http://127.0.0.1:1/mcp".into(), supervised_token: "t".into(), full_token: "f".into() }));
    let http = json!({"mcpCapabilities": {"http": true}});
    let params = sample_start("/tmp");
    let server = hisyocode_mcp_server(&http, &params).unwrap();
    assert_eq!(server["name"], "hisyocode");
    assert_eq!(server["headers"][0]["value"], "Bearer t");
    assert!(hisyocode_mcp_server(&json!({}), &params).is_none());
    set_hisyocode_endpoint(None);
    assert!(hisyocode_mcp_server(&http, &params).is_none());
}

fn sample_start(cwd: &str) -> StartParams {
    StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: PathBuf::from(cwd),
        additional_folders: Vec::new(),
        model: None,
        permission_mode: PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: None,
        service_tier: None,
        fork_from_native_id: None,
        effort: None,
        location: Default::default(),
    }
}

fn test_profile(steer: bool) -> AcpProfile {
    fn no_extra(_: &StartParams) -> Vec<String> {
        Vec::new()
    }
    AcpProfile {
        native_instructions: false,
        id: "opencode",
        program: "opencode",
        steer: if steer { AcpSteer::Prompt } else { AcpSteer::None },
        resume_method: Some("session/resume"),
        images: true,
        fork: false,
        rate_limits: false,
        fixed_args: Vec::new(),
        args: no_extra,
    }
}

#[cfg(unix)]
#[test]
fn provider_switch_acp_records_only_the_user_text_and_sends_full_history() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("acp.jsonl");
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(
        launch_mock(false, Some(&log)), sample_start("/tmp/example"), "/tmp/example".into(), test_profile(false), tx,
    ).unwrap();
    let prompt = crate::providers::provider_switch::wrap_handoff_prompt(&"a".repeat(16 * 1024), "続けてください");
    live.send(&prompt).unwrap();
    let event = recv_until(&rx, Duration::from_secs(5), |event| {
        matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, .. })
    });
    assert!(matches!(event, AgentEvent::Item { text, .. } if text == "続けてください"));
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
    let sent = fs::read_to_string(log).unwrap().lines().map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|row| row["method"] == "session/prompt").unwrap();
    assert_eq!(sent["params"]["prompt"][0]["text"], prompt);
    live.stop().unwrap();
}

#[test]
fn acp_image_blocks_follow_the_negotiated_capability() {
    let dir = std::env::temp_dir().join(format!("hisyocode-acp-image-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("shot.png");
    std::fs::write(&path, b"image").unwrap();
    let parts = [PromptPart::Text("色は？".into()), PromptPart::LocalImage { path }];
    assert_eq!(super::acp_blocks(&parts, true).unwrap(), [
        json!({"type": "text", "text": "色は？"}),
        json!({"type": "image", "mimeType": "image/png", "data": "aW1hZ2U="}),
    ]);
    assert_eq!(super::acp_blocks(&parts, false).unwrap_err().to_string(), super::super::IMAGE_UNSUPPORTED);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn resume_response_without_session_id_keeps_requested_id() {
    assert_eq!(super::opened_session_id(&json!({}), Some("s-1")).unwrap(), "s-1");
    assert_eq!(super::opened_session_id(&json!({"sessionId": "new"}), None).unwrap(), "new");
    assert!(super::opened_session_id(&json!({}), None).is_err());
    assert!(super::opened_session_id(&json!(null), Some(" ")).is_err());
}

#[test]
fn relative_cwd_is_rejected() {
    let (tx, _rx) = mpsc::channel();
    let result = AcpAdapter::new(test_profile(false)).start(sample_start("relative/path"), tx);
    match result {
        Err(AgentError::Protocol { message }) => assert!(message.contains("absolute")),
        Ok(_) => panic!("expected protocol error"),
        Err(other) => panic!("{other:?}"),
    }
}

#[test]
fn fork_is_unsupported_without_schema_method() {
    let (tx, _rx) = mpsc::channel();
    let mut params = sample_start("/tmp/example");
    params.fork_from_native_id = Some("sess-1".into());
    let result = AcpAdapter::new(test_profile(false)).start(params, tx);
    match result {
        Err(AgentError::Unsupported { op }) if op == "fork" => {}
        Ok(_) => panic!("expected unsupported fork"),
        Err(other) => panic!("{other:?}"),
    }
    assert!(!test_profile(false).fork);
}

#[test]
fn permission_outcomes_follow_option_kinds() {
    let options = vec![
        json!({"optionId": "once", "kind": "allow_once", "name": "Allow once"}),
        json!({"optionId": "always", "kind": "allow_always", "name": "Always allow"}),
        json!({"optionId": "reject", "kind": "reject_once", "name": "Reject"}),
    ];
    assert_eq!(
        permission_result(&options, ApprovalDecision::Accept).unwrap(),
        json!({ "outcome": { "outcome": "selected", "optionId": "once" } })
    );
    assert_eq!(
        permission_result(&options, ApprovalDecision::AcceptForSession).unwrap(),
        json!({ "outcome": { "outcome": "selected", "optionId": "always" } })
    );
    assert_eq!(
        permission_result(&options, ApprovalDecision::Decline).unwrap(),
        json!({ "outcome": { "outcome": "selected", "optionId": "reject" } })
    );
    assert_eq!(
        permission_result(&options, ApprovalDecision::Cancel).unwrap(),
        json!({ "outcome": { "outcome": "cancelled" } })
    );
}

#[test]
fn replay_keeps_legacy_acp_user_chunks_in_their_own_turns() {
    let mut events = vec![AgentEvent::Started { native_session_id: "acp".into(), model: "model".into() }];
    for turn_id in ["turn-1", "turn-2"] {
        events.push(AgentEvent::TurnStarted { turn_id: turn_id.into() });
        events.push(AgentEvent::Delta {
            turn_id: "acp".into(), item_id: "user".into(),
            stream: DeltaStream::UserMessage, text: "question".into(),
        });
        for text in ["part ", turn_id] {
            events.extend(map_session_update_for_test(&json!({
                "sessionId":"acp","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}
            })));
        }
    }
    let events: Vec<_> = events.into_iter().enumerate().map(|(index, event)| super::super::ThreadEvent {
        thread_id: super::super::ThreadId("h-acp".into()), seq: index as u64 + 1, at_ms: 0, event,
    }).collect();
    let session = crate::event_replay::session_from_events("h-acp", None, &events);
    assert_eq!(session.turns.len(), 2);
    for (index, turn) in session.turns.iter().enumerate() {
        assert!(matches!(&turn.items[..], [
            crate::session::TurnItem::UserMessage { text: prompt },
            crate::session::TurnItem::AssistantMessage { text }
        ] if prompt == "question" && text == &format!("part turn-{}", index + 1)));
    }
}

#[test]
fn separates_thought_and_message_chunks_with_the_same_message_id() {
    for (update, stream, item_id, fallback_id) in [
        ("agent_thought_chunk", DeltaStream::Reasoning, "thought:step-59", "thought"),
        ("agent_message_chunk", DeltaStream::Message, "step-59", "message"),
    ] {
        let mut params = json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": update,
                "messageId": "step-59",
                "content": { "type": "text", "text": "chunk" }
            }
        });
        let expected = |item_id: &str| vec![AgentEvent::Delta {
            turn_id: "sess-1".into(), item_id: item_id.into(), stream, text: "chunk".into(),
        }];
        assert_eq!(map_session_update_for_test(&params), expected(item_id));
        params["update"]["messageId"] = json!("");
        assert_eq!(map_session_update_for_test(&params), expected(fallback_id));
        params["update"].as_object_mut().unwrap().remove("messageId");
        assert_eq!(map_session_update_for_test(&params), expected(fallback_id));
    }
}

#[test]
fn maps_official_session_updates() {
    assert_eq!(map_session_update_for_test(&json!({
        "sessionId": "sess-1",
        "update": {"sessionUpdate":"usage_update", "used":250_000, "size":400_000}
    })), vec![AgentEvent::ContextWindow {
        context: crate::session::ContextWindow {
            used: 250_000, max: Some(400_000), auto_compact_threshold: None,
        },
    }]);
    assert_eq!(map_session_update_for_test(&json!({
        "sessionId": "sess-1",
        "update": {"sessionUpdate":"session_info_update", "_meta":{
            "opencode/compaction":{"status":"completed","messageId":"msg_123","reason":"manual"},
        }}
    })), vec![AgentEvent::ContextCompacted { context: None }]);

    let deltas = map_session_update_for_test(&json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "agent_message_chunk",
            "messageId": "msg-1",
            "content": { "type": "text", "text": "hello" }
        }
    }));
    match &deltas[0] {
        AgentEvent::Delta {
            turn_id,
            item_id,
            stream,
            text,
        } => {
            assert_eq!(turn_id, "sess-1");
            assert_eq!(item_id, "msg-1");
            assert_eq!(*stream, DeltaStream::Message);
            assert_eq!(text, "hello");
        }
        other => panic!("{other:?}"),
    }

    let thought = map_session_update_for_test(&json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "hmm" }
        }
    }));
    match &thought[0] {
        AgentEvent::Delta {
            stream: DeltaStream::Reasoning,
            text,
            ..
        } => assert_eq!(text, "hmm"),
        other => panic!("{other:?}"),
    }

    let tool = map_session_update_for_test(&json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "list files",
            "kind": "execute",
            "status": "pending",
            "rawInput": { "command": "ls" }
        }
    }));
    match &tool[0] {
        AgentEvent::Item {
            kind: ItemKind::Command,
            text,
            phase: ItemPhase::Started,
            item_id,
            ..
        } => {
            assert_eq!(item_id, "call-1");
            assert_eq!(text, "ls");
        }
        other => panic!("{other:?}"),
    }

    let title = map_session_update_for_test(&json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "session_info_update",
            "title": "example"
        }
    }));
    assert_eq!(
        title[0],
        AgentEvent::Title {
            title: "example".into()
        }
    );

    let retry = map_session_update_for_test(&json!({
        "sessionId": "sess-1",
        "update": {
            "sessionUpdate": "session_info_update",
            "_meta": {
                "opencode/retry": {
                    "attempt": 1,
                    "error": { "type": "provider.rate-limit", "message": "Rate limit exceeded" }
                }
            }
        }
    }));
    match &retry[0] {
        AgentEvent::Warning { message } => assert!(message.contains("Rate limit exceeded")),
        other => panic!("{other:?}"),
    }
}

#[cfg(unix)]
fn launch_mock(one_prompt: bool, log: Option<&Path>) -> LaunchSpec {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/acp/mock-acp.py"
    );
    let mut env = Vec::new();
    if one_prompt {
        env.push(("ACP_ONE_PROMPT".into(), "1".into()));
    }
    if let Some(log) = log {
        env.push(("MOCK_LOG".into(), log.to_string_lossy().into()));
    }
    LaunchSpec {
        program: "python3".into(),
        args: vec!["-u".into(), script.to_string()],
        cwd: None,
        env,
    }
}

#[cfg(unix)]
fn launch_steering_mock(mode: &str, log: &Path) -> LaunchSpec {
    let script = r#"
import json, os, sys
log = os.environ['MOCK_LOG']
mode = os.environ['ACP_STEER_MODE']
active = None
def read(): return json.loads(sys.stdin.readline())
def send(value):
    sys.stdout.write(json.dumps({'jsonrpc':'2.0', **value}, separators=(',',':'))+'\n'); sys.stdout.flush()
def ok(msg, result): send({'id':msg['id'], 'result':result})
while True:
    msg = read()
    with open(log, 'a') as f: f.write(json.dumps(msg)+'\n')
    method, params = msg.get('method'), msg.get('params') or {}
    if method == 'initialize': ok(msg, {'protocolVersion':1,'agentCapabilities':{'loadSession':True,'promptCapabilities':{'image':True}},'authMethods':[]})
    elif method == 'session/new': ok(msg, {'sessionId':'sess-steer'})
    elif method == 'session/prompt':
        if active is None: active = msg['id']
        else:
            ok({'id':active}, {'stopReason':'cancelled'})
            ok(msg, {'stopReason':'end_turn'})
            active = None
    elif method == '_session/steering':
        ok(msg, {'outcome':'promptRequired' if mode == 'required' else 'injected'})
        if active is not None:
            ok({'id':active}, {'stopReason':'end_turn'})
            active = None
    elif method == 'session/cancel':
        if active is not None: ok({'id':active}, {'stopReason':'cancelled'}); active = None
    elif method == 'session/close': ok(msg, {})
    elif 'id' in msg: send({'id':msg['id'],'error':{'code':-32601,'message':'method not found'}})
"#;
    LaunchSpec {
        program: "python3".into(),
        args: vec!["-u".into(), "-c".into(), script.into()],
        cwd: None,
        env: vec![
            ("MOCK_LOG".into(), log.to_string_lossy().into()),
            ("ACP_STEER_MODE".into(), mode.into()),
        ],
    }
}

#[cfg(unix)]
fn recv_until(
    rx: &mpsc::Receiver<AgentEvent>,
    timeout: Duration,
    pred: impl Fn(&AgentEvent) -> bool,
) -> AgentEvent {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let event = rx.recv_timeout(left).expect("event");
        if pred(&event) {
            return event;
        }
    }
}

#[cfg(unix)]
#[test]
fn mock_acp_initialize_prompt_and_permission_wire() {
    let dir = std::env::temp_dir().join(format!("hisyocode-acp-mock-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let log = dir.join("rpc.jsonl");
    let (tx, rx) = mpsc::channel();
    let mut params = sample_start("/tmp/example");
    params.initial_prompt = Some("hello".into());
    let live = start_live_for_test(
        launch_mock(true, Some(&log)),
        params,
        "/tmp/example".into(),
        test_profile(false),
        tx,
    )
    .unwrap();
    match recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(e, AgentEvent::Started { .. })
    }) {
        AgentEvent::Started {
            native_session_id,
            ..
        } => assert_eq!(native_session_id, "sess-1"),
        other => panic!("{other:?}"),
    }
    assert_eq!(live.native_session_id().as_deref(), Some("sess-1"));

    let approval = recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(e, AgentEvent::Approval { .. })
    });
    match approval {
        AgentEvent::Approval { request } => {
            assert_eq!(request.id, "perm-1");
            match request.kind {
                ApprovalKind::Command { command, .. } => assert_eq!(command, "ls"),
                other => panic!("{other:?}"),
            }
            let connection = live.connection();
            lock(&connection.state).pending.get_mut(&request.id).unwrap().options
                .retain(|option| option["kind"] == "allow_once");
            assert!(matches!(live.respond(&request.id, ApprovalDecision::Decline),
                Err(AgentError::Protocol { .. })));
            live.respond(&request.id, ApprovalDecision::Accept).unwrap();
        }
        other => panic!("{other:?}"),
    }

    recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(
            e,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
                ..
            }
        )
    });

    assert!(matches!(
        live.steer("side").unwrap_err(),
        AgentError::Unsupported { op } if op == "steer"
    ));

    live.stop().unwrap();
    live.stop().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn acp_permissions_apply_at_start_and_can_change_without_a_new_thread() {
    for (style, method, value_key) in [
        ("config", "session/set_config_option", "value"),
        ("legacy", "session/set_mode", "modeId"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        let log = dir.path().join("wire.jsonl");
        let mut spec = launch_mock(false, Some(&log));
        spec.env.push(("ACP_PERMISSION_STYLE".into(), style.into()));
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start(cwd);
        params.permission_mode = PermissionMode::FullAccess;
        params.initial_prompt = Some("request command permission".into());
        let live = start_live_for_test(spec, params, cwd.into(), test_profile(false), tx).unwrap();

        let expect_no_card = || {
            recv_until(&rx, Duration::from_secs(5), |event| {
                assert!(!matches!(event, AgentEvent::Approval { .. }
                    | AgentEvent::Status { status: RunStatus::WaitingApproval }));
                matches!(event, AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. })
            });
        };
        expect_no_card();
        live.set_permission_mode(&PermissionMode::AutoEdits).unwrap();
        live.send("request read permission").unwrap();
        expect_no_card();
        live.send("request command permission").unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        live.respond("perm-1", ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.set_permission_mode(&PermissionMode::Auto).unwrap();
        live.send("request read permission").unwrap();
        expect_no_card();
        live.send("request command permission").unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        live.respond("perm-1", ApprovalDecision::Accept).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
        live.set_permission_mode(&PermissionMode::Supervised).unwrap();
        live.send("request read permission").unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
        live.set_permission_mode(&PermissionMode::FullAccess).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::ApprovalResolved {
            decision: Some(ApprovalDecision::Accept), ..
        }));
        expect_no_card();
        live.stop().unwrap();

        let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
            .map(|line| serde_json::from_str(line).unwrap()).collect();
        let modes: Vec<_> = wire.iter().filter(|row| row["method"] == method)
            .map(|row| row["params"][value_key].as_str().unwrap()).collect();
        assert_eq!(modes, ["auto", "accept-edits", "auto", "default", "auto"]);
        let replies: Vec<_> = wire.iter().filter(|row| row["id"] == "perm-1")
            .map(|row| row["result"]["outcome"]["optionId"].as_str().unwrap()).collect();
        assert_eq!(replies, ["once", "once", "once", "once", "once", "once"]);
    }
}

#[test]
fn mcp_tool_requests_and_session_keys_follow_the_tool_shape() {
    let mcp = json!({"kind": "execute", "title": "MCP Tool notion-search"});
    assert!(is_mcp_tool_request(&mcp));
    assert!(is_mcp_tool_request(&json!({"title": " MCP Tool notion-search "})));
    assert!(!is_mcp_tool_request(&json!({"title": "MCP Toolbox"})));
    assert!(!is_mcp_tool_request(&json!({
        "kind": "execute", "title": "MCP Tool fake", "rawInput": {"command": "echo hi"}
    })));
    // The measured `agy acp` shell shape is never an MCP tool.
    assert!(!is_mcp_tool_request(&json!({
        "name": "run_command", "kind": "execute", "title": "MCP Tool x",
        "rawInput": {"CommandLine": "rm -rf /tmp/x", "Cwd": "/tmp"}
    })));
    assert!(!is_mcp_tool_request(&json!({"name": "run_command", "title": "MCP Tool x"})));
    assert!(!is_mcp_tool_request(&json!({
        "kind": "execute", "title": "MCP Tool x", "rawInput": {"CommandLine": 123}
    })));
    // A bare "MCP Tool" names no tool, so it is neither MCP nor remembered.
    for title in ["MCP Tool", " MCP Tool "] {
        let bare = json!({"kind": "execute", "title": title});
        assert!(!is_mcp_tool_request(&bare));
        assert_eq!(session_allow_key(&bare, is_mcp_tool_request(&bare)), None);
    }
    assert_eq!(session_allow_key(&mcp, true).as_deref(), Some("mcp:notion-search"));
}

#[test]
fn session_allow_keys_identify_the_target_of_the_operation() {
    let shell = json!({"kind": "execute", "title": "list", "rawInput": {"command": "ls", "cwd": "/a"}});
    assert_eq!(session_allow_key(&shell, false).as_deref(), Some("exec:/a\0ls"));
    let elsewhere = json!({"kind": "execute", "title": "list", "rawInput": {"command": "ls", "cwd": "/b"}});
    assert_ne!(session_allow_key(&shell, false), session_allow_key(&elsewhere, false));
    let agy = json!({"name": "run_command", "kind": "execute", "rawInput": {"CommandLine": "ls", "Cwd": "/a"}});
    assert_eq!(session_allow_key(&agy, false).as_deref(), Some("exec:/a\0ls"));
    assert_eq!(session_allow_key(&json!({"kind": "execute", "title": "list"}), false), None);
    assert_eq!(session_allow_key(&json!({"kind": "execute", "title": "  "}), false), None);

    let edit = json!({"kind": "edit", "title": "Edit", "locations": [{"path": "/b.rs"}, {"path": "/a.rs"}]});
    assert_eq!(session_allow_key(&edit, false).as_deref(), Some("edit:/a.rs\0/b.rs"));
    let other_file = json!({"kind": "edit", "title": "Edit", "locations": [{"path": "/c.rs"}]});
    assert_ne!(session_allow_key(&edit, false), session_allow_key(&other_file, false));
    assert_eq!(session_allow_key(&json!({"kind": "delete", "title": "Delete"}), false), None);
    assert_eq!(session_allow_key(&json!({"kind": "move", "locations": []}), false), None);

    // Requests without an identifiable target are not remembered.
    assert_eq!(session_allow_key(&json!({"kind": "read", "title": "a.txt"}), false), None);
    assert_eq!(session_allow_key(&json!({"kind": "other", "title": "thing"}), false), None);
    assert_eq!(session_allow_key(&json!({"title": "thing"}), false), None);
}

fn exec_key(command: &str, cwd: &str) -> String {
    let tool = json!({
        "name": "run_command",
        "kind": "execute",
        "rawInput": { "CommandLine": command, "Cwd": cwd }
    });
    session_allow_key(&tool, false).unwrap()
}

#[test]
fn session_allow_keys_generalize_safe_scripts_and_subcommands_only() {
    let a = exec_key("python3 /home/u/.agents/skills/codex/scripts/codex-run.py --prompt-file /tmp/a.md --run-id 1", "/repo");
    let b = exec_key("python3 /home/u/.agents/skills/codex/scripts/codex-run.py --prompt-file /tmp/b.md --run-id 2", "/repo");
    assert_eq!(a, b);
    assert!(a.starts_with("exec-prefix:/repo\0python3\0/home/u/.agents/skills/codex/scripts/codex-run.py"));
    assert_ne!(a, exec_key("python3 /home/u/.agents/skills/codex/scripts/codex-run.py --prompt-file /tmp/a.md", "/other"));
    assert_ne!(a, exec_key("python3 /home/u/.agents/skills/codex/scripts/other.py --prompt-file /tmp/a.md", "/repo"));

    let tilde = exec_key("python3 ~/.agents/skills/delegation/scripts/quota-status.py check", "/repo");
    assert!(tilde.starts_with("exec-prefix:/repo\0python3\0~/.agents/skills/delegation/scripts/quota-status.py"));

    assert_eq!(
        exec_key("node /tmp/a.mjs --step 1", "/repo"),
        exec_key("node /tmp/a.mjs --step 2", "/repo"),
    );
    assert_eq!(
        exec_key("bash /tmp/a.sh one", "/repo"),
        exec_key("bash /tmp/a.sh two", "/repo"),
    );

    for exact in [
        "python3 -c 'print(1)'",
        "python3 -m http.server 8000",
        "python3 ../outside.py --flag",
        "bash -c 'echo hi'",
        "python3 /tmp/a.py && rm -rf /tmp/x",
        "python3 /tmp/a.py || true",
        "python3 /tmp/a.py; id",
        "python3 /tmp/a.py | cat",
        "python3 /tmp/a.py > /tmp/out",
        "python3 /tmp/a.py < /tmp/in",
        "python3 /tmp/a.py $(id)",
        "python3 /tmp/a.py `id`",
        "python3 /tmp/a.py $HOME",
        "python3 /tmp/a.py \"$HOME\"",
        "python3 /tmp/a.py\nrm -rf /tmp/x",
        "python3 /tmp/a.py 'unclosed",
        "ENV=1 python3 /tmp/a.py",
        "python3 /tmp/a.py # comment",
    ] {
        let key = exec_key(exact, "/repo");
        assert_eq!(key, format!("exec:/repo\0{exact}"), "must stay exact: {exact}");
    }

    let push1 = exec_key("git -C /tmp/wt1 push origin HEAD:main", "/repo");
    let push2 = exec_key("git -C /tmp/wt2 push origin HEAD:refs/heads/main", "/repo");
    assert_eq!(push1, push2);
    assert_eq!(push1, "exec-prefix:/repo\0git\0push");
    for exact_git in [
        "git push --force",
        "git push -f",
        "git push -fu origin main",
        "git push origin +main",
        "git -c core.sshCommand=evil push",
        "git reset --hard HEAD",
        "git branch -D feat",
    ] {
        assert_eq!(exec_key(exact_git, "/repo"), format!("exec:/repo\0{exact_git}"), "must stay exact: {exact_git}");
    }

    assert_eq!(exec_key("cargo test -p hisyocode-core", "/repo"), "exec-prefix:/repo\0cargo\0test");
    assert_eq!(exec_key("go test ./...", "/repo"), "exec-prefix:/repo\0go\0test");
    assert_eq!(exec_key("npm run lint", "/repo"), "exec-prefix:/repo\0npm\0run\0lint");
    assert_ne!(exec_key("npm run lint", "/repo"), exec_key("npm run build", "/repo"));
    assert_eq!(exec_key("gh pr view 123", "/repo"), "exec-prefix:/repo\0gh\0pr\0view");
    assert_eq!(exec_key("gh pr merge 123", "/repo"), "exec:/repo\0gh pr merge 123");
    assert_eq!(exec_key("ls", "/a"), "exec:/a\0ls");
    assert_eq!(exec_key("rm -rf /tmp/x", "/tmp"), "exec:/tmp\0rm -rf /tmp/x");
}

#[test]
fn approval_from_permission_extracts_auto_review_and_fallback_reasons() {
    let with_detail = approval_from_permission(
        "1".into(),
        "s".into(),
        &json!({
            "_meta": {
                "antigravity": {
                    "autoReview": {
                        "decision": "escalated",
                        "mode": "auto",
                        "trigger": { "type": "unsandboxed_command", "detail": "Command runs outside the terminal sandbox" }
                    }
                }
            }
        }),
        &json!({ "kind": "execute", "title": "Run command" }),
    );
    assert_eq!(with_detail.reason.as_deref(), Some("Command runs outside the terminal sandbox"));

    let tool_trigger_type = approval_from_permission(
        "1".into(),
        "s".into(),
        &json!({}),
        &json!({
            "kind": "execute",
            "title": "Run command",
            "_meta": { "antigravity": { "autoReview": { "decision": "escalated", "trigger": { "type": "outside_workspace" } } } }
        }),
    );
    assert_eq!(tool_trigger_type.reason.as_deref(), Some("outside_workspace"));

    let escalated_only = approval_from_permission(
        "1".into(),
        "s".into(),
        &json!({ "_meta": { "antigravity": { "autoReview": { "decision": "escalated" } } } }),
        &json!({ "kind": "execute", "title": "Run command" }),
    );
    assert_eq!(escalated_only.reason.as_deref(), Some("自動判定で確認が必要になりました"));

    let auto_approved = approval_from_permission(
        "1".into(),
        "s".into(),
        &json!({ "_meta": { "antigravity": { "autoReview": { "decision": "auto_approved" } } } }),
        &json!({ "kind": "execute", "title": "Run command" }),
    );
    assert_eq!(auto_approved.reason, None);

    let fallback_reason = approval_from_permission(
        "1".into(),
        "s".into(),
        &json!({ "reason": "Needs network access" }),
        &json!({ "kind": "execute", "title": "Run command" }),
    );
    assert_eq!(fallback_reason.reason.as_deref(), Some("Needs network access"));

    let empty_reason = approval_from_permission(
        "1".into(),
        "s".into(),
        &json!({ "reason": "   " }),
        &json!({ "kind": "execute", "title": "Run command" }),
    );
    assert_eq!(empty_reason.reason, None);
}
