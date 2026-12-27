use super::*;

#[cfg(unix)]
pub(super) fn launch_mock() -> super::super::super::location::LaunchSpec {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/claude/mock-claude.py"
    );
    super::super::super::location::LaunchSpec {
        program: "python3".into(),
        args: vec!["-u".into(), script.to_string()],
        cwd: None,
        env: Vec::new(),
    }
}

#[cfg(unix)]
pub(super) fn one_prompt_claude(script: &str) -> super::super::super::location::LaunchSpec {
    super::super::super::location::LaunchSpec {
        program: "python3".into(),
        args: vec!["-u".into(), "-c".into(), script.into()],
        cwd: None,
        env: Vec::new(),
    }
}

#[cfg(unix)]
pub(super) fn recv_until(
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

/// 作業中の追送を Claude 2.1.331 と同じ順で返す偽物（実物の stream-json で確かめた順）。
/// 1 通目で道具を 1 回使い、その途中で届いた 2 通目を同じターンに取り込む
/// （`command_lifecycle` started が result より前に来る）。止められたら、まだ取り込んでいない分は
/// `cancel_queued` に従って残すか捨てる。
#[cfg(unix)]
fn follow_up_claude(log: &std::path::Path, mode: &str) -> super::super::super::location::LaunchSpec {
    let script = r#"
import json, sys, time
log = open(sys.argv[1], "a"); mode = sys.argv[2]
def out(o): print(json.dumps(o), flush=True)
def life(u, st): out({"type": "command_lifecycle", "command_uuid": u, "state": st})
def read():
    line = sys.stdin.readline(); log.write(line); log.flush(); return json.loads(line)
first = read()
if mode != "legacy-interrupt":
    life(first["uuid"], "queued"); life(first["uuid"], "started")
out({"type": "system", "subtype": "init", "session_id": "s-1", "model": "m", "permissionMode": "default", "cwd": "/tmp"})
if mode == "absorb":
    out({"type": "assistant", "session_id": "s-1", "message": {"id": "a1", "role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "/tmp/x"}}]}})
    second = read(); life(second["uuid"], "queued")
    out({"type": "user", "session_id": "s-1", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "x"}]}})
    life(second["uuid"], "started")
    out({"type": "assistant", "session_id": "s-1", "message": {"id": "a2", "role": "assistant", "content": [{"type": "text", "text": "both answered"}]}})
    life(second["uuid"], "completed")
    out({"type": "result", "subtype": "success", "session_id": "s-1", "is_error": False, "user_message_uuids": [first["uuid"], second["uuid"]]})
    life(first["uuid"], "completed")
elif mode == "detach":
    out({"type": "assistant", "session_id": "s-1", "message": {"id": "a1", "role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "sleep 40"}}]}})
    out({"type": "system", "subtype": "task_started", "task_id": "task1", "tool_use_id": "t1", "task_type": "local_bash", "is_backgrounded": False})
    second = read(); life(second["uuid"], "queued")
    control = read()
    assert control["request"]["subtype"] == "background_tasks" and control["request"]["tool_use_id"] == "t1"
    out({"type": "system", "subtype": "task_updated", "task_id": "task1", "patch": {"is_backgrounded": True}})
    out({"type": "user", "session_id": "s-1", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "moved to background"}]}})
    life(second["uuid"], "started")
    out({"type": "assistant", "session_id": "s-1", "message": {"id": "a2", "role": "assistant", "content": [{"type": "text", "text": "both answered"}]}})
    life(second["uuid"], "completed")
    out({"type": "result", "subtype": "success", "session_id": "s-1", "is_error": False, "user_message_uuids": [first["uuid"], second["uuid"]]})
    life(first["uuid"], "completed")
else:
    out({"type": "stream_event", "session_id": "s-1", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "long"}}})
    second = read()
    if mode != "legacy-interrupt": life(second["uuid"], "queued")
    interrupt = read()
    keep = not interrupt["request"].get("cancel_queued", True)
    out({"type": "control_response", "response": {"subtype": "success", "request_id": interrupt["request_id"], "response": {"still_queued": [second["uuid"]] if keep else [], "cancelled": [] if keep else [second["uuid"]]}}})
    if not keep: life(second["uuid"], "cancelled")
    out({"type": "result", "subtype": "error_during_execution", "session_id": "s-1", "is_error": True, "terminal_reason": "aborted_streaming"})
    life(first["uuid"], "cancelled")
    if keep:
        life(second["uuid"], "started")
        out({"type": "assistant", "session_id": "s-1", "message": {"id": "a3", "role": "assistant", "content": [{"type": "text", "text": "second answered"}]}})
        out({"type": "result", "subtype": "success", "session_id": "s-1", "is_error": False})
time.sleep(30)
"#;
    super::super::super::location::LaunchSpec {
        program: "python3".into(),
        args: vec!["-u".into(), "-c".into(), script.into(), log.to_string_lossy().into_owned(), mode.into()],
        cwd: None,
        env: Vec::new(),
    }
}

/// 届いたイベントを、次の Idle まで集める。
#[cfg(unix)]
fn until_idle(rx: &mpsc::Receiver<AgentEvent>, turns: usize) -> Vec<AgentEvent> {
    let mut seen = Vec::new();
    let mut completed = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
        if matches!(event, AgentEvent::TurnCompleted { .. }) {
            completed += 1;
        }
        let idle = matches!(event, AgentEvent::Status { status: RunStatus::Idle });
        seen.push(event);
        if idle && completed >= turns {
            break;
        }
    }
    seen
}

#[cfg(unix)]
fn user_texts(events: &[AgentEvent]) -> Vec<(usize, String)> {
    events.iter().enumerate().filter_map(|(at, event)| match event {
        AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } => Some((at, text.clone())),
        _ => None,
    }).collect()
}

#[cfg(unix)]
#[test]
fn authentication_failure_names_the_selected_or_default_account_and_closes_the_turn() {
    let script = r#"
import json, sys
sys.stdin.readline()
def out(o): print(json.dumps(o), flush=True)
out({"type":"assistant","error":"authentication_failed","message":{"model":"<synthetic>","content":[{"type":"text","text":"Not logged in · Please run /login"}]}})
out({"type":"result","subtype":"success","is_error":True,"terminal_reason":"api_error","result":"Not logged in · Please run /login"})
"#;
    for (profile, expected) in [
        (Some("new-claude"), "Claude のアカウント「new-claude」でログインできませんでした"),
        (None, "Claude の既定のアカウントでログインできませんでした"),
    ] {
        let (tx, rx) = mpsc::channel();
        let mut params = sample_start("/tmp/example");
        params.account_profile = profile.map(str::to_owned);
        let live = start_live_for_test(one_prompt_claude(script), params, tx).unwrap();
        live.send("本文").unwrap();
        let events = until_idle(&rx, 1);
        assert!(events.iter().any(|event| matches!(event,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { message }, .. }
                if message.contains(expected))));
        assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })), "{events:?}");
        assert!(user_texts(&events).iter().any(|(_, text)| text == "本文"), "{events:?}");
        let _ = live.stop();
    }
}

