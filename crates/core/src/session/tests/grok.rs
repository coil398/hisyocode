use super::*;

#[test]
fn grok_session_maps_summary_and_chat() {
    let dir = Tmp::dir("grok");
    let updates = dir.path().join("updates.jsonl");
    fs::write(
        &updates,
        r#"{"timestamp":1700000000000,"cwd":"/proj/clock","model":"grok-4","params":{"update":{"sessionUpdate":"user_message_chunk","content":{"text":"時計に秒を出して"}}}}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("chat_history.jsonl"),
        r#"{"type":"user","content":"時計に秒を出して"}
{"type":"assistant","content":"クリックで秒のオンオフにした。"}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("summary.json"),
        r#"{"session_summary":"時計の秒表示","info":{"id":"abc-1"}}"#,
    )
    .unwrap();
    let now = (T0 + 1_000) as u128;
    let agent = parsers::parse_jsonl(&updates, "grok", T0 as u128, now).expect("grok");
    let session = from_agent(&agent);
    assert_eq!(session.id, SessionId("abc-1".into()));
    assert_eq!(session.agent, AgentKind::Grok);
    assert_eq!(session.title.as_deref(), Some("時計の秒表示"));
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/proj/clock")));
    assert_eq!(session.model.model.as_deref(), Some("grok-4"));
    assert_eq!(session.parent, None);
    assert!(session.pending_approvals.is_empty());
    assert_eq!(session.turns.len(), 1);
    assert_eq!(roles(&session.turns[0].items), ["user", "assistant"]);
    assert_eq!(
        session.turns[0].items[1],
        TurnItem::AssistantMessage {
            text: "クリックで秒のオンオフにした。".into()
        }
    );
    assert_eq!(session.model.effort, None);
    assert_eq!(session.context, None);
}

#[test]
fn grok_turn_status_and_duration() {
    let dir = Tmp::dir("grok-turns");
    let updates = dir.path().join("updates.jsonl");
    fs::write(
        &updates,
        r#"{"timestamp":1700000100,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s1","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000105,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","elapsed_ms":4800,"prompt_id":"p1"}}}
{"timestamp":1700000200,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"user_message_chunk","content":{"text":"next"}}}}
{"timestamp":1700000212,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","elapsed_ms":11000,"prompt_id":"p2"}}}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("chat_history.jsonl"),
        r#"{"type":"user","content":"hello"}
{"type":"assistant","content":"reply one"}
{"type":"user","content":"next"}
{"type":"assistant","content":"reply two"}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("summary.json"),
        r#"{"session_summary":"hello","info":{"id":"s1"}}"#,
    )
    .unwrap();
    let now = (1_700_000_212_000u64 + 120_000) as u128;
    let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_100_000, now).expect("grok");
    let session = from_agent(&agent);
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
    assert_eq!(session.turns.len(), 2);
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    assert_eq!(session.turns[1].status, TurnStatus::Completed);
    assert_eq!(session.turns[0].started_at, Some(1_700_000_100_000));
    assert_eq!(session.turns[0].completed_at, Some(1_700_000_105_000));
    assert_eq!(session.turns[1].started_at, Some(1_700_000_200_000));
    assert_eq!(session.turns[1].completed_at, Some(1_700_000_212_000));
    assert_eq!(
        session.turns[0].completed_at.unwrap() - session.turns[0].started_at.unwrap(),
        5_000
    );
    assert_eq!(
        session.turns[1].completed_at.unwrap() - session.turns[1].started_at.unwrap(),
        12_000
    );
    assert_eq!(roles(&session.turns[0].items), ["user", "assistant"]);
    assert_eq!(roles(&session.turns[1].items), ["user", "assistant"]);
}

#[test]
fn grok_cancelled_turn_is_interrupted() {
    let dir = Tmp::dir("grok-cancel");
    let updates = dir.path().join("updates.jsonl");
    fs::write(
        &updates,
        r#"{"timestamp":1700000300,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s2","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000310,"method":"_x.ai/session/update","params":{"sessionId":"s2","update":{"sessionUpdate":"turn_completed","stop_reason":"cancelled","elapsed_ms":9000,"prompt_id":"p1"}}}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("chat_history.jsonl"),
        r#"{"type":"user","content":"hello"}
{"type":"assistant","content":"stopped"}
"#,
    )
    .unwrap();
    let now = (1_700_000_310_000u64 + 120_000) as u128;
    let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_300_000, now).expect("grok");
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].status, TurnStatus::Interrupted);
    assert_eq!(session.turns[0].completed_at, Some(1_700_000_310_000));
    assert_eq!(session.turns[0].started_at, Some(1_700_000_300_000));
}

