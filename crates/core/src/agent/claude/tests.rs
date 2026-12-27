use super::*;

mod live;

#[cfg(unix)]
use live::{one_prompt_claude, recv_until};

#[test]
fn claude_preapproved_hisyocode_tool_names_are_exact() {
    for tool in [
        "hisyocode_project_memory_read",
        "hisyocode_project_memory_save",
        "hisyocode_project_status",
        "hisyocode_project_task_start",
        "hisyocode_project_task_send",
        "hisyocode_project_task_close",
        "hisyocode_providers_list",
    ] {
        let name = format!("mcp__hisyocode__{tool}");
        assert_eq!(claude_preapproved_hisyocode_tool(&name), Some(("hisyocode", tool)));
    }
    for name in [
        "mcp__hisyocode__hisyocode_project_memory_delete",
        "mcp__other__hisyocode_project_memory_read",
        "mcp__hisyocode__other_tool",
    ] {
        assert_eq!(claude_preapproved_hisyocode_tool(name), None);
    }
}
use crate::agent::location::{build_launch, CommandSpec, HostOs};
use crate::session::PermissionMode;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

#[cfg(unix)]
#[test]
fn provider_switch_claude_records_only_the_user_text_and_sends_full_history() {
    let script = r#"
import json, sys
prompt = json.loads(sys.stdin.readline())
text = prompt["message"]["content"][0]["text"]
assert text == "<hisyocode_handoff>\n" + "a" * 16384 + "\n</hisyocode_handoff>\n\n続けてください"
print(json.dumps({"type":"system","subtype":"init","session_id":"s1","model":"m"}), flush=True)
"#;
    let (tx, rx) = mpsc::channel();
    let live = start_live_for_test(one_prompt_claude(script), sample_start("/tmp/example"), tx).unwrap();
    let prompt = crate::providers::provider_switch::wrap_handoff_prompt(&"a".repeat(16 * 1024), "続けてください");
    live.send(&prompt).unwrap();
    let event = recv_until(&rx, Duration::from_secs(5), |event| {
        matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, .. })
    });
    assert!(matches!(event, AgentEvent::Item { text, .. } if text == "続けてください"));
}

#[test]
fn last_effort_reads_the_latest_main_reply() {
    let rows = [
        r#"{"type":"assistant","effort":"high","perTurnEffort":"high"}"#,
        r#"{"type":"assistant","isSidechain":true,"effort":"low"}"#,
        r#"{"type":"user","effort":"max"}"#,
        r#"{"type":"assistant","effort":"Medium"}"#,
        r#"{"type":"assistant","isSidechain":true,"effort":"low"}"#,
        "",
    ].join("\n");
    assert_eq!(last_effort(rows.as_bytes(), false).as_deref(), Some("medium"));
    // 途中から読んだ先頭行は使わない。
    let cut = r#""effort":"xhigh"}
{"type":"assistant"}"#;
    assert_eq!(last_effort(cut.as_bytes(), true), None);
    assert_eq!(last_effort(br#"{"type":"assistant","effort":"low","perTurnEffort":"high"}"#, false).as_deref(), Some("high"));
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

#[test]
fn parses_hook_lifecycle_stream_json() {
    let (events, state) = replay(include_str!("../../../tests/fixtures/claude/hooks.jsonl"));
    let hooks = events.iter().filter_map(|event| match event {
        AgentEvent::Item { item_id, phase, kind: ItemKind::Hook { event, label, status, .. },
            text, exit_code, .. } => Some((item_id.as_str(), *phase, event.as_str(),
                label.as_str(), *status, text.as_str(), *exit_code)),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(hooks.len(), 6);
    assert_eq!(hooks[0], ("claude-hook:start", ItemPhase::Started, "SessionStart",
        "SessionStart:startup", HookStatus::Running, "", None));
    assert_eq!(hooks[1], ("claude-hook:start", ItemPhase::Updated, "SessionStart",
        "SessionStart:startup", HookStatus::Running, "setting up", None));
    assert_eq!(hooks[2], ("claude-hook:start", ItemPhase::Completed, "SessionStart",
        "SessionStart:startup", HookStatus::Succeeded, "ready", Some(0)));
    assert_eq!(hooks[3], ("claude-hook:input", ItemPhase::Completed, "UserPromptSubmit",
        "UserPromptSubmit", HookStatus::Blocked, "hook-block", Some(2)));
    assert_eq!(hooks[4].4, HookStatus::Failed);
    assert_eq!(hooks[5].4, HookStatus::Blocked);
    assert_eq!(lock(&state).unknown.load(Ordering::Relaxed), 0);
}

#[test]
fn replays_hook_rows_from_saved_events() {
    use crate::agent::{ThreadEvent, ThreadId};
    use crate::session::TurnItem;
    let home = tempfile::tempdir().unwrap();
    let (mut events, _) = replay(include_str!("../../../tests/fixtures/claude/hooks.jsonl"));
    let start = events.iter().position(|event| matches!(event, AgentEvent::Started { .. })).unwrap();
    events.insert(start + 1, AgentEvent::TurnStarted { turn_id: "turn".into() });
    let thread = ThreadId("hook-replay".into());
    for (index, event) in events.into_iter().enumerate() {
        let seq = index as u64 + 1;
        crate::event_replay::append(home.path(), &ThreadEvent {
            thread_id: thread.clone(), seq, at_ms: seq, event,
        }).unwrap();
    }
    let session = crate::event_replay::replay(home.path(), &thread.0).unwrap();
    assert_eq!(session.turns.len(), 1);
    let runs = session.turns.iter().flat_map(|turn| &turn.items).filter_map(|item| {
        let TurnItem::Hook(run) = item else { return None };
        Some(run)
    }).collect::<Vec<_>>();
    assert_eq!(runs.len(), 4);
    assert_eq!(runs[0].event, "SessionStart");
    assert_eq!(runs[0].label, "SessionStart:startup");
    assert_eq!(runs[0].output, "ready");
    assert_eq!(runs[0].exit_code, Some(0));
    assert_eq!(runs[1].status, HookStatus::Blocked);
    assert_eq!(runs[1].output, "hook-block");
    assert_eq!(runs[2].status, HookStatus::Failed);
}

#[test]
fn replays_pre_init_hook_context_in_the_new_turn() {
    use crate::agent::{ThreadEvent, ThreadId};
    use crate::session::{HookContext, TurnItem};
    let (mut events, _) = replay(include_str!("../../../tests/fixtures/claude/hook-context-stream.jsonl"));
    events.splice(..0, [
        AgentEvent::TurnStarted { turn_id: "prior".into() },
        AgentEvent::TurnCompleted { turn_id: "prior".into(), outcome: TurnOutcome::Completed },
    ]);
    events.push(AgentEvent::TurnStarted { turn_id: "next".into() });
    let thread = ThreadId("hook-context".into());
    let records = events.into_iter().enumerate().map(|(index, event)| {
        let seq = index as u64 + 1;
        ThreadEvent { thread_id: thread.clone(), seq, at_ms: seq, event }
    }).collect::<Vec<_>>();
    let session = crate::event_replay::session_from_events(&thread.0, None, &records);
    assert_eq!(session.turns.len(), 2);
    assert!(session.turns[0].items.is_empty());
    let [TurnItem::Hook(run), TurnItem::HookContext(context)] = session.turns[1].items.as_slice()
        else { panic!("missing hook run or injected context") };
    assert_eq!(run.at, Some(3));
    assert_eq!(run.status, HookStatus::Succeeded);
    assert_eq!(context, &HookContext {
        event: "UserPromptSubmit".into(),
        text: "日本語で答えてください".into(),
    });
}

#[test]
fn maps_claude_agent_tasks_but_ignores_bash_tasks() {
    use crate::agent::{ThreadEvent, ThreadId};

    let lines = r#"{"type":"system","subtype":"init","session_id":"s","model":"claude-sonnet"}
{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"agent-call","name":"Agent","input":{"description":"Inspect UI","prompt":"inspect"}}]}}
{"type":"system","subtype":"task_started","task_id":"shell","task_type":"local_bash","description":"run a command"}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"agent-call","content":"Async agent launched successfully."}]},"tool_use_result":{"isAsync":true,"agentId":"child"}}
{"type":"system","subtype":"task_started","task_id":"child","tool_use_id":"agent-call","task_type":"local_agent","description":"Inspect UI"}
{"type":"system","subtype":"task_progress","task_id":"child","last_tool_name":"Read"}
{"type":"system","subtype":"task_notification","task_id":"child","status":"completed","summary":"Checked the layout"}"#;
    let (mapped, _) = replay(lines);
    let reports: Vec<_> = mapped.iter().filter_map(|event| match event {
        AgentEvent::Subagent { id, status, summary, .. } => Some((id.as_str(), *status, summary.as_str())),
        _ => None,
    }).collect();
    use crate::subagents::Status::{Completed, Running};
    assert_eq!(reports, [
        ("agent-call", Running, "inspect"),
        ("agent-call", Running, ""),
        ("agent-call", Running, ""),
        ("agent-call", Completed, "Checked the layout"),
    ]);
    let records: Vec<_> = mapped.into_iter().enumerate().map(|(index, event)| {
        let seq = index as u64 + 1;
        ThreadEvent { thread_id: ThreadId("s".into()), seq, at_ms: seq, event }
    }).collect();
    let before_completion = records.iter().position(|record| matches!(
        record.event, AgentEvent::Subagent { status: Completed, .. }
    )).unwrap();
    let session = crate::event_replay::session_from_events("s", None, &records[..before_completion]);
    let report = crate::subagents::reports(&session).next().unwrap();
    assert_eq!(report.summary, "inspect");
}