#[cfg(unix)]
#[test]
fn result_error_before_init_publishes_and_closes_the_turn() {
    let script = r#"
import json, sys
sys.stdin.readline()
print(json.dumps({"type":"result","subtype":"api_error","is_error":True,"result":"rejected"}), flush=True)
"#;
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(one_prompt_claude(script), sample_start("/tmp/example"), tx).unwrap();
    live.send("本文").unwrap();
    let events = until_idle(&rx, 1);
    assert!(user_texts(&events).iter().any(|(_, text)| text == "本文"), "{events:?}");
    assert!(events.iter().any(|event| matches!(event, AgentEvent::TurnCompleted {
        outcome: TurnOutcome::Failed { message }, .. } if message == "rejected")), "{events:?}");
    assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })), "{events:?}");
    let _ = live.stop();
}

#[cfg(unix)]
#[test]
fn unexpected_exit_publishes_and_fails_the_open_turn() {
    let script = "import sys\nsys.stdin.readline()\n";
    let (tx, rx) = mpsc::channel();
    let mut params = sample_start("/tmp/example");
    params.account_profile = Some("work".into());
    let live = start_live_for_test(one_prompt_claude(script), params, tx).unwrap();
    live.send("本文").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    let mut exited = false;
    while std::time::Instant::now() < deadline {
        let event = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).expect("event");
        exited = matches!(event, AgentEvent::Exited { .. });
        events.push(event);
        if exited { break; }
    }
    assert!(user_texts(&events).iter().any(|(_, text)| text == "本文"), "{events:?}");
    assert!(events.iter().any(|event| matches!(event, AgentEvent::TurnCompleted {
        outcome: TurnOutcome::Failed { message }, .. }
        if message.contains("Claude（アカウント「work」）が途中で終了しました"))), "{events:?}");
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Error {
        message, fatal: true
    } if message.contains("Claude（アカウント「work」）が途中で終了しました"))), "{events:?}");
    assert!(exited, "{events:?}");
    let _ = live.stop();
}

#[cfg(unix)]
#[test]
fn finished_claude_removes_its_mcp_config_while_the_thread_stays_listed() {
    let config = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    let path = config.to_path_buf();
    let (tx, rx) = mpsc::channel();
    let proc = ChildProc::spawn(&one_prompt_claude("import sys\nsys.stdin.readline()\n")).unwrap();
    let live = start_live(proc, sample_start("/tmp/example"), tx, None, Some(config), true, None).unwrap();
    assert!(path.exists());
    live.send("本文").unwrap();
    while rx.recv_timeout(Duration::from_secs(5)).is_ok_and(|event| !matches!(event, AgentEvent::Exited { .. })) {}
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while path.exists() && std::time::Instant::now() < deadline { thread::sleep(Duration::from_millis(10)); }
    assert!(!path.exists());
    drop(live);
}

#[cfg(unix)]
#[test]
fn unexpected_exit_names_the_default_account() {
    let script = "import sys\nsys.stdin.readline()\n";
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(one_prompt_claude(script), sample_start("/tmp/example"), tx).unwrap();
    live.send("本文").unwrap();
    let event = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted {
        outcome: TurnOutcome::Failed { message }, .. }
        if message.contains("Claude（既定のアカウント）が途中で終了しました")));
    assert!(matches!(event, AgentEvent::TurnCompleted { .. }), "{event:?}");
    let _ = live.stop();
}

#[cfg(unix)]
#[test]
fn result_uuid_absorbs_a_queued_message_into_the_current_turn() {
    let script = r#"
import json, sys
def read(): return json.loads(sys.stdin.readline())
def out(o): print(json.dumps(o), flush=True)
first = read()
out({"type":"system","subtype":"init","session_id":"s1","model":"m"})
second = read()
out({"type":"result","subtype":"success","is_error":False,"user_message_uuids":[second["uuid"]]})
"#;
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(one_prompt_claude(script), sample_start("/tmp/example"), tx).unwrap();
    live.send("first").unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Started { .. }));
    live.send("second").unwrap();
    let events = until_idle(&rx, 1);
    let second = user_texts(&events).iter().find(|(_, text)| text == "second").map(|(index, _)| *index).expect("second prompt");
    let completed = events.iter().position(|event| matches!(event, AgentEvent::TurnCompleted { .. })).unwrap();
    assert!(second < completed, "{events:?}");
    assert!(!events[completed..].iter().any(|event| matches!(event, AgentEvent::TurnStarted { .. })), "{events:?}");
    assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })), "{events:?}");
    let _ = live.stop();
}

/// 作業中に送った文は、Claude が取り込んだ所（返信より前）に出て、ターンが終われば止まる。
/// 修正前は result まで出さず返信の下に出たうえ、来ない result を待って実行中のまま残った。
#[cfg(unix)]
#[test]
fn a_follow_up_taken_into_the_running_turn_shows_before_its_answer_and_does_not_stick() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(follow_up_claude(&log, "absorb"), sample_start("/tmp/example"), tx).unwrap();
    live.send("first").unwrap();
    recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::Item { kind: ItemKind::UserMessage, .. }));
    let send_id = uuid::Uuid::new_v4().to_string();
    let image = dir.path().join("prompt.png");
    fs::write(&image, b"image").unwrap();
    live.send_prompt_with_options(
        &[
            super::super::super::PromptPart::Text("follow-up".into()),
            super::super::super::PromptPart::LocalImage { path: image.clone() },
        ],
        &super::super::super::TurnOptions { send_id: Some(send_id.clone()), ..Default::default() },
    ).unwrap();
    let events = until_idle(&rx, 1);
    let users = user_texts(&events);
    let follow = users.iter().find(|(_, text)| text == "follow-up").expect("follow-up shown");
    let answer = events.iter().position(|e| matches!(e, AgentEvent::Item { kind: ItemKind::AgentMessage, text, .. } if text.contains("both answered"))).expect("answer");
    let completed = events.iter().position(|e| matches!(e, AgentEvent::TurnCompleted { .. })).unwrap();
    assert!(follow.0 < answer && answer < completed, "{events:?}");
    assert!(matches!(&events[follow.0 - 1], AgentEvent::Attachment { path } if path == &image));
    assert_eq!(events.iter().filter(|event| matches!(event, AgentEvent::Attachment { .. })).count(), 1);
    assert!(matches!(&events[follow.0], AgentEvent::Item { item_id, .. }
        if item_id == &format!("hisyocode-send:{send_id}")));
    assert!(!events[completed..].iter().any(|e| matches!(e, AgentEvent::TurnStarted { .. })), "{events:?}");
    assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })), "{events:?}");
    let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(wire[1]["uuid"], json!(send_id));
    assert!(!wire.iter().any(|line| line.pointer("/request/subtype").and_then(Value::as_str) == Some("background_tasks")));
    let _ = live.stop();
}