#[test]
fn grok_stop_reason_error_fails_turn() {
    let dir = Tmp::dir("grok-stop-error");
    let updates = dir.path().join("updates.jsonl");
    fs::write(
        &updates,
        r#"{"timestamp":1700000900,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s7","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000908,"method":"session/update","params":{"sessionId":"s7","update":{"sessionUpdate":"turn_completed","stop_reason":"error","agent_result":"API Error: rate limit reached"}}}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("chat_history.jsonl"),
        r#"{"type":"user","content":"hello"}
{"type":"assistant","content":"stopped"}
"#,
    )
    .unwrap();
    let now = (1_700_000_908_000u64 + 120_000) as u128;
    let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_900_000, now).expect("grok");
    let session = from_agent(&agent);
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].status, TurnStatus::Failed(ErrorClass::UsageLimit));
    assert_eq!(session.turns[0].completed_at, Some(1_700_000_908_000));
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::Error { class: ErrorClass::UsageLimit, message }
            if message == "API Error: rate limit reached"
    )));
}

#[test]
fn grok_retry_state_does_not_fail_completed_turn() {
    let dir = Tmp::dir("grok-retry");
    let updates = dir.path().join("updates.jsonl");
    fs::write(
        &updates,
        r#"{"timestamp":1700001000,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s8","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700001004,"method":"session/update","params":{"sessionId":"s8","update":{"sessionUpdate":"retry_state","error_type":"http","reason":"Transport error: error decoding response body","attempt":1,"max_retries":3}}}
{"timestamp":1700001008,"method":"session/update","params":{"sessionId":"s8","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn"}}}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("chat_history.jsonl"),
        r#"{"type":"user","content":"hello"}
{"type":"assistant","content":"done"}
"#,
    )
    .unwrap();
    let now = (1_700_001_008_000u64 + 120_000) as u128;
    let agent = parsers::parse_jsonl(&updates, "grok", 1_700_001_000_000, now).expect("grok");
    let session = from_agent(&agent);
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    assert_eq!(session.turns[0].completed_at, Some(1_700_001_008_000));
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::Error { class: ErrorClass::Transport, message }
            if message == "Transport error: error decoding response body"
    )));
}

#[test]
fn grok_turn_usage_and_context() {
    let dir = Tmp::dir("grok-usage");
    let updates = dir.path().join("updates.jsonl");
    fs::write(
        &updates,
        r#"{"timestamp":1700000400,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s3","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000408,"method":"session/update","params":{"sessionId":"s3","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","elapsed_ms":7000,"usage":{"inputTokens":100,"outputTokens":20,"cachedReadTokens":40,"cacheCreationTokens":10,"reasoningTokens":5,"totalTokens":175,"costUsdTicks":12345}}}}
{"timestamp":1700000500,"method":"session/update","params":{"sessionId":"s3","update":{"sessionUpdate":"user_message_chunk","content":{"text":"next"}}}}
{"timestamp":1700000512,"method":"session/update","params":{"sessionId":"s3","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn","elapsed_ms":11000,"usage":{"inputTokens":200,"outputTokens":11,"cachedReadTokens":50,"cacheCreationTokens":7,"reasoningTokens":3,"totalTokens":271,"costUsdTicks":99}}}}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("chat_history.jsonl"),
        r#"{"type":"user","content":"hello"}
{"type":"assistant","content":"one"}
{"type":"user","content":"next"}
{"type":"assistant","content":"two"}
"#,
    )
    .unwrap();
    let now = (1_700_000_512_000u64 + 120_000) as u128;
    let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_400_000, now).expect("grok");
    let session = from_agent(&agent);
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
    assert_eq!(session.model.effort, None);
    assert_eq!(session.turns.len(), 2);
    assert_eq!(
        session.turns[0].usage,
        Some(TokenUsage {
            input: 100,
            cached_input: 40,
            cache_write: 10,
            output: 20,
            reasoning: 5,
        })
    );
    assert_eq!(
        session.turns[1].usage,
        Some(TokenUsage {
            input: 200,
            cached_input: 50,
            cache_write: 7,
            output: 11,
            reasoning: 3,
        })
    );
    assert_eq!(
        session.context,
        Some(ContextWindow {
            used: 257,
            max: None,
            auto_compact_threshold: None,
        })
    );
}