#[test]
fn launch_always_passes_the_permission_mode() {
    for (mode, wire) in [
        (PermissionMode::Supervised, "default"),
        (PermissionMode::AutoEdits, "acceptEdits"),
        (PermissionMode::Auto, "auto"),
        (PermissionMode::FullAccess, "bypassPermissions"),
    ] {
        let mut params = sample_start("/tmp/example");
        params.permission_mode = mode;
        let args = cli_args(&params);
        let at = args.iter().position(|arg| arg == "--permission-mode").expect("--permission-mode");
        assert_eq!(args[at + 1], wire);
        assert_eq!(args.iter().filter(|arg| *arg == "--permission-mode").count(), 1);
    }
    assert_eq!(permission_flag(&PermissionMode::Supervised), None);
    assert_eq!(
        permission_flag(&PermissionMode::AutoEdits),
        Some("acceptEdits")
    );
    assert_eq!(permission_flag(&PermissionMode::Auto), Some("auto"));
    assert_eq!(
        permission_flag(&PermissionMode::FullAccess),
        Some("bypassPermissions")
    );
}

#[test]
fn claude_stream_replaces_partial_text_in_the_same_transcript_item() {
    let (mapped, _) = replay(r#"
{"type":"system","subtype":"init","session_id":"session"}
{"type":"stream_event","uuid":"start","session_id":"session","event":{"type":"message_start","message":{"id":"msg-1"}}}
{"type":"stream_event","uuid":"chunk-a","session_id":"session","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}}
{"type":"stream_event","uuid":"chunk-b","session_id":"session","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}}
{"type":"assistant","uuid":"complete","session_id":"session","message":{"id":"msg-1","content":[{"type":"text","text":"Hello!"}]}}
{"type":"result","uuid":"turn-result","session_id":"session","subtype":"success"}
"#);
    let events: Vec<_> = mapped.into_iter().enumerate().map(|(index, event)| super::super::ThreadEvent {
        thread_id: super::super::ThreadId("h-stream".into()), seq: index as u64 + 1, at_ms: 0, event,
    }).collect();
    let meta = serde_json::from_value(json!({"threadId":"h-stream","agent":"claude"})).unwrap();
    let preview = crate::event_replay::session_from_events("h-stream", Some(&meta), &events[..3]);
    assert!(matches!(&preview.turns[0].items[..],
        [crate::session::TurnItem::AssistantMessage { text }] if text == "Hello"));
    let final_session = crate::event_replay::session_from_events("h-stream", Some(&meta), &events);
    assert_eq!(final_session.turns.len(), 1);
    assert_eq!(final_session.turns[0].status, crate::session::TurnStatus::Completed);
    assert!(matches!(&final_session.turns[0].items[..],
        [crate::session::TurnItem::AssistantMessage { text }] if text == "Hello!"));
}

#[test]
fn claude_subagent_activity_does_not_split_the_main_message() {
    let (mapped, _) = replay(r#"
{"type":"system","subtype":"init","session_id":"session"}
{"type":"stream_event","uuid":"start","session_id":"session","event":{"type":"message_start","message":{"id":"main"}}}
{"type":"stream_event","uuid":"main-a","session_id":"session","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"前半"}}}
{"type":"assistant","parent_tool_use_id":"agent-call","message":{"id":"child","content":[{"type":"text","text":"subagent text"},{"type":"thinking","thinking":"subagent thought"},{"type":"tool_use","id":"child-bash","name":"Bash","input":{"command":"printf child"}}]}}
{"type":"user","parent_tool_use_id":"agent-call","message":{"content":[{"type":"tool_result","tool_use_id":"child-bash","content":"child result"}]}}
{"type":"stream_event","parent_tool_use_id":"agent-call","uuid":"child-delta","session_id":"session","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"child stream"}}}
{"type":"stream_event","uuid":"main-b","session_id":"session","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"後半"}}}
"#);
    let deltas = mapped.iter().filter_map(|event| match event {
        AgentEvent::Delta { item_id, text, .. } => Some((item_id.as_str(), text.as_str())),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(deltas, [("main", "前半"), ("main", "後半")]);
    assert!(!mapped.iter().any(|event| matches!(event,
        AgentEvent::Item { item_id, text, .. } if item_id == "child" || item_id == "child-bash" || text.contains("subagent") || text.contains("child result")
    )));
}

#[test]
fn ignores_subagent_hook_events_when_parent_tool_use_id_is_present() {
    let (mapped, _) = replay(r#"{"type":"system","subtype":"hook_response","hook_id":"child-hook","hook_name":"PostToolUse:Bash","hook_event":"PostToolUse","parent_tool_use_id":"agent-call","outcome":"success"}"#);
    assert!(!mapped.iter().any(|event| matches!(event, AgentEvent::Item {
        kind: ItemKind::Hook { .. }, ..
    })));
}

#[test]
fn repeated_claude_init_does_not_start_the_active_turn_again() {
    let (_, state) = replay(r#"{"type":"system","subtype":"init","session_id":"session"}"#);
    lock(&state).turn = Some(SubmittedTurn { id: "existing-turn".into(), prompt: super::super::SentPrompt { text: "question".into(), send_id: None, images: Vec::new() }, uuid: "existing-uuid".into(), taken: false });
    let (tx, rx) = mpsc::channel();
    handle_system(&json!({"type":"system","subtype":"init","session_id":"session"}), &state, &tx);
    assert!(rx.try_recv().is_err());
}

#[test]
fn task_notification_on_resume_leaves_the_submitted_turn_open() {
    let (_, state) = replay("");
    lock(&state).turn = Some(SubmittedTurn {
        id: "submitted-turn".into(),
        prompt: super::super::SentPrompt { text: "依頼".into(), send_id: None, images: Vec::new() },
        uuid: "submitted-command".into(),
        taken: false,
    });
    let lines = r#"{"type":"system","subtype":"task_notification","task_id":"background","status":"stopped","reason":"unfinished_at_resume"}
{"type":"command_lifecycle","command_uuid":"submitted-command","state":"queued"}
{"type":"system","subtype":"init","session_id":"session"}
{"type":"result","subtype":"success","is_error":false,"duration_api_ms":0,"num_turns":0,"stop_reason":null,"origin":{"kind":"task-notification"}}
{"type":"command_lifecycle","command_uuid":"submitted-command","state":"started"}
{"type":"system","subtype":"init","session_id":"session"}
{"type":"assistant","message":{"id":"answer","content":[{"type":"text","text":"依頼への返答"}]}}
{"type":"result","subtype":"success","stop_reason":"end_turn","num_turns":1}"#;
    let (tx, rx) = mpsc::channel();
    for line in lines.lines() {
        replay_line(&serde_json::from_str(line).unwrap(), &state, &tx);
    }
    let events: Vec<_> = rx.try_iter().filter(|event| matches!(
        event,
        AgentEvent::TurnStarted { .. }
            | AgentEvent::TurnCompleted { .. }
            | AgentEvent::Status { status: RunStatus::Idle }
            | AgentEvent::Item { kind: ItemKind::AgentMessage, .. }
    )).collect();
    assert!(matches!(&events[..], [
        AgentEvent::TurnStarted { turn_id: started },
        AgentEvent::Item { turn_id: answered, text, .. },
        AgentEvent::TurnCompleted { turn_id: completed, outcome: TurnOutcome::Completed },
        AgentEvent::Status { status: RunStatus::Idle },
    ] if started == "submitted-turn" && answered == started && completed == started && text == "依頼への返答"),
        "{events:?}");
}

#[test]
fn task_notification_with_an_assistant_turn_still_completes() {
    let (events, _) = replay(r#"{"type":"system","subtype":"init","session_id":"session"}
{"type":"assistant","message":{"id":"answer","content":[{"type":"text","text":"完了しました"}]}}
{"type":"result","subtype":"success","is_error":false,"num_turns":1,"stop_reason":"end_turn","origin":{"kind":"task-notification"}}"#);
    assert!(matches!(&events[events.len() - 2..], [
        AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. },
        AgentEvent::Status { status: RunStatus::Idle },
    ]));
}

#[test]
fn claude_rewind_command_resumes_and_forks_at_the_previous_assistant() {
    let mut params = sample_start("/tmp/example");
    params.fork_from_native_id = Some("source-session".into());
    let spec = launch_spec(&params, Some("previous-assistant"), &Default::default(), None, HostOs::current()).unwrap();
    assert!(spec.args.windows(2).any(|args| args == ["--resume", "source-session"]));
    assert!(spec.args.iter().any(|arg| arg == "--fork-session"));
    assert!(spec.args.windows(2).any(|args| args == ["--resume-session-at", "previous-assistant"]));
    assert!(!spec.args.iter().any(|arg| arg == "--rewind-files"));
}

#[test]
fn cli_args_append_project_instructions_once() {
    let mut params = sample_start("/tmp/example");
    params.project = Some(super::super::ProjectLaunch { id: "project".into(), instructions: Some("共通の指示".into()), coordinator: false });
    let args = cli_args(&params);
    let instructions: Vec<_> = args.windows(2)
        .filter(|pair| pair[0] == "--append-system-prompt")
        .map(|pair| pair[1].as_str())
        .collect();
    assert_eq!(instructions.len(), 1);
    assert!(instructions[0].contains("共通の指示"));
    #[cfg(target_os = "macos")]
    assert!(instructions[0].contains("Start file searches in the current workspace"));
}

#[test]
fn cli_args_cover_mode_model_resume_and_fork() {
    let base = cli_args(&sample_start("/tmp/example"));
    assert!(base.starts_with(&[
        "-p".into(),
        "--input-format".into(),
        "stream-json".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--include-partial-messages".into(),
    "--include-hook-events".into(),
        "--permission-prompt-tool".into(),
        "stdio".into(),
        "--allow-dangerously-skip-permissions".into(),
    ]));
    assert!(base.windows(2).any(|pair| pair == ["--permission-mode", "default"]));
    assert!(!base.contains(&"--resume".into()));

    let mut auto = sample_start("/tmp/example");
    auto.permission_mode = PermissionMode::AutoEdits;
    auto.model = Some("claude-test".into());
    auto.effort = Some("high".into());
    let args = cli_args(&auto);
    assert!(args.windows(2).any(|w| w == ["--permission-mode", "acceptEdits"]));
    assert!(args.windows(2).any(|w| w == ["--model", "claude-test"]));
    assert!(args.windows(2).any(|w| w == ["--effort", "high"]));
    #[cfg(target_os = "macos")]
    assert!(args.windows(2).any(|w| w[0] == "--append-system-prompt"
        && w[1].contains("delegated Codex workers")));

    let mut resume = sample_start("/tmp/example");
    resume.resume_native_id = Some("sess-1".into());
    let args = cli_args(&resume);
    assert!(args.windows(2).any(|w| w == ["--resume", "sess-1"]));
    assert!(!args.contains(&"--fork-session".into()));

    let mut fork = sample_start("/tmp/example");
    fork.fork_from_native_id = Some("sess-1".into());
    let args = cli_args(&fork);
    assert!(args.windows(2).any(|w| w == ["--resume", "sess-1"]));
    assert!(args.contains(&"--fork-session".into()));
}

#[test]
fn auto_compact_off_merges_into_launch_settings_and_switches_by_flag_settings() {
    let mut args = vec!["--mcp-config".to_string(), "/tmp/mcp.json".into()];
    add_auto_compact_arg(&mut args, true);
    assert_eq!(args, ["--mcp-config", "/tmp/mcp.json"]);
    add_auto_compact_arg(&mut args, false);
    assert_eq!(args[2], "--settings");
    assert_eq!(serde_json::from_str::<Value>(&args[3]).unwrap(), json!({"autoCompactEnabled": false}));

    let mut args = vec!["--settings".to_string(), json!({"deniedMcpServers": [{"serverName": "x"}]}).to_string()];
    add_auto_compact_arg(&mut args, false);
    assert_eq!(args.len(), 2, "Claude は最後の --settings だけを使う");
    assert_eq!(serde_json::from_str::<Value>(&args[1]).unwrap(),
        json!({"deniedMcpServers": [{"serverName": "x"}], "autoCompactEnabled": false}));

    let settings = |on, launched_off| auto_compact_setting(on, launched_off);
    assert_eq!(settings(false, false), json!(false));
    assert_eq!(settings(true, false), Value::Null);
    assert_eq!(settings(true, true), json!(true));
}

#[test]
fn auto_compact_off_hides_the_claude_compact_marker() {
    let (tx, rx) = mpsc::channel();
    let mut context = ClaudeContext {
        model: "claude-opus-4-5".into(),
        settings: ClaudeCompactSettings::from_files(vec![json!({"autoCompactWindow": 150_000})]),
        ..ClaudeContext::default()
    };
    context.publish(10, &tx);
    context.auto_compact_off = true;
    context.publish(20, &tx);
    let thresholds: Vec<_> = rx.try_iter().map(|event| match event {
        AgentEvent::ContextWindow { context } => context.auto_compact_threshold,
        other => panic!("{other:?}"),
    }).collect();
    assert_eq!(thresholds, [Some(117_000), Some(0)]);
}

#[test]
fn context_response_updates_the_marker_and_remembers_disabled() {
    let (events, state) = replay(r#"
{"type":"stream_event","event":{"type":"message_start","message":{"id":"before","usage":{"input_tokens":120000}}}}
{"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-context-1","response":{"isAutoCompactEnabled":true,"autoCompactThreshold":367000,"maxTokens":400000}}}
{"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-context-2","response":{"isAutoCompactEnabled":false,"autoCompactThreshold":367000}}}
{"type":"control_response","response":{"subtype":"error","request_id":"hisyocode-context-3","response":{"isAutoCompactEnabled":true,"autoCompactThreshold":1}}}
{"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-context-4","response":{"isAutoCompactEnabled":true}}}
"#);
    let contexts: Vec<_> = events.iter().filter_map(|event| match event {
        AgentEvent::ContextWindow { context } => Some((context.used, context.max, context.auto_compact_threshold)),
        _ => None,
    }).collect();
    assert_eq!(contexts.len(), 3);
    assert_eq!(contexts[1], (120_000, contexts[0].1, Some(367_000)));
    assert_eq!(contexts[2], (120_000, contexts[0].1, Some(0)));
    assert_eq!(lock(&state).context.reported_threshold, Some(None));
}

#[test]
fn compaction_status_reports_start_and_end() {
    let (events, _) = replay(r#"
{"type":"system","subtype":"status","status":"compacting"}
{"type":"system","subtype":"status","status":null,"permissionMode":"default"}
{"type":"system","subtype":"status","status":null,"compact_result":"success"}
{"type":"system","subtype":"status","status":"compacting"}
{"type":"system","subtype":"status","status":null,"compact_result":"failed","compact_error":"Not enough messages to compact."}
"#);
    let active: Vec<_> = events.iter().filter_map(|event| match event {
        AgentEvent::Compacting { active } => Some(*active),
        _ => None,
    }).collect();
    assert_eq!(active, [true, false, true, false]);
}

#[test]
fn only_auto_compact_boundaries_emit_auto_compacted() {
    let (events, _) = replay(r#"
{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"auto","pre_tokens":367572,"post_tokens":25957}}
{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":100000,"post_tokens":10000}}
{"type":"system","subtype":"compact_boundary","compactMetadata":{"trigger":"auto","preTokens":80000,"postTokens":8000}}
{"type":"system","subtype":"compact_boundary","compact_metadata":{"post_tokens":5000}}
"#);
    let compacted: Vec<_> = events.iter().filter_map(|event| match event {
        AgentEvent::AutoCompacted { pre_tokens, post_tokens } => Some((*pre_tokens, *post_tokens)),
        _ => None,
    }).collect();
    assert_eq!(compacted, [(Some(367_572), Some(25_957)), (Some(80_000), Some(8_000))]);
    assert_eq!(events.iter().filter(|event| matches!(event, AgentEvent::ContextWindow { .. })).count(), 4);
}

#[test]
fn launch_spec_passes_each_workspace_folder_as_its_own_argument() {
    let mut params = sample_start(if cfg!(windows) { r"C:\work" } else { "/work" });
    params.additional_folders = vec!["/shared one".into(), "/shared-two".into()];
    let spec = launch_spec(&params, None, &Default::default(), None, HostOs::current()).unwrap();
    assert_eq!(spec.cwd.as_deref(), Some(params.cwd.as_path()));
    let folders: Vec<_> = spec.args.windows(2).filter(|pair| pair[0] == "--add-dir")
        .map(|pair| pair[1].as_str()).collect();
    assert_eq!(folders, ["/shared one", "/shared-two"]);
}

#[test]
fn launch_spec_invokes_claude_on_native() {
    let spec = launch_spec(&sample_start("/tmp/example"), None, &Default::default(), None, HostOs::current()).unwrap();
    // Mac は PATH か ~/.local/bin で見つけた claude を絶対パスで起動する。
    assert_eq!(std::path::Path::new(&spec.program).file_name().and_then(|name| name.to_str()), Some("claude"));
    assert_eq!(spec.args[0], "-p");
    assert_eq!(
        spec.cwd.as_deref(),
        Some(std::path::Path::new("/tmp/example"))
    );
    let wsl = build_launch(
        &crate::agent::location::Location::Wsl {
            distro: "Ubuntu".into(),
        },
        &CommandSpec {
            program: "claude".into(),
            args: cli_args(&sample_start("/tmp/example")),
            cwd: Some("/tmp/example".into()),
            env: Vec::new(),
        },
        HostOs::Windows,
    )
    .unwrap();
    assert_eq!(wsl.program, "wsl.exe");
    assert!(wsl.args.windows(2).any(|w| w == ["-d", "Ubuntu"]));
}

#[test]
fn system_status_invalidates_model_and_thinking_settings_after_init_alias_resolution() {
    let (_, state) = replay("");
    let (events, _rx) = mpsc::channel();
    {
        let mut live = lock(&state);
        live.requested_model = Some("sonnet".into());
        live.effort = Some("high".into());
        live.ultracode_applied = Some(false);
    }
    handle_system(&json!({
        "subtype": "init", "session_id": "session", "model": "claude-sonnet-version",
    }), &state, &events);
    {
        let live = lock(&state);
        assert_eq!(live.requested_model.as_deref(), Some("sonnet"));
        assert_eq!(live.effort.as_deref(), Some("high"));
        assert_eq!(live.ultracode_applied, Some(false));
    }
    handle_system(&json!({"subtype": "status", "model": "claude-opus-version"}), &state, &events);
    let live = lock(&state);
    assert_eq!(live.resolved_model.as_deref(), Some("claude-opus-version"));
    assert_eq!(live.requested_model, None);
    assert_eq!(live.effort, None);
    assert_eq!(live.ultracode_applied, None);
}

#[test]
fn fixture_replay_publishes_init_and_replacement_slash_commands() {
    let (events, _) = replay(include_str!("../../../tests/fixtures/claude/available-commands.jsonl"));
    let updates: Vec<_> = events.iter().filter_map(|event| match event {
        AgentEvent::AvailableCommands { commands } => Some(commands.as_slice()),
        _ => None,
    }).collect();
    let mut names: Vec<Vec<_>> = updates.iter().map(|commands| commands.iter().map(|item| item.name.as_str()).collect()).collect();
    names.dedup(); // A description may arrive before the next command list.
    assert_eq!(names, vec![
        vec!["compact", "project-command", "tools:review", "skill-only", "user-skill"],
        vec!["model", "new-skill"],
        vec![],
    ]);
    let replacement = updates.iter().find(|commands| commands.iter().any(|item| item.name == "new-skill")).unwrap();
    assert_eq!(replacement[1].description, "New skill");
    assert_eq!(events.iter().filter(|event| matches!(event, AgentEvent::Started { .. })).count(), 1);
}

#[test]
fn sdk_init_matches_the_builtin_fallback_without_duplicates() {
    let (events, _) = replay(include_str!("../../../tests/fixtures/claude/sdk-builtin-commands.jsonl"));
    let reported = events.iter().find_map(|event| match event {
        AgentEvent::AvailableCommands { commands } => Some(commands),
        _ => None,
    }).unwrap();
    let mut reported_names: Vec<_> = reported.iter().map(|command| command.name.as_str()).collect();
    reported_names.sort_unstable();
    let fallback_names: Vec<_> = builtin_commands().iter().map(|command| command.name.as_str()).collect();
    assert_eq!(reported_names.len(), 52);
    assert_eq!(reported_names, fallback_names);
}

#[test]
fn fixture_replay_unauth_init_is_error_even_if_subtype_success() {
    let text = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/claude/unauth-init-result.jsonl"
    ));
    let (events, state) = replay(text);
    match &events[0] {
        AgentEvent::Started {
            native_session_id,
            model,
        } => {
            assert_eq!(native_session_id, "5eb12930-1a45-4a7b-b53c-4049ad3c60f0");
            assert!(model.contains("claude-opus"));
        }
        other => panic!("{other:?}"),
    }
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Status {
            status: RunStatus::Running
        }
    )));
    assert!(!events.iter().any(|e| matches!(
        e,
        AgentEvent::Item {
            kind: ItemKind::AgentMessage,
            text,
            ..
        } if text.contains("Not logged in")
    )));
    match events.get(events.len().saturating_sub(2)) {
        Some(AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { message },
            ..
        }) => {
            assert!(message.contains("Not logged in"));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(events.last(), Some(AgentEvent::Status { status: RunStatus::Idle })));
    assert_eq!(
        lock(&state).native_id.as_deref(),
        Some("5eb12930-1a45-4a7b-b53c-4049ad3c60f0")
    );
    assert!(!lock(&state).fatal_seen);
}

#[test]
fn synthetic_api_error_does_not_emit_agent_message() {
    let input = concat!(
        r#"{"type":"assistant","uuid":"synthetic-error","message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"You've hit your 5-hour limit · resets 2:50am (Asia/Tokyo)"}]},"error":"rate_limit","isApiErrorMessage":true}"#,
        "\n",
        r#"{"type":"result","subtype":"error","is_error":true,"result":"You've hit your 5-hour limit · resets 2:50am (Asia/Tokyo)"}"#,
    );
    let (events, _) = replay(input);
    assert!(!events.iter().any(|event| matches!(
        event,
        AgentEvent::Item { kind: ItemKind::AgentMessage, .. }
    )));
}

#[test]
fn fixture_failed_resume_is_fatal_without_started() {
    let text = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/claude/failed-resume.jsonl"
    ));
    let (events, state) = replay(text);
    assert_eq!(events.len(), 1);
    match &events[0] {
        AgentEvent::Error { message, fatal } => {
            assert!(*fatal);
            assert!(message.contains("--resume"));
        }
        other => panic!("{other:?}"),
    }
    assert!(lock(&state).fatal_seen);
    assert!(lock(&state).native_id.is_none());
}

#[test]
fn image_prompt_uses_base64_content_and_logs_only_the_text() {
    let dir = std::env::temp_dir().join(format!("hisyocode-claude-image-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("shot.png");
    std::fs::write(&path, b"image").unwrap();
    let (message, text) = user_prompt(&[
        super::super::PromptPart::Text("色は？".into()),
        super::super::PromptPart::LocalImage { path },
    ]).unwrap();
    assert_eq!(text, "色は？");
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(message["message"]["content"], json!([
        {"type": "text", "text": "色は？"},
        {"type": "image", "source": {
            "type": "base64", "media_type": "image/png", "data": "aW1hZ2U="
        }}
    ]));
}

#[test]
fn interrupted_error_result_completes_turn_then_sets_idle() {
    let (_, state) = replay("");
    {
        let mut state = lock(&state);
        state.started = true;
        state.interrupt_requested = true;
    }
    let (tx, rx) = mpsc::channel();
    let result = json!({
        "type": "result",
        "subtype": "error_during_execution",
        "is_error": true,
        "terminal_reason": "aborted_streaming",
        "stop_reason": null,
        "session_id": "s1"
    });
    handle_result(&result, &state, &tx);
    let events: Vec<_> = rx.try_iter().collect();
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        AgentEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted,
            ..
        }
    ));
    assert!(matches!(
        events[1],
        AgentEvent::Status {
            status: RunStatus::Idle
        }
    ));
    assert!(!lock(&state).interrupt_requested);
}

#[test]
fn get_usage_response_emits_weekly_and_model_scoped_windows() {
    let (tx, rx) = std::sync::mpsc::channel();
    let state = replay("").1;
    let response = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-3","response":{
        "subscription_type":"max","rate_limits_available":true,
        "rate_limits":{"five_hour":null,
            "seven_day":{"utilization":42,"utilization_precise":41.1,"resets_at":"2026-12-06T10:00:00.458429+00:00"},
            "model_scoped":[{"display_name":"Fable","utilization":22,"utilization_precise":22,"resets_at":"2026-12-06T10:00:00.458572+00:00"},
                            {"display_name":"X","utilization":null}]}}}});
    assert!(handle_usage_response(&response, &state, &tx));
    drop(tx);
    let events: Vec<AgentEvent> = rx.iter().collect();
    match &events[..] {
        [AgentEvent::RateLimits { snapshot }] => {
            assert_eq!(snapshot.plan.as_deref(), Some("max"));
            assert_eq!(snapshot.windows.len(), 2);
            assert_eq!(snapshot.windows[0].label, "7d");
            assert!((snapshot.windows[0].used_percent - 41.1).abs() < 0.01);
            assert_eq!(snapshot.windows[0].window_minutes, Some(10080));
            assert!(snapshot.windows[0].resets_at_ms.is_some());
            assert_eq!(snapshot.windows[1].label, "Fable 週間");
            assert!((snapshot.windows[1].used_percent - 22.0).abs() < 0.01);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(lock(&state).model_scoped_limits.len(), 1);
    assert_eq!(lock(&state).unknown.load(Ordering::Relaxed), 0);
}

#[test]
fn probe_snapshot_uses_account_plan_and_reports_signed_out() {
    let usage = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-2","response":{
        "subscription_type":"max","rate_limits_available":true,
        "rate_limits":{"five_hour":{"utilization":10},"seven_day":{"utilization":42},
            "model_scoped":[{"display_name":"Fable","utilization":22}]}}}});
    let account = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-account-1","response":{"account":{"subscriptionType":"Claude Ultra"}}}});
    let snapshot = usage_snapshot(&usage, account_plan_name(&account)).unwrap().unwrap();
    assert_eq!(snapshot.plan.as_deref(), Some("Ultra"));
    let labels: Vec<_> = snapshot.windows.iter().map(|w| w.label.as_str()).collect();
    assert_eq!(labels, ["5h", "7d", "Fable 週間"]);
    let signed_out = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-2","response":{
        "subscription_type":null,"rate_limits_available":false,"rate_limits":null}}});
    assert_eq!(usage_snapshot(&signed_out, None), Err(super::super::limit_probe::NOT_SIGNED_IN));
    let empty = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-2","response":{
        "rate_limits_available":true,"rate_limits":{}}}});
    assert!(usage_snapshot(&empty, None).unwrap().unwrap().windows.is_empty());
}