#[cfg(unix)]
#[test]
fn follow_up_backgrounds_a_running_foreground_tool_before_cli_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(follow_up_claude(&log, "detach"), sample_start("/tmp/example"), tx).unwrap();
    live.send("first").unwrap();
    recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::Item { kind: ItemKind::UserMessage, .. }));
    live.send("follow-up").unwrap();
    let events = until_idle(&rx, 1);
    assert!(user_texts(&events).iter().any(|(_, text)| text == "follow-up"));
    let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let request = wire.iter().find(|line| line.pointer("/request/subtype").and_then(Value::as_str) == Some("background_tasks")).expect("background request");
    assert_eq!(request.pointer("/request/tool_use_id").and_then(Value::as_str), Some("t1"));
    let _ = live.stop();
}

/// 取り込まれる前に止めても、追送は捨てずに次のターンで送る（中断してから送る）。
#[cfg(unix)]
#[test]
fn interrupting_keeps_a_waiting_follow_up_and_runs_it_next() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(follow_up_claude(&log, "interrupt"), sample_start("/tmp/example"), tx).unwrap();
    live.send("first").unwrap();
    recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::Delta { .. }));
    live.send("follow-up").unwrap();
    // queued の報告が届いてから止める。
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while fs::read_to_string(&log).unwrap().lines().count() < 2 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    live.interrupt().unwrap();
    let events = until_idle(&rx, 2);
    let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(wire[2]["request"]["cancel_queued"], json!(false), "{wire:?}");
    let users = user_texts(&events);
    assert!(users.iter().any(|(_, text)| text == "follow-up"), "{events:?}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Item { kind: ItemKind::AgentMessage, text, .. } if text.contains("second answered"))), "{events:?}");
    assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })), "{events:?}");
    let _ = live.stop();
}

/// 背景の作業の通知へ Claude が自分で答えている間に送った文は、開いたターンになっていても、まだ取り込まれていない。
#[test]
fn a_prompt_waiting_behind_a_notification_reply_is_undelivered_until_claude_takes_it() {
    let (_, state) = replay(r#"{"type":"system","subtype":"init","session_id":"session"}"#);
    let prompt = super::super::super::SentPrompt { text: "依頼".into(), images: Vec::new(), send_id: Some("send".into()) };
    let open = |state: &mut LiveState| {
        state.lifecycle = true;
        state.turn = Some(SubmittedTurn { id: "turn".into(), prompt: prompt.clone(), uuid: "send".into(), taken: false });
    };
    open(&mut lock(&state));
    let (tx, rx) = mpsc::channel();
    let feed = |line: &str| replay_line(&serde_json::from_str(line).unwrap(), &state, &tx);
    feed(r#"{"type":"command_lifecycle","command_uuid":"send","state":"queued"}"#);
    feed(r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1,"origin":{"kind":"task-notification"}}"#);
    // 通知への返事のターンは閉じ、依頼は次のターンで待ち続ける。
    let next = lock(&state).turn.as_ref().unwrap().id.clone();
    assert_ne!(next, "turn");
    assert!(matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [
        AgentEvent::TurnCompleted { turn_id: closed, .. }, AgentEvent::TurnStarted { turn_id: opened },
        AgentEvent::Status { status: RunStatus::Running },
    ] if closed == "turn" && *opened == next));
    // 発言は会話に出ているので、送り直しは別の発言として記録する。
    let waiting = lock(&state).take_undelivered();
    assert_eq!(waiting.into_iter().map(|turn| turn.prompt).collect::<Vec<_>>(),
        [super::super::super::SentPrompt { send_id: None, ..prompt.clone() }]);

    open(&mut lock(&state));
    feed(r#"{"type":"command_lifecycle","command_uuid":"send","state":"started"}"#);
    assert!(lock(&state).take_undelivered().is_empty());
    feed(r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1}"#);
    assert!(rx.try_iter().any(|event| matches!(event, AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "turn")));
}

/// 取り込みを待っている追送がある状態の Claude。`follow_up_claude` は 2 通目の後の中断を待ち続ける。
#[cfg(unix)]
fn claude_with_a_waiting_follow_up(dir: &std::path::Path) -> (Box<dyn Live>, mpsc::Receiver<AgentEvent>, super::super::super::SentPrompt) {
    let log = dir.join("stdin.jsonl");
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(follow_up_claude(&log, "interrupt"), sample_start("/tmp/example"), tx).unwrap();
    live.send("first").unwrap();
    recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::Delta { .. }));
    let image = dir.join("follow-up.png");
    fs::write(&image, b"image").unwrap();
    let prompt = super::super::super::SentPrompt {
        text: "follow-up".into(), images: vec![image.clone()], send_id: Some(uuid::Uuid::new_v4().to_string()),
    };
    live.send_prompt_with_options(
        &[
            super::super::super::PromptPart::Text(prompt.text.clone()),
            super::super::super::PromptPart::LocalImage { path: image },
        ],
        &super::super::super::TurnOptions { send_id: prompt.send_id.clone(), ..Default::default() },
    ).unwrap();
    (live, rx, prompt)
}

#[cfg(unix)]
#[test]
fn stopping_records_a_waiting_follow_up_as_undelivered() {
    let dir = tempfile::tempdir().unwrap();
    let (live, rx, prompt) = claude_with_a_waiting_follow_up(dir.path());
    live.stop().unwrap();
    let events: Vec<_> = rx.iter().take_while(|event| !matches!(event, AgentEvent::Exited { .. })).collect();
    let item_id = format!("hisyocode-send:{}", prompt.send_id.unwrap());
    let shown = events.iter().position(|event| matches!(event,
        AgentEvent::Item { item_id: actual, text, .. } if *actual == item_id && text == "follow-up"
    )).expect("the waiting prompt stays in the transcript");
    assert_eq!(events[shown - 1], AgentEvent::Attachment { path: prompt.images[0].clone() });
    assert!(matches!(&events[shown + 1], AgentEvent::Error { message, fatal: false } if message.contains("届いていません")), "{events:?}");
    // プロジェクトの報告は、追送の失敗を仕事の結果として読まない。
    assert!(!events.iter().any(|event| matches!(event, AgentEvent::TurnStarted { .. } | AgentEvent::TurnCompleted { .. })), "{events:?}");
    assert!(live.take_undelivered().is_empty());
}