#[test]
fn grok_execute_command() {
    let dir = Tmp::dir("grok-exec");
    let updates = dir.path().join("updates.jsonl");
    fs::write(
        &updates,
        r#"{"timestamp":1700000600,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s4","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000602,"method":"session/update","params":{"sessionId":"s4","update":{"sessionUpdate":"tool_call","toolCallId":"c1","title":"execute","rawInput":{"command":"ls /tmp/proj"},"_meta":{"x.ai/tool":{"name":"run_terminal_command"}}}}}
{"timestamp":1700000603,"method":"session/update","params":{"sessionId":"s4","update":{"sessionUpdate":"tool_call_update","toolCallId":"c1","kind":"execute","status":"completed","content":[{"type":"content","content":{"type":"text","text":"a.txt"}}]}}}
{"timestamp":1700000604,"method":"session/update","params":{"sessionId":"s4","update":{"sessionUpdate":"tool_call","toolCallId":"c2","title":"run_terminal_command","rawInput":{"command":"false"},"_meta":{"x.ai/tool":{"name":"run_terminal_command"}}}}}
{"timestamp":1700000605,"method":"session/update","params":{"sessionId":"s4","update":{"sessionUpdate":"tool_call_update","toolCallId":"c2","kind":"execute","status":"failed","content":[{"type":"content","content":{"type":"text","text":"nope"}}]}}}
{"timestamp":1700000608,"method":"session/update","params":{"sessionId":"s4","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn"}}}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("chat_history.jsonl"),
        r#"{"type":"user","timestamp":1700000600,"content":"hello"}
{"type":"assistant","timestamp":1700000607,"content":"done"}
"#,
    )
    .unwrap();
    let now = (1_700_000_608_000u64 + 120_000) as u128;
    let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_600_000, now).expect("grok");
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
    let commands: Vec<_> = session.turns[0]
        .items
        .iter()
        .filter(|item| matches!(item, TurnItem::Command { .. }))
        .cloned()
        .collect();
    assert_eq!(
        commands,
        [
            TurnItem::Command {
                context: CommandContext { started_at: Some(1_700_000_602_000), cwd: None },
                command: "ls /tmp/proj".into(),
                exit_code: None,
                output: Some("a.txt".into()),
                end: CommandEnd::Succeeded,
            },
            TurnItem::Command {
                context: CommandContext { started_at: Some(1_700_000_604_000), cwd: None },
                command: "false".into(),
                exit_code: Some(1),
                output: Some("nope".into()),
                end: CommandEnd::Failed,
            },
        ]
    );
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::UserMessage { text } if text == "hello"
    )));
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } if name == "execute" || name == "run_terminal_command"
    )));
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::AssistantMessage { text } if text == "execute" || text == "run_terminal_command"
    )));
}

#[test]
fn grok_file_changes_from_edits() {
    let dir = Tmp::dir("grok-file");
    let updates = dir.path().join("updates.jsonl");
    fs::write(
        &updates,
        r#"{"timestamp":1700000700,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s5","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000702,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call","toolCallId":"e1","title":"search_replace","rawInput":{"file_path":"/tmp/proj/a.txt","old_string":"a","new_string":"b\nc"},"_meta":{"x.ai/tool":{"name":"search_replace"}}}}}
{"timestamp":1700000703,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call_update","toolCallId":"e1","kind":"edit","status":"completed","locations":[{"path":"/tmp/proj/a.txt"}]}}}
{"timestamp":1700000704,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call","toolCallId":"e2","title":"write","rawInput":{"file_path":"/tmp/proj/c.txt","content":"x\ny\nz"},"_meta":{"x.ai/tool":{"name":"write"}}}}}
{"timestamp":1700000705,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call_update","toolCallId":"e2","kind":"edit","status":"completed","locations":[{"path":"/tmp/proj/c.txt"}]}}}
{"timestamp":1700000706,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call","toolCallId":"e3","title":"search_replace","kind":"edit","rawInput":{"file_path":"/tmp/proj/d.txt","old_string":"z","new_string":"qq"},"_meta":{"x.ai/tool":{"name":"search_replace"}}}}}
{"timestamp":1700000707,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"tool_call_update","toolCallId":"e3","kind":"edit","status":"failed","locations":[{"path":"/tmp/proj/d.txt"}]}}}
{"timestamp":1700000708,"method":"session/update","params":{"sessionId":"s5","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn"}}}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("chat_history.jsonl"),
        r#"{"type":"user","timestamp":1700000700,"content":"hello"}
{"type":"assistant","timestamp":1700000702,"content":"search_replace"}
{"type":"assistant","timestamp":1700000704,"content":"write"}
{"type":"assistant","timestamp":1700000707,"content":"done"}
"#,
    )
    .unwrap();
    let now = (1_700_000_708_000u64 + 120_000) as u128;
    let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_700_000, now).expect("grok");
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
    let files: Vec<_> = session.turns[0]
        .items
        .iter()
        .filter(|item| matches!(item, TurnItem::FileChange { .. }))
        .cloned()
        .collect();
    assert_eq!(
        files,
        [
            TurnItem::FileChange {
                path: PathBuf::from("/tmp/proj/a.txt"),
                additions: Some(2),
                deletions: Some(1),
            },
            TurnItem::FileChange {
                path: PathBuf::from("/tmp/proj/c.txt"),
                additions: Some(3),
                deletions: None,
            },
        ]
    );
    assert!(files.iter().all(|item| !matches!(
        item,
        TurnItem::FileChange { path, .. } if path.ends_with("d.txt")
    )));
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } if grok_file_tool(name)
    )));
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::AssistantMessage { text } if grok_file_tool(text)
    )));
}