#[test]
fn account_response_labels_ultra_usage_plan() {
    let (_, state) = replay("");
    let (tx, rx) = std::sync::mpsc::channel();
    let account = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-account-1","response":{"account":{"subscriptionType":"Claude Ultra"}}}});
    let usage = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-2","response":{
        "subscription_type":"max",
        "rate_limits":{"seven_day":{"utilization":42}}
    }}});
    replay_line(&account, &state, &tx);
    replay_line(&usage, &state, &tx);
    drop(tx);
    let events: Vec<AgentEvent> = rx.iter().collect();
    match events.as_slice() {
        [AgentEvent::RateLimits { snapshot }] => {
            assert_eq!(snapshot.plan.as_deref(), Some("Ultra"));
            assert_eq!(crate::usage::plan_label(snapshot.plan.as_deref().unwrap()), Some("Ultra"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn rate_limit_event_keeps_model_scoped_window_and_drops_overage() {
    let (tx, rx) = std::sync::mpsc::channel();
    let state = replay("").1;
    let usage = json!({"type":"control_response","response":{"subtype":"success","request_id":"hisyocode-usage-1","response":{
        "rate_limits":{"seven_day":null,"model_scoped":[{"display_name":"Fable","utilization":22}]}}}});
    replay_line(&usage, &state, &tx);
    let event = json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{
        "seven_day":{"utilization":0.1,"resetsAt":1_700_086_400},
        "seven_day_overage_included":{"utilization":0.2,"resetsAt":1_700_086_400}}}});
    replay_line(&event, &state, &tx);
    drop(tx);
    let events: Vec<AgentEvent> = rx.iter().collect();
    match events.last() {
        Some(AgentEvent::RateLimits { snapshot }) => {
            let labels: Vec<&str> = snapshot.windows.iter().map(|w| w.label.as_str()).collect();
            assert_eq!(labels, ["7d", "Fable 週間"]);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn rate_limit_info_maps_unified_windows() {
    let event = json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "status": "allowed_warning",
            "resetsAt": 1_700_000_000,
            "rateLimitType": "five_hour",
            "utilization": 0.8,
            "unifiedWindows": {
                "five_hour": {"utilization": 0.4, "resetsAt": 1_700_000_000},
                "seven_day": {"utilization": 0.1, "resetsAt": 1_700_086_400},
                "seven_day_overage_included": null
            }
        }
    });
    match map_rate_limits(&event) {
        Mapped::Event(AgentEvent::RateLimits { snapshot }) => {
            assert_eq!(snapshot.windows.len(), 2);
            assert_eq!(snapshot.windows[0].label, "5h");
            assert!((snapshot.windows[0].used_percent - 40.0).abs() < 0.01);
            assert_eq!(snapshot.windows[0].window_minutes, Some(300));
            assert_eq!(snapshot.windows[0].resets_at_ms, Some(1_700_000_000_000));
            assert_eq!(snapshot.windows[1].label, "7d");
            assert_eq!(snapshot.windows[1].window_minutes, Some(10080));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn claude_result_model_usage_provides_context_window() {
    let result = json!({
        "type": "result",
        "subtype": "success",
        "usage": {
            "input_tokens": 1200,
            "cache_read_input_tokens": 300,
            "cache_creation_input_tokens": 50
        },
        "modelUsage": {
            "claude-sonnet-4-6": {
                "inputTokens": 1200,
                "cacheReadInputTokens": 300,
                "cacheCreationInputTokens": 50,
                "contextWindow": 200000
            }
        }
    });
    assert_eq!(claude_reported_context_max(&result), Some(200_000));
}

#[test]
fn claude_mcp_status_parses_control_response() {
    use super::super::McpConnection;
    use crate::mcp_selection::Source;
    let reply = json!({
        "type":"control_response",
        "response":{"subtype":"success","request_id":"hisyocode-1","response":{"mcpServers":[
            {"name":"files","status":"connected","serverInfo":{"name":"files","version":"1"},"config":{"type":"stdio","scope":"project"},"tools":[]},
            {"name":"broken","status":"failed","error":"Connection closed","scope":"user"},
            {"name":"claude.ai Fixture","status":"needs-auth","transport":"http"},
            {"name":"starting","status":"pending"},
            {"name":"inactive","status":"disabled"}
        ]}}}
    );
    let rows = parse_mcp_status(&reply["response"]["response"]).unwrap();
    assert_eq!(rows.iter().map(|row| row.connection.unwrap()).collect::<Vec<_>>(), [
        McpConnection::Connected, McpConnection::Failed, McpConnection::NeedsAuth,
        McpConnection::Pending, McpConnection::Disabled,
    ]);
    assert_eq!(rows[0].server.as_ref().map(|server| server.source), Some(Source::Project));
    assert_eq!(rows[1].error.as_deref(), Some("Connection closed"));
    assert_eq!(rows[2].server.as_ref().map(|server| server.source), Some(Source::ClaudeAi));
}

#[test]
fn claude_compaction_switches_context_before_the_next_request() {
    let (events, _) = replay(r#"
{"type":"system","subtype":"init","session_id":"session","model":"claude-sonnet-4-6"}
{"type":"stream_event","event":{"type":"message_start","message":{"id":"before","usage":{"input_tokens":120000}}}}
{"type":"system","subtype":"compact_boundary","compact_metadata":{"pre_tokens":120000,"post_tokens":12000}}
{"type":"stream_event","event":{"type":"message_delta","usage":{"input_tokens":120001}}}
{"type":"assistant","message":{"id":"before","model":"claude-sonnet-4-6","usage":{"input_tokens":120000}}}
{"type":"result","usage":{"input_tokens":132000}}
{"type":"stream_event","event":{"type":"message_start","message":{"id":"after","usage":{"input_tokens":13000}}}}
{"type":"stream_event","event":{"type":"message_delta","usage":{"output_tokens":10}}}
{"type":"system","subtype":"compact_boundary","compact_metadata":{"pre_tokens":13010}}
{"type":"result","usage":{"input_tokens":13010}}
"#);
    let contexts: Vec<_> = events.iter().filter_map(|event| match event {
        AgentEvent::ContextWindow { context } => Some(Some(context.used)),
        AgentEvent::ContextCompacted { context: None } => Some(None),
        _ => None,
    }).collect();
    assert_eq!(contexts, [Some(120_000), Some(12_000), Some(13_000), Some(13_010), None]);
}

#[test]
fn claude_cost_uses_assistant_records_and_ignores_the_result_total() {
    let (events, _) = replay(r#"
{"type":"assistant","requestId":"req","costUSD":0.25,"message":{"id":"msg","model":"claude-sonnet-4-6","usage":{"input_tokens":50,"output_tokens":1}}}
{"type":"assistant","requestId":"req","costUSD":0.50,"message":{"id":"msg","model":"claude-sonnet-4-6","usage":{"input_tokens":40,"output_tokens":2}}}
{"type":"result","total_cost_usd":200,"modelUsage":{"claude-sonnet-4-6":{"costUSD":200}},"usage":{"input_tokens":50,"output_tokens":2}}
{"type":"result","total_cost_usd":400,"usage":{"input_tokens":10,"output_tokens":2}}
"#);
    let recorded: Vec<_> = events.iter().filter_map(|event| match event {
        AgentEvent::ReportedUsage { records } => Some(records),
        _ => None,
    }).collect();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].len(), 1);
    assert_eq!(recorded[0][0].cost_usd.as_ref().and_then(serde_json::Number::as_f64), Some(0.50));
    assert_eq!(recorded[0][0].usage.input, 50);
    assert_eq!(recorded[0][0].usage.output, 2);
}

#[test]
fn claude_cost_records_speed_without_a_reported_cost() {
    let (events, _) = replay(r#"
{"type":"assistant","requestId":"req","message":{"id":"msg","model":"claude-opus-5","usage":{"input_tokens":50,"output_tokens":1,"service_tier":"standard","speed":"fast"}}}
{"type":"result","usage":{"input_tokens":50,"output_tokens":1}}
"#);
    let records = events.iter().find_map(|event| match event {
        AgentEvent::ReportedUsage { records } => Some(records),
        _ => None,
    }).unwrap();
    assert_eq!(records[0].service_tier.as_deref(), Some("fast"));
    assert_eq!(records[0].cost_usd, None);
}

#[test]
fn claude_result_uses_growth_in_cumulative_model_usage() {
    let (_, state) = replay("");
    lock(&state).started = true;
    let (tx, rx) = mpsc::channel();
    for result in [
        json!({"type":"result","subtype":"success","usage":{"input_tokens":5,"output_tokens":2},"modelUsage":{"claude-sonnet-4-6":{"inputTokens":5,"outputTokens":2}}}),
        json!({"type":"result","subtype":"success","usage":{"input_tokens":4,"output_tokens":1},"modelUsage":{"claude-sonnet-4-6":{"inputTokens":13,"outputTokens":5}}}),
    ] {
        handle_result(&result, &state, &tx);
    }
    let usages: Vec<_> = rx.try_iter().filter_map(|event| match event {
        AgentEvent::Usage { usage } => Some(usage),
        _ => None,
    }).collect();
    assert_eq!(usages[0].input, 5);
    assert_eq!(usages[1].input, 8);
    assert_eq!(usages[1].output, 3);
}

#[test]
fn approval_responses_echo_request_id_and_decision() {
    let input = json!({"command": "ls"});
    let suggestions = Some(json!([{"type": "addRules", "rules": [{"toolName": "Bash"}]}]));
    assert_eq!(
        response_for("req-1", input.clone(), None, ApprovalDecision::Accept),
        json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "req-1",
                "response": {
                    "behavior": "allow",
                    "updatedInput": {"command": "ls"}
                }
            }
        })
    );
    let for_session = response_for(
        "req-1",
        input.clone(),
        suggestions,
        ApprovalDecision::AcceptForSession,
    );
    assert_eq!(for_session["response"]["request_id"], "req-1");
    assert_eq!(for_session["response"]["response"]["behavior"], "allow");
    assert!(for_session["response"]["response"]["updatedPermissions"].is_array());

    let decline = response_for("req-1", input.clone(), None, ApprovalDecision::Decline);
    assert_eq!(decline["response"]["response"]["behavior"], "deny");
    assert!(decline["response"]["response"].get("interrupt").is_none());

    let cancel = response_for("req-1", input, None, ApprovalDecision::Cancel);
    assert_eq!(cancel["response"]["response"]["behavior"], "deny");
    assert_eq!(cancel["response"]["response"]["interrupt"], true);
}

fn ask_user_question_input() -> Value {
    json!({"questions": [
        {"question": "How should I format the output?", "header": "Format", "multiSelect": false,
         "options": [{"label": "Summary", "description": "Brief overview"},
                     {"label": "Detailed", "description": "Full explanation"}]},
        {"question": "Which sections should I include?", "header": "Sections", "multiSelect": true,
         "options": [{"label": "Introduction", "description": "Opening context"},
                     {"label": "Conclusion", "description": "Final summary"}]}
    ]})
}

#[cfg(unix)]
#[test]
fn ask_user_question_becomes_a_question_with_options() {
    let spec = super::super::location::LaunchSpec {
        program: "cat".into(), args: Vec::new(), cwd: None, env: Vec::new(),
    };
    let proc = Arc::new(ChildProc::spawn(&spec).unwrap());
    let (_, state) = replay("");
    let (tx, rx) = mpsc::channel();
    let request = json!({"type": "control_request", "request_id": "ask-1", "request": {
        "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "toolu-ask",
        "input": ask_user_question_input(),
    }});
    handle_control_request(&request, &proc, &state, &tx);
    let request = rx.try_iter().find_map(|event| match event {
        AgentEvent::Approval { request } => Some(request),
        _ => None,
    }).unwrap();
    assert_eq!(request.detail, None);
    let ApprovalKind::UserInput { prompt, questions } = request.kind else { panic!("{:?}", request.kind) };
    assert_eq!(prompt, "How should I format the output?\nWhich sections should I include?");
    assert_eq!(questions.len(), 2);
    assert_eq!((questions[0].id.as_str(), questions[0].header.as_str()), ("0", "Format"));
    assert_eq!(questions[0].options[1], InputOption { label: "Detailed".into(), description: "Full explanation".into() });
    assert!(!questions[0].multi_select && questions[1].multi_select && questions[1].is_other);
    assert_eq!(lock(&state).pending["ask-1"].questions.as_ref().unwrap()[1], "Which sections should I include?");
    proc.stop(Duration::from_millis(100)).unwrap();
}

#[test]
fn ask_user_question_answers_use_question_text_and_join_labels() {
    let pending = PendingApproval {
        request_id: "ask-1".into(),
        input: ask_user_question_input(),
        suggestions: None,
        _tool_use_id: None,
        exit_plan: false,
        questions: Some(vec!["How should I format the output?".into(), "Which sections should I include?".into()]),
    };
    let answers = BTreeMap::from([
        ("0".to_string(), vec!["Summary".to_string()]),
        ("1".to_string(), vec!["Introduction".to_string(), "Conclusion".to_string()]),
    ]);
    assert_eq!(answers_response(&pending, &answers), json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": "ask-1",
            "response": {
                "behavior": "allow",
                "updatedInput": {
                    "questions": ask_user_question_input()["questions"],
                    "answers": {
                        "How should I format the output?": "Summary",
                        "Which sections should I include?": "Introduction, Conclusion"
                    }
                }
            }
        }
    }));
    let free = BTreeMap::from([("0".to_string(), vec!["  表にして  ".to_string()]), ("1".to_string(), vec![])]);
    let response = answers_response(&pending, &free);
    assert_eq!(response["response"]["response"]["updatedInput"]["answers"],
        json!({"How should I format the output?": "表にして"}));
}