#[cfg(unix)]
#[test]
fn stopping_for_an_account_change_hands_back_a_waiting_follow_up() {
    let dir = tempfile::tempdir().unwrap();
    let (live, rx, prompt) = claude_with_a_waiting_follow_up(dir.path());
    live.stop_keeping_undelivered().unwrap();
    let events: Vec<_> = rx.iter().take_while(|event| !matches!(event, AgentEvent::Exited { .. })).collect();
    assert!(user_texts(&events).is_empty(), "{events:?}");
    assert_eq!(live.take_undelivered(), [prompt]);
    assert!(live.take_undelivered().is_empty());
}

#[cfg(unix)]
#[test]
fn interrupting_legacy_claude_records_a_cancelled_follow_up() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(follow_up_claude(&log, "legacy-interrupt"), sample_start("/tmp/example"), tx).unwrap();
    live.send("first").unwrap();
    recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::Delta { .. }));
    let id = uuid::Uuid::new_v4().to_string();
    live.send_prompt_with_options(
        &[super::super::super::PromptPart::Text("follow-up".into())],
        &super::super::super::TurnOptions { send_id: Some(id.clone()), ..Default::default() },
    ).unwrap();
    live.interrupt().unwrap();
    let events = until_idle(&rx, 2);
    let item_id = format!("hisyocode-send:{id}");
    let turn = events.iter().find_map(|e| match e {
        AgentEvent::Item { item_id: actual, turn_id, kind: ItemKind::UserMessage, .. }
            if actual == &item_id => Some(turn_id),
        _ => None,
    }).expect("cancelled message remains in the transcript");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted {
        turn_id, outcome: TurnOutcome::Failed { message },
    } if turn_id == turn && message.contains("取り消しました"))), "{events:?}");
    let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(wire[2]["request"]["cancel_queued"], json!(true));
    let _ = live.stop();
}

/// SessionStart フックが終わるまで stdin を読まない Claude の代わり。読んだ行は記録する。
#[cfg(unix)]
fn slow_startup_claude(log: &std::path::Path) -> super::super::super::location::LaunchSpec {
    let script = r#"
import json, sys, time
time.sleep(3.6)
log = open(sys.argv[1], "a")
for line in sys.stdin:
    msg = json.loads(line)
    log.write(line); log.flush()
    if msg.get("type") == "control_request":
        print(json.dumps({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"], "response": {}}}), flush=True)
    elif msg.get("type") == "user":
        print(json.dumps({"type": "system", "subtype": "init", "session_id": "slow-1", "model": "claude-test", "permissionMode": "default", "cwd": "/tmp"}), flush=True)
        print(json.dumps({"type": "assistant", "session_id": "slow-1", "message": {"id": "m1", "role": "assistant", "content": [{"type": "text", "text": "ok"}]}}), flush=True)
        print(json.dumps({"type": "result", "subtype": "success", "session_id": "slow-1", "is_error": False}), flush=True)
"#;
    super::super::super::location::LaunchSpec {
        program: "python3".into(),
        args: vec!["-u".into(), "-c".into(), script.into(), log.to_string_lossy().into_owned()],
        cwd: None,
        env: Vec::new(),
    }
}

/// 原因の再現: 起動直後に承認方法を送ると、フックが終わるまで返事がなく 3 秒で失敗する。
#[cfg(unix)]
#[test]
fn a_permission_change_right_after_launch_times_out_while_startup_hooks_run() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let (tx, _rx) = mpsc::channel();
    let live = start_live_for_test(slow_startup_claude(&log), sample_start("/tmp/example"), tx).unwrap();
    let error = live.send_prompt_with_options(
        &[super::super::super::PromptPart::Text("hello".into())],
        &super::super::super::TurnOptions { permission_mode: Some(PermissionMode::AutoEdits), ..Default::default() },
    ).unwrap_err();
    assert!(error.to_string().contains("応答がありません"), "{error}");
    let _ = live.stop();
}

/// 修正の確認: 承認方法を送らずに本文だけ渡せば、フックが終わったあとに会話 ID と返信が届く。
#[cfg(unix)]
#[test]
fn the_first_prompt_reaches_claude_after_slow_startup_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(slow_startup_claude(&log), sample_start("/tmp/example"), tx).unwrap();
    live.send("hello").unwrap();
    let started = recv_until(&rx, Duration::from_secs(10), |e| matches!(e, AgentEvent::Started { .. }));
    assert!(matches!(started, AgentEvent::Started { native_session_id, .. } if native_session_id == "slow-1"));
    recv_until(&rx, Duration::from_secs(5), |e| matches!(e, AgentEvent::TurnCompleted { .. }));
    assert_eq!(live.native_session_id().as_deref(), Some("slow-1"));
    let sent: Vec<Value> = fs::read_to_string(&log).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).filter(|v: &Value| !matches!(v["request"]["subtype"].as_str(), Some("get_usage" | "initialize" | "get_context_usage"))).collect();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["type"], "user");
    let _ = live.stop();
}

#[cfg(unix)]
#[test]
fn permission_ack_is_applied_before_the_following_status_and_reply_consumer() {
    let (_, state) = replay("");
    let proc = Arc::new(ChildProc::spawn(&one_prompt_claude("import sys\nsys.stdin.read()\n")).unwrap());
    let (events, _rx) = mpsc::channel();
    let (reply, result) = mpsc::channel();
    {
        let mut st = lock(&state);
        st.permission = Some("bypassPermissions");
        st.base_permission = "bypassPermissions";
        st.permission_restored = true;
        st.control_replies.insert("hisyocode-1".into(), ControlReply {
            reply: Some(reply),
            on_success: Some(ControlEffect::SetPermission {
                wire: "default", base_permission: "default", planning: false,
            }),
        });
    }
    let success = json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": "hisyocode-1", "response": {},
    }});
    handle_line(&success, &proc, &state, &events);
    assert_eq!(lock(&state).permission, Some("default"));
    handle_line(&json!({
        "type": "system", "subtype": "status", "permissionMode": "bypassPermissions",
    }), &proc, &state, &events);
    assert_eq!(result.try_recv().unwrap().unwrap(), json!({}));
    handle_line(&success, &proc, &state, &events);
    assert_eq!(lock(&state).permission, None);
    assert_eq!(lock(&state).base_permission, "default");
    proc.stop(Duration::from_millis(500)).unwrap();
}

#[cfg(unix)]
#[test]
fn plain_send_reapplies_permission_after_timeout_and_cli_mode_changes() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let script = r#"
import json, sys

def send(message):
    print(json.dumps(message), flush=True)