#[test]
fn grok_plan_steps() {
    let dir = Tmp::dir("grok-plan");
    let updates = dir.path().join("updates.jsonl");
    fs::write(
        &updates,
        r#"{"timestamp":1700000800,"method":"session/update","cwd":"/tmp/proj","params":{"sessionId":"s6","update":{"sessionUpdate":"user_message_chunk","content":{"text":"hello"}}}}
{"timestamp":1700000802,"method":"session/update","params":{"sessionId":"s6","update":{"sessionUpdate":"plan","entries":[{"content":"read","priority":"high","status":"completed"},{"content":"edit","priority":"medium","status":"in_progress"},{"content":"test","priority":"low","status":"pending"}]}}}
{"timestamp":1700000804,"method":"session/update","params":{"sessionId":"s6","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"todo_write","kind":"think","content":{"text":"todo_write"},"rawInput":{"merge":true,"todos":[{"content":"read","status":"completed","id":"1"},{"content":"edit","status":"in_progress","id":"2"},{"content":"test","status":"pending","id":"3"}]},"_meta":{"x.ai/tool":{"name":"todo_write"}}}}}
{"timestamp":1700000805,"method":"session/update","params":{"sessionId":"s6","update":{"sessionUpdate":"tool_call_update","toolCallId":"t1","kind":"think","rawInput":{"merge":false,"todos":[{"content":"read","status":"completed","id":"1"},{"content":"edit","status":"in_progress","id":"2"},{"content":"test","status":"pending","id":"3"}]}}}}
{"timestamp":1700000808,"method":"session/update","params":{"sessionId":"s6","update":{"sessionUpdate":"turn_completed","stop_reason":"end_turn"}}}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("chat_history.jsonl"),
        r#"{"type":"user","timestamp":1700000800,"content":"hello"}
{"type":"assistant","timestamp":1700000802,"content":"plan"}
{"type":"assistant","timestamp":1700000803,"content":"think"}
{"type":"assistant","timestamp":1700000807,"content":"done"}
"#,
    )
    .unwrap();
    let now = (1_700_000_808_000u64 + 120_000) as u128;
    let agent = parsers::parse_jsonl(&updates, "grok", 1_700_000_800_000, now).expect("grok");
    let session = from_agent(&agent);
    assert_eq!(session.turns.len(), 1);
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/proj")));
    let steps = vec![
        PlanStep {
            text: "read".into(),
            status: PlanStepStatus::Completed,
        },
        PlanStep {
            text: "edit".into(),
            status: PlanStepStatus::InProgress,
        },
        PlanStep {
            text: "test".into(),
            status: PlanStepStatus::Pending,
        },
    ];
    let plans: Vec<_> = session.turns[0]
        .items
        .iter()
        .filter(|item| matches!(item, TurnItem::Plan { .. }))
        .cloned()
        .collect();
    assert_eq!(
        plans,
        [
            TurnItem::Plan {
                steps: steps.clone(),
            },
            TurnItem::Plan { steps },
        ]
    );
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::UserMessage { text } if text == "hello"
    )));
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } if grok_plan_tool(name)
    )));
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::AssistantMessage { text } if grok_plan_tool(text)
    )));
}