#[cfg(unix)]
#[test]
fn answering_questions_emits_answers_before_resolving() {
    let spec = super::super::location::LaunchSpec {
        program: "cat".into(), args: Vec::new(), cwd: None, env: Vec::new(),
    };
    let proc = Arc::new(ChildProc::spawn(&spec).unwrap());
    let (_, state) = replay("");
    let (tx, rx) = mpsc::channel();
    let request = json!({"type": "control_request", "request_id": "ask-1", "request": {
        "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "toolu-ask",
        "input": ask_user_question_input(),
    }});
    handle_control_request(&request, &proc, &state, &tx);
    assert!(rx.try_iter().any(|event| matches!(event, AgentEvent::Approval { .. })));
    let live = ClaudeLive {
        proc, state, prompt_gate: Mutex::new(()), events: tx,
    };
    let answers = BTreeMap::from([
        ("0".to_string(), vec!["  表にして  ".to_string()]),
        ("1".to_string(), vec!["Introduction".to_string(), "".to_string(), "Conclusion".to_string()]),
    ]);
    live.answer_input("ask-1", &answers).unwrap();
    assert_eq!(rx.try_recv().unwrap(), AgentEvent::QuestionsAnswered { answers: vec![
        QuestionAnswer { question: "How should I format the output?".into(), answer: "表にして".into() },
        QuestionAnswer { question: "Which sections should I include?".into(), answer: "Introduction, Conclusion".into() },
    ] });
    assert!(matches!(rx.try_recv().unwrap(), AgentEvent::ApprovalResolved { approval_id, .. } if approval_id == "ask-1"));
}

#[test]
fn plain_tools_cannot_be_answered_as_questions() {
    assert!(ask_user_questions(&json!({"command": "ls"})).is_none());
    assert!(ask_user_questions(&json!({"questions": []})).is_none());
}

#[test]
fn steer_is_unsupported() {
    assert!(!ClaudeAdapter::new().capabilities().steer);
    assert!(ClaudeAdapter::new().capabilities().mid_turn_prompt);
}

#[test]
fn long_assistant_text_is_bounded() {
    let long = "あ".repeat(ITEM_TEXT_MAX_BYTES);
    let line = json!({
        "type": "assistant",
        "session_id": "s",
        "message": {
            "id": "m1",
            "role": "assistant",
            "content": [{"type": "text", "text": long}]
        }
    });
    let (events, _) = replay(&line.to_string());
    match &events[0] {
        AgentEvent::Item { text, .. } => {
            assert!(text.len() <= ITEM_TEXT_MAX_BYTES);
            assert!(text.ends_with(crate::agent::BOUND_MARKER));
        }
        other => panic!("{other:?}"),
    }
}