with open(sys.argv[1], "w") as log:
    permission_requests = 0
    for line in sys.stdin:
        message = json.loads(line)
        is_control = message["type"] == "control_request"
        if is_control and message["request"]["subtype"] in ("get_usage", "initialize", "get_context_usage"):
            continue
        log.write(line)
        log.flush()
        if is_control:
            request = message["request"]
            if request["subtype"] == "set_permission_mode":
                permission_requests += 1
                if permission_requests == 1:
                    continue
            send({"type": "control_response", "response": {
                "subtype": "success", "request_id": message["request_id"], "response": {}}})
            if permission_requests == 2:
                send({"type": "system", "subtype": "status", "permissionMode": "bypassPermissions"})
        elif message["type"] == "user":
            text = message["message"]["content"][0]["text"]
            if text == "hello":
                send({"type": "system", "subtype": "init", "session_id": "permission-reapply", "permissionMode": "default"})
            elif text == "after status":
                send({"type": "system", "subtype": "init", "session_id": "permission-reapply", "permissionMode": "plan"})
            send({"type": "result", "subtype": "success", "session_id": "permission-reapply"})
"#;
    let mut launch = one_prompt_claude(script);
    launch.args.push(log.to_string_lossy().into_owned());
    let (tx, rx) = mpsc::channel();
    let mut params = sample_start(dir.path().to_str().unwrap());
    params.permission_mode = PermissionMode::FullAccess;
    let live = start_live_for_test(launch, params, tx).unwrap();
    assert!(matches!(live.set_permission_mode(&PermissionMode::Supervised),
        Err(AgentError::Io { ref message }) if message.contains("timed out")));
    for text in ["hello", "after status", "after init"] {
        live.send(text).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    }
    live.stop().unwrap();

    let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|line| {
        let mut message: Value = serde_json::from_str(line).unwrap();
        if let Some(request) = message.get_mut("request") {
            return request.take();
        }
        message.as_object_mut().unwrap().remove("uuid");
        message
    }).collect();
    let supervised = json!({"subtype": "set_permission_mode", "mode": "default"});
    assert_eq!(wire, [
        supervised.clone(),
        supervised.clone(),
        user_message("hello"),
        supervised.clone(),
        user_message("after status"),
        supervised,
        user_message("after init"),
    ]);
}

#[cfg(unix)]
#[test]
fn rejected_permission_resync_allows_prompts_and_explicit_changes() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let script = r#"
import json, sys

def send(message):
    print(json.dumps(message), flush=True)

status = {"type": "system", "subtype": "status", "permissionMode": "default"}
send(status)
send({"type": "system", "subtype": "init", "session_id": "permission-resync", "permissionMode": "default"})
with open(sys.argv[1], "w") as log:
    for line in sys.stdin:
        message = json.loads(line)
        if message["type"] == "control_request":
            request = message["request"]
            if request["subtype"] != "set_permission_mode":
                continue
            mode = request["mode"]
            print("mode", mode, file=log, flush=True)
            send({"type": "control_response", "response": {
                "subtype": "error" if mode == "auto" else "success", "request_id": message["request_id"],
                "error": "auto mode unavailable", "response": {}}})
        elif message["type"] == "user":
            print("user", message["message"]["content"][0]["text"], file=log, flush=True)
            send(status)
            send({"type": "result", "subtype": "success", "session_id": "permission-resync"})
"#;
    let mut launch = one_prompt_claude(script);
    launch.args.push(log.to_string_lossy().into_owned());
    let mut params = sample_start(dir.path().to_str().unwrap());
    params.permission_mode = PermissionMode::Auto;
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(launch, params, tx).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Started { .. }));
    let wait_turn = || {
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    };
    for prompt in ["hello", "hello 2"] {
        live.send(prompt).unwrap();
        wait_turn();
    }
    live.send_prompt(&[super::super::super::PromptPart::Text("implicit options".into())]).unwrap();
    wait_turn();
    assert!(matches!(live.set_permission_mode(&PermissionMode::Auto), Err(AgentError::Rejected { .. })));
    live.set_permission_mode(&PermissionMode::Supervised).unwrap();
    live.stop().unwrap();

    let wire = fs::read_to_string(&log).unwrap();
    assert_eq!(wire.lines().collect::<Vec<_>>(), [
        "mode auto", // Status-driven restore.
        "mode auto", // First prompt's resync.
        "user hello",
        "user hello 2",
        "user implicit options",
        "mode auto", // Explicit mode selection.
        "mode default",
    ]);
}

#[test]
fn cli_model_change_invalidates_the_requested_model_after_initial_resolution() {
    let (_, state) = replay("");
    {
        let mut st = lock(&state);
        st.requested_model = Some("opus".into());
        st.effort = Some("medium".into());
        st.ultracode_applied = Some(false);
    }
    let (events, _rx) = mpsc::channel();

    let init = |model| handle_system(&json!({
        "type": "system", "subtype": "init", "session_id": "model-change", "model": model,
    }), &state, &events);
    for model in ["claude-opus-4-6[1m]", "claude-opus-4-6[1m]", ""] {
        init(model);
        let st = lock(&state);
        assert_eq!(st.requested_model.as_deref(), Some("opus"));
        assert_eq!(st.resolved_model.as_deref(), Some("claude-opus-4-6[1m]"));
        assert_eq!(st.effort.as_deref(), Some("medium"));
        assert_eq!(st.ultracode_applied, Some(false));
    }
    init("claude-sonnet-4-6");
    let st = lock(&state);
    assert_eq!(st.requested_model, None);
    assert_eq!(st.resolved_model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(st.effort, None);
    assert_eq!(st.ultracode_applied, None);
}

#[cfg(unix)]
#[test]
fn claude_plan_exit_preserves_markdown_and_restores_the_work_permission() {
    check_plan_exit(false);
}

#[cfg(unix)]
#[test]
fn claude_plan_exit_accept_succeeds_when_restoring_permission_is_rejected() {
    check_plan_exit(true);
}

#[cfg(unix)]
fn check_plan_exit(reject_restore: bool) {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("plan-wire.jsonl");
    let script = r##"
import json, sys

def send(message):
    print(json.dumps(message), flush=True)

with open(sys.argv[1], "w") as log:
    for line in sys.stdin:
        msg = json.loads(line)
        log.write(line); log.flush()
        if msg["type"] == "control_request":
            rejected = sys.argv[2] == "true" and msg["request"].get("mode") == "acceptEdits"
            send({"type": "control_response", "response": {
                "subtype": "error" if rejected else "success", "request_id": msg["request_id"],
                "error": "test rejection" if rejected else None, "response": {}}})
        elif msg["type"] == "user":
            send({"type": "system", "subtype": "init", "session_id": "plan-1", "model": "claude-test"})
            send({"type": "system", "subtype": "status", "permissionMode": "default"})
            send({"type": "control_request", "request_id": "exit-plan", "request": {
                "subtype": "can_use_tool", "tool_name": "ExitPlanMode",
                "input": {"plan": "# Plan\n\n- " + "x" * 9000}}})
        elif msg["type"] == "control_response":
            send({"type": "system", "subtype": "status", "permissionMode": "default"})
            send({"type": "result", "subtype": "success", "session_id": "plan-1", "is_error": False})
"##;
    let launch = super::super::super::location::LaunchSpec {
        program: "python3".into(),
        args: vec!["-u".into(), "-c".into(), script.into(), log.to_string_lossy().into_owned(), reject_restore.to_string()],
        cwd: None, env: Vec::new(),
    };
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(launch, sample_start("/tmp/example"), tx).unwrap();
    live.send_prompt_with_options(&[super::super::super::PromptPart::Text("plan this".into())], &super::super::super::TurnOptions {
        plan_mode: Some(true), ..Default::default()
    }).unwrap();
    let approval = recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Approval { .. }));
    let AgentEvent::Approval { request } = approval else { unreachable!() };
    assert!(crate::session::plan_doc::is_exit_plan(&request));
    assert_eq!(request.detail.unwrap(), format!("# Plan\n\n- {}", "x".repeat(9000)));
    live.set_permission_mode(&PermissionMode::AutoEdits).unwrap();
    live.respond(&request.id, ApprovalDecision::Accept).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event,
        AgentEvent::ApprovalResolved { approval_id, decision: Some(ApprovalDecision::Accept) }
            if approval_id == &request.id));
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    live.stop().unwrap();

    let wire: Vec<Value> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|v: &Value| !matches!(v["request"]["subtype"].as_str(), Some("get_usage" | "initialize" | "get_context_usage"))).collect();
    let modes: Vec<_> = wire.iter().filter(|row| row["request"]["subtype"] == "set_permission_mode")
        .map(|row| row["request"]["mode"].as_str().unwrap()).collect();
    assert_eq!(modes, ["plan", "plan", "acceptEdits"]);
    let reply = wire.iter().position(|row| row["response"]["request_id"] == "exit-plan").unwrap();
    assert_eq!(wire[reply]["response"]["response"]["behavior"], "allow");
    assert_eq!(wire[reply + 1]["request"], json!({"subtype": "set_permission_mode", "mode": "acceptEdits"}));
    assert_eq!(approval_detail("ExitPlanMode", &json!({"path":"plan.md"})), summarize_input(&json!({"path":"plan.md"})));
}

#[cfg(unix)]
#[test]
fn claude_leaving_auto_by_itself_is_put_back_once_per_turn() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let spec = super::super::super::location::LaunchSpec {
        program: "sh".into(),
        args: vec!["-c".into(), format!("cat > '{}'", log.display())],
        cwd: None,
        env: Vec::new(),
    };
    let proc = ChildProc::spawn(&spec).unwrap();
    let (_, state) = replay("");
    let drop_to_default = json!({"type":"system","subtype":"status","status":null,"permissionMode":"default"});
    restore_permission(&drop_to_default, &proc, &state);
    {
        let mut state = lock(&state);
        state.permission = Some("auto");
        state.base_permission = "auto";
    }
    restore_permission(&json!({"type":"system","subtype":"status","permissionMode":"plan"}), &proc, &state);
    restore_permission(&drop_to_default, &proc, &state);
    restore_permission(&drop_to_default, &proc, &state);
    lock(&state).permission_restored = false;
    restore_permission(&drop_to_default, &proc, &state);
    proc.stop(Duration::from_millis(500)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let lines = loop {
        let text = fs::read_to_string(&log).unwrap_or_default();
        if text.lines().count() >= 2 || std::time::Instant::now() > deadline {
            break text;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let sent: Vec<Value> = lines.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(sent.len(), 2, "{lines}");
    for line in sent {
        assert_eq!(line["request"], json!({"subtype":"set_permission_mode","mode":"auto"}));
    }
}

#[cfg(unix)]
#[test]
fn mock_stream_json_full_flow_and_approval_wire() {
    let dir = std::env::temp_dir().join(format!("hisyocode-claude-mock-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let log = dir.join("control.jsonl");
    let mut spec = launch_mock();
    spec.env.push(("MOCK_LOG".into(), log.to_string_lossy().into()));
    let (tx, rx) = mpsc::channel();
    let mut params = sample_start("/tmp/example");
    params.initial_prompt = Some("hello".into());
    let live = start_live_for_test(spec, params, tx).unwrap();
    let started = recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(e, AgentEvent::Started { .. })
    });
    match started {
        AgentEvent::Started {
            native_session_id,
            model,
        } => {
            assert_eq!(native_session_id, "sess-1");
            assert_eq!(model, "claude-test");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(live.native_session_id().as_deref(), Some("sess-1"));

    let approval = recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(e, AgentEvent::Approval { request } if request.id == "req-1")
    });
    match approval {
        AgentEvent::Approval { request } => match request.kind {
            ApprovalKind::Command { command, .. } => assert_eq!(command, "ls"),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
    live.respond("req-1", ApprovalDecision::AcceptForSession)
        .unwrap();

    let approval = recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(e, AgentEvent::Approval { request } if request.id == "req-2")
    });
    match approval {
        AgentEvent::Approval { request } => match request.kind {
            ApprovalKind::FileChange { summary, paths } => {
                assert_eq!(summary, "Edit");
                assert_eq!(paths, vec!["a.rs"]);
            }
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
    live.respond("req-2", ApprovalDecision::Decline).unwrap();

    let completed = recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(
            e,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
                ..
            }
        )
    });
    match completed {
        AgentEvent::TurnCompleted { .. } => {}
        other => panic!("{other:?}"),
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let lines = loop {
        let text = fs::read_to_string(&log).unwrap_or_default();
        let parsed: Vec<Value> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        if parsed.len() >= 2 || std::time::Instant::now() >= deadline {
            break parsed;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(lines[0]["type"], "control_response");
    assert_eq!(lines[0]["response"]["request_id"], "req-1");
    assert_eq!(lines[0]["response"]["response"]["behavior"], "allow");
    assert!(lines[0]["response"]["response"]["updatedPermissions"].is_array());
    assert_eq!(lines[1]["response"]["request_id"], "req-2");
    assert_eq!(lines[1]["response"]["response"]["behavior"], "deny");

    live.send_prompt_with_options(
        &[crate::agent::PromptPart::Text("next message".into())],
        &crate::agent::TurnOptions {
            model: Some("sonnet".into()),
            effort: Some("high".into()),
            service_tier: Some(crate::agent::CodexSpeed::Ultrafast),
            ultracode: Some(true),
            permission_mode: Some(PermissionMode::AutoEdits),
            auto_compact: Some(false),
            send_id: Some("composer-send".into()),
            plan_mode: None,
        },
    ).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event,
        AgentEvent::Item { kind: ItemKind::UserMessage, item_id, text, .. }
            if item_id == "hisyocode-send:composer-send" && text == "next message"));
    live.interrupt().unwrap();
    let _ = recv_until(&rx, Duration::from_secs(5), |e| {
        matches!(
            e,
            AgentEvent::TurnCompleted {
                outcome: TurnOutcome::Failed { .. } | TurnOutcome::Interrupted,
                ..
            }
        )
    });
    let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).filter(|v: &Value| !matches!(v["request"]["subtype"].as_str(), Some("get_usage" | "initialize" | "get_context_usage"))).collect();
    assert_eq!(wire[2]["request"], json!({"subtype":"set_permission_mode","mode":"acceptEdits"}));
    assert_eq!(wire[3]["request"], json!({"subtype":"set_model","model":"sonnet"}));
    assert_eq!(wire[4]["request"], json!({"subtype":"apply_flag_settings","settings":{"effortLevel":"high","ultracode":true,"autoCompactEnabled":false}}));
    assert!(uuid::Uuid::parse_str(wire[5]["uuid"].as_str().unwrap()).is_ok(), "{}", wire[5]);
    let mut sent = wire[5].clone();
    sent.as_object_mut().unwrap().remove("uuid");
    assert_eq!(sent, user_message("next message"));

    // 同じ値は送り直さない。オンに戻すと flag settings から消す。
    let send = |text: &str, auto_compact| live.send_prompt_with_options(
        &[crate::agent::PromptPart::Text(text.into())],
        &crate::agent::TurnOptions { auto_compact, ..Default::default() },
    ).unwrap();
    send("still off", Some(false));
    send("back on", Some(true));
    send("unchanged", None);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let wire: Vec<Value> = loop {
        // 送信ごとに付ける uuid は比べない。
        let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines()
            .map(|line| {
                let mut value: Value = serde_json::from_str(line).unwrap();
                if let Some(object) = value.as_object_mut() {
                    object.remove("uuid");
                }
                value
            })
            .filter(|v: &Value| !matches!(v["request"]["subtype"].as_str(), Some("get_usage" | "initialize" | "get_context_usage"))).collect();
        if wire.iter().any(|line| *line == user_message("unchanged")) || std::time::Instant::now() >= deadline {
            break wire;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let from = wire.iter().position(|line| *line == user_message("still off")).unwrap();
    assert_eq!(&wire[from..], &[
        user_message("still off"),
        json!({"type":"control_request","request_id":wire[from + 1]["request_id"],
            "request":{"subtype":"apply_flag_settings","settings":{"autoCompactEnabled":null}}}),
        user_message("back on"),
        user_message("unchanged"),
    ]);
    live.stop().unwrap();
    live.stop().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn sends_control_requests_only_for_changed_turn_options() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let script = r#"
import json, sys

assert sys.argv[sys.argv.index("--model") + 1] == "opus"

def send(message):
    print(json.dumps(message), flush=True)

with open(sys.argv[1], "w") as log:
    first = True
    for line in sys.stdin:
        message = json.loads(line)
        request = message.get("request", {})
        if request.get("subtype") not in ("get_usage", "initialize", "get_context_usage"):
            log.write(line)
            log.flush()
        if message["type"] == "control_request":
            rejected = request.get("settings", {}).get("autoCompactEnabled", False) is None
            send({"type": "control_response", "response": {
                "subtype": "error" if rejected else "success", "request_id": message["request_id"],
                "error": "test rejection" if rejected else None, "response": {}}})
        elif message["type"] == "user":
            if first:
                first = False
                send({"type": "system", "subtype": "init", "session_id": "same-options", "model": "claude-opus-4-6[1m]"})
            elif message["message"]["content"][0]["text"] == "resolved model":
                send({"type": "system", "subtype": "init", "session_id": "same-options", "model": "claude-sonnet-4-6"})
            send({"type": "result", "subtype": "success", "session_id": "same-options"})
"#;
    let mut launch = one_prompt_claude(script);
    launch.args.push(log.to_string_lossy().into_owned());
    let mut params = sample_start(dir.path().to_str().unwrap());
    params.model = Some("opus".into());
    params.effort = Some("medium".into());
    launch.args.extend(cli_args(&params));
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(launch, params, tx).unwrap();
    let mut options = super::super::super::TurnOptions {
        model: Some("opus".into()),
        effort: Some("medium".into()),
        ultracode: Some(false),
        auto_compact: Some(true),
        permission_mode: Some(PermissionMode::Supervised),
        plan_mode: Some(false),
        ..Default::default()
    };
    let send = |text: &str, options: &super::super::super::TurnOptions| {
        live.send_prompt_with_options(&[super::super::super::PromptPart::Text(text.into())], options).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    };
    send("launch settings", &options);
    send("same settings", &options);
    options.model = Some("claude-opus-4-6[1m]".into());
    send("resolved model", &options);

    options.model = Some("claude-sonnet-4-6".into());
    send("model changed by CLI", &options);
    send("same CLI model", &options);

    options.permission_mode = Some(PermissionMode::AutoEdits);
    options.model = Some("sonnet".into());
    options.effort = Some("high".into());
    options.ultracode = Some(true);
    options.auto_compact = Some(false);
    send("changed settings", &options);
    send("same changed settings", &options);

    options.model = Some("haiku".into());
    send("only model changes", &options);

    options.effort = Some("low".into());
    options.ultracode = None;
    send("only effort changes", &options);

    options.effort = Some("medium".into());
    options.auto_compact = Some(true);
    send("optional change rejected", &options);
    options.auto_compact = Some(false);
    send("same accepted flags", &options);
    live.stop().unwrap();

    let wire: Vec<Value> = fs::read_to_string(&log).unwrap().lines().map(|line| {
        let mut message: Value = serde_json::from_str(line).unwrap();
        if let Some(request) = message.get_mut("request") {
            return request.take();
        }
        message.as_object_mut().unwrap().remove("uuid");
        message
    }).collect();
    assert_eq!(wire, [
        user_message("launch settings"),
        user_message("same settings"),
        user_message("resolved model"),
        json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "medium", "ultracode": false}}),
        user_message("model changed by CLI"),
        user_message("same CLI model"),
        json!({"subtype": "set_permission_mode", "mode": "acceptEdits"}),
        json!({"subtype": "set_model", "model": "sonnet"}),
        json!({"subtype": "apply_flag_settings", "settings": {
            "effortLevel": "high", "ultracode": true, "autoCompactEnabled": false}}),
        user_message("changed settings"),
        user_message("same changed settings"),
        json!({"subtype": "set_model", "model": "haiku"}),
        json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "high", "ultracode": true}}),
        user_message("only model changes"),
        json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "low", "ultracode": true}}),
        user_message("only effort changes"),
        json!({"subtype": "apply_flag_settings", "settings": {
            "effortLevel": "medium", "ultracode": true, "autoCompactEnabled": null}}),
        json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "medium", "ultracode": true}}),
        user_message("optional change rejected"),
        user_message("same accepted flags"),
    ]);
}

#[cfg(unix)]
#[test]
fn model_init_after_flag_ack_reapplies_thinking_flags_on_the_next_prompt() {
    use super::super::super::{PromptPart, TurnOptions};

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let script = r#"
import json, sys

def write(*messages):
    sys.stdout.write("".join(json.dumps(message) + "\n" for message in messages))
    sys.stdout.flush()

def init(model):
    return {"type": "system", "subtype": "init", "session_id": "flag-ack", "model": model}

with open(sys.argv[1], "w") as log:
    write(init("claude-opus-4-6"))
    first = True
    for line in sys.stdin:
        message = json.loads(line)
        if message["type"] == "control_request":
            request = message["request"]
            if request["subtype"] != "apply_flag_settings":
                continue
            print(json.dumps(request), file=log, flush=True)
            ack = {"type": "control_response", "response": {
                "subtype": "success", "request_id": message["request_id"], "response": {}}}
            if first:
                first = False
                write(ack, init("claude-sonnet-4-6"))
            else:
                write(ack)
        elif message["type"] == "user":
            write({"type": "result", "subtype": "success", "session_id": "flag-ack"})
"#;
    let mut launch = one_prompt_claude(script);
    launch.args.push(log.to_string_lossy().into_owned());
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(launch, sample_start(dir.path().to_str().unwrap()), tx).unwrap();
    recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::Started { .. }));
    let options = TurnOptions { effort: Some("high".into()), ultracode: Some(true), ..Default::default() };
    for text in ["first", "after model change", "same model"] {
        live.send_prompt_with_options(&[PromptPart::Text(text.into())], &options).unwrap();
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    }
    live.stop().unwrap();

    let requests: Vec<Value> = fs::read_to_string(&log).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    let flags = json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "high", "ultracode": true}});
    assert_eq!(requests, [flags.clone(), flags]);
}

#[cfg(unix)]
#[test]
fn retries_previous_turn_settings_after_control_timeouts() {
    use super::super::super::{PromptPart, TurnOptions};

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stdin.jsonl");
    let script = r#"
import json, sys

def send(message):
    print(json.dumps(message), flush=True)

ignored_once = {"set_permission_mode", "set_model"}
with open(sys.argv[1], "w") as log:
    first = True
    for line in sys.stdin:
        message = json.loads(line)
        if message["type"] == "user":
            if first:
                first = False
                send({"type": "system", "subtype": "init", "session_id": "timeouts", "model": "claude-opus-4-6[1m]"})
            send({"type": "result", "subtype": "success", "session_id": "timeouts"})
        elif message["type"] == "control_request":
            request = message["request"]
            subtype = request["subtype"]
            if subtype in ("get_usage", "initialize", "get_context_usage"):
                continue
            log.write(json.dumps(request) + "\n")
            log.flush()
            if subtype in ignored_once:
                ignored_once.remove(subtype)
                continue
            if subtype == "apply_flag_settings" and request["settings"].get("effortLevel") == "high":
                continue
            send({"type": "control_response", "response": {
                "subtype": "success", "request_id": message["request_id"], "response": {}}})
"#;
    let mut launch = one_prompt_claude(script);
    launch.args.push(log.to_string_lossy().into_owned());
    let mut params = sample_start(dir.path().to_str().unwrap());
    params.model = Some("opus".into());
    params.effort = Some("medium".into());
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(launch, params, tx).unwrap();
    let send = |options: TurnOptions| {
        live.send_prompt_with_options(&[PromptPart::Text("prompt".into())], &options)
    };
    let wait_turn = || {
        recv_until(&rx, Duration::from_secs(5), |event| matches!(event, AgentEvent::TurnCompleted { .. }));
    };
    send(TurnOptions::default()).unwrap();
    wait_turn();
    for (changed, previous) in [
        (
            TurnOptions { permission_mode: Some(PermissionMode::FullAccess), ..Default::default() },
            TurnOptions { permission_mode: Some(PermissionMode::Supervised), ..Default::default() },
        ),
        (
            TurnOptions { model: Some("sonnet".into()), ..Default::default() },
            TurnOptions { model: Some("claude-opus-4-6[1m]".into()), effort: Some("medium".into()), ..Default::default() },
        ),
        (
            TurnOptions { effort: Some("high".into()), ultracode: Some(true), auto_compact: Some(false), ..Default::default() },
            TurnOptions { effort: Some("medium".into()), auto_compact: Some(true), ..Default::default() },
        ),
    ] {
        assert!(matches!(send(changed), Err(AgentError::Io { ref message }) if message.contains("timed out")));
        send(previous).unwrap();
        wait_turn();
    }
    live.stop().unwrap();

    let requests: Vec<Value> = fs::read_to_string(log).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(requests, [
        json!({"subtype": "set_permission_mode", "mode": "bypassPermissions"}),
        json!({"subtype": "set_permission_mode", "mode": "default"}),
        json!({"subtype": "set_model", "model": "sonnet"}),
        json!({"subtype": "set_model", "model": "claude-opus-4-6[1m]"}),
        json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": "medium", "ultracode": false}}),
        json!({"subtype": "apply_flag_settings", "settings": {
            "effortLevel": "high", "ultracode": true, "autoCompactEnabled": false}}),
        json!({"subtype": "apply_flag_settings", "settings": {
            "effortLevel": "medium", "ultracode": false, "autoCompactEnabled": null}}),
    ]);
}

#[test]
#[ignore]
fn real_claude_unauthenticated_init_and_error_result() {
    if find_in_path("claude").is_none() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("hisyocode-claude-real-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut params = sample_start(dir.to_str().unwrap());
    params.initial_prompt = Some("ping".into());
    let home = dir.join("home");
    fs::create_dir_all(&home).unwrap();
    // 実 CLI は空の HOME で起動する。他ツールの認証ファイルは読まない。
    let prev_home = env::var_os("HOME");
    env::set_var("HOME", &home);
    let result = ClaudeAdapter::new().start(params, tx);
    if let Some(prev) = prev_home {
        env::set_var("HOME", prev);
    } else {
        env::remove_var("HOME");
    }
    let live = result.unwrap();
    #[cfg(unix)]
    let event = recv_until(&rx, Duration::from_secs(20), |e| {
        matches!(
            e,
            AgentEvent::Started { .. }
                | AgentEvent::TurnCompleted { .. }
                | AgentEvent::Error { fatal: true, .. }
        )
    });
    #[cfg(not(unix))]
    let event = rx.recv_timeout(Duration::from_secs(20)).expect("event");
    match event {
        AgentEvent::Started {
            native_session_id,
            model,
        } => {
            assert!(!native_session_id.is_empty());
            assert!(!model.is_empty());
        }
        AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { message },
            ..
        } => {
            assert!(!message.is_empty());
        }
        AgentEvent::Error { fatal, .. } => assert!(fatal),
        other => panic!("{other:?}"),
    }
    live.stop().unwrap();
    let _ = fs::remove_dir_all(&dir);
}
