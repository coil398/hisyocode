use super::*;

#[test]
fn claude_session_maps_usage_parent_and_reasoning() {
    let now = (T0 + 2_000) as u128;
    let agent = parse(
        "claude",
        "claude",
        r#"{"timestamp":1700000000000,"type":"user","isSidechain":true,"sessionId":"child-c","parentSessionId":"parent-c","cwd":"/work","message":{"role":"user","content":[{"type":"text","text":"子タスク"}]}}
{"timestamp":1700000001000,"type":"assistant","message":{"model":"claude-sonnet-4","usage":{"input_tokens":10,"cache_read_input_tokens":4,"cache_creation_input_tokens":1,"output_tokens":6},"content":[{"type":"thinking","thinking":"見る"},{"type":"text","text":"完了"}]}}
"#,
        now,
    );
    let session = from_agent(&agent);
    assert_eq!(session.id, SessionId("child-c".into()));
    assert_eq!(session.agent, AgentKind::Claude);
    assert_eq!(session.title.as_deref(), Some("子タスク"));
    assert_eq!(session.cwd.as_deref(), Some(Path::new("/work")));
    assert_eq!(session.parent, Some(SessionId("parent-c".into())));
    assert_eq!(session.model.model.as_deref(), Some("claude-sonnet-4"));
    assert_eq!(session.model.effort, None);
    // この行の message.usage が context used になる。上限フィールドは無い。
    assert_eq!(
        session.context,
        Some(ContextWindow {
            used: 15,
            max: None,
            auto_compact_threshold: None,
        })
    );
    assert_eq!(
        session.usage,
        TokenUsage {
            input: 10,
            cached_input: 5,
            cache_write: 0,
            output: 6,
            reasoning: 0,
        }
    );
    assert_eq!(session.turns.len(), 1);
    assert_eq!(
        roles(&session.turns[0].items),
        ["user", "assistant", "reasoning"]
    );
    assert_eq!(session.turns[0].status, TurnStatus::Running);
    assert_eq!(session.turns[0].started_at, Some(T0));
    assert_eq!(session.turns[0].completed_at, None);
    assert_eq!(session.git, None);
}

fn claude_line(at: u64, role: &str, extra: &str, content: &str) -> String {
    format!(
        r#"{{"timestamp":{at},"type":"{role}"{extra},"sessionId":"sess-claude","cwd":"/tmp/proj","message":{{"role":"{role}","content":{content}}}}}"#
    )
}

pub(super) fn claude_text(text: &str) -> String {
    format!(r#"[{{"type":"text","text":"{text}"}}]"#)
}

fn claude_body(lines: &[String]) -> String {
    let mut body = lines.join("\n");
    body.push('\n');
    body
}

#[test]
fn claude_assistant_markdown_keeps_breaks() {
    let now = (T0 + 2_000) as u128;
    let markdown = concat!(
        "## 方針\n\n既存コードを確認します。\n\n",
        "- ミドルウェアを追加\n- テストを書く\n\n",
        "```rust\nfn limit() {}\n```",
    );
    let escaped = markdown.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    let body = claude_body(&[
        claude_line(T0, "user", "", &claude_text("README のセットアップ手順を更新")),
        claude_line(
            T0 + 1_000,
            "assistant",
            "",
            &format!(r#"[{{"type":"text","text":"{escaped}"}}]"#),
        ),
    ]);
    let session = from_agent(&parse("claude-md", "claude", &body, now));
    let text = session
        .turns
        .iter()
        .flat_map(|turn| turn.items.iter())
        .find_map(|item| match item {
            TurnItem::AssistantMessage { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("assistant text");
    assert!(text.contains("## 方針\n"), "{text}");
    assert!(text.contains("- ミドルウェアを追加\n"), "{text}");
    assert!(text.contains("```rust\nfn limit() {}\n```"), "{text}");
    let blocks = crate::text::markdown::parse(text);
    assert!(
        matches!(
            blocks.first(),
            Some(crate::text::markdown::Block::Heading { level: 2, text }) if text == "方針"
        ),
        "{blocks:?}"
    );
    assert!(
        blocks
            .iter()
            .any(|block| matches!(block, crate::text::markdown::Block::List(_))),
        "{blocks:?}"
    );
    assert!(
        blocks.iter().any(|block| matches!(
            block,
            crate::text::markdown::Block::Code { lang, text }
                if lang.as_deref() == Some("rust") && text.contains("fn limit()")
        )),
        "{blocks:?}"
    );
}

#[test]
fn claude_turn_status_and_duration() {
    let now = (T0 + 86_400_000) as u128;
    let body = claude_body(&[
        claude_line(T0, "user", "", &claude_text("hello")),
        claude_line(T0 + 1_000, "assistant", "", r#"[{"type":"thinking","thinking":"plan"}]"#),
        claude_line(T0 + 5_000, "assistant", "", &claude_text("done")),
        claude_line(T0 + 10_000, "user", "", &claude_text("again")),
        claude_line(T0 + 12_000, "assistant", "", &claude_text("ok")),
    ]);
    let session = from_agent(&parse("claude-status", "claude", &body, now));
    assert_eq!(session.turns.len(), 2);
    assert_eq!(session.turns[0].status, TurnStatus::Completed);
    assert_eq!(session.turns[0].started_at, Some(T0));
    assert_eq!(session.turns[0].completed_at, Some(T0 + 5_000));
    assert_eq!(session.turns[1].status, TurnStatus::Completed);
    assert_eq!(session.turns[1].started_at, Some(T0 + 10_000));
    assert_eq!(session.turns[1].completed_at, Some(T0 + 12_000));
}

#[test]
fn claude_interrupt_marks_previous_turn() {
    let now = (T0 + 86_400_000) as u128;
    let body = claude_body(&[
        claude_line(T0, "user", "", &claude_text("hello")),
        claude_line(T0 + 1_000, "assistant", "", &claude_text("working")),
        claude_line(T0 + 2_000, "user", "", &claude_text("[Request interrupted by user]")),
        claude_line(T0 + 4_000, "user", "", &claude_text("next")),
        claude_line(T0 + 5_000, "assistant", "", &claude_text("ok")),
    ]);
    let session = from_agent(&parse("claude-interrupt", "claude", &body, now));
    let statuses: Vec<TurnStatus> = session.turns.iter().map(|turn| turn.status.clone()).collect();
    assert_eq!(
        statuses,
        [TurnStatus::Interrupted, TurnStatus::Interrupted, TurnStatus::Completed]
    );
    assert_eq!(session.turns[0].completed_at, Some(T0 + 1_000));
}

#[test]
fn claude_api_error_fails_turn() {
    let now = (T0 + 86_400_000) as u128;
    let body = claude_body(&[
        claude_line(T0, "user", "", &claude_text("hello")),
        claude_line(
            T0 + 2_000,
            "assistant",
            r#","isApiErrorMessage":true"#,
            &claude_text("API Error: rate limit reached"),
        ),
    ]);
    let session = from_agent(&parse("claude-error", "claude", &body, now));
    assert_eq!(session.turns.len(), 1);
    let turn = &session.turns[0];
    assert_eq!(turn.status, TurnStatus::Failed(ErrorClass::UsageLimit));
    assert_eq!(turn.completed_at, Some(T0 + 2_000));
    assert!(turn.items.iter().any(|item| matches!(
        item,
        TurnItem::Error { class: ErrorClass::UsageLimit, message } if message.contains("rate limit")
    )));
}

#[test]
fn claude_error_classes() {
    let now = (T0 + 86_400_000) as u128;
    let cases = [
        (r#","isApiErrorMessage":true,"error":"authentication_failed""#, "Please run /login", ErrorClass::Permission),
        (r#","isApiErrorMessage":true,"error":"rate_limit""#, "slow down", ErrorClass::UsageLimit),
        (r#","isApiErrorMessage":true,"error":"server_error""#, "API Error: 500", ErrorClass::Provider),
        (r#","isApiErrorMessage":true"#, "API Error: Connection error.", ErrorClass::Transport),
        (r#","isApiErrorMessage":true"#, "Claude usage limit reached", ErrorClass::UsageLimit),
        (r#","isApiErrorMessage":true"#, "You've hit your session limit · resets 12:30am (Asia/Tokyo)", ErrorClass::UsageLimit),
        (r#","isApiErrorMessage":true"#, "You've hit your 5-hour limit · resets 12:30am (Asia/Tokyo)", ErrorClass::UsageLimit),
        (r#","isApiErrorMessage":true"#, "You've hit your weekly limit · resets Oct 22, 2:50am (Asia/Tokyo)", ErrorClass::UsageLimit),
        (r#","isApiErrorMessage":true,"error":"unknown""#, "API Error: overloaded", ErrorClass::Provider),
    ];
    for (index, (extra, text, want)) in cases.into_iter().enumerate() {
        let body = claude_body(&[
            claude_line(T0, "user", "", &claude_text("hello")),
            claude_line(T0 + 1_000, "assistant", extra, &claude_text(text)),
        ]);
        let session = from_agent(&parse(&format!("claude-class-{index}"), "claude", &body, now));
        assert_eq!(session.turns[0].status, TurnStatus::Failed(want.clone()), "{text}");
        assert!(session.turns[0].items.iter().any(|item| matches!(
            item,
            TurnItem::Error { class, message } if *class == want && message == text
        )), "{text}");
    }
}

#[test]
fn claude_bash_command_with_result() {
    let now = (T0 + 86_400_000) as u128;
    let bash = |id: &str| {
        format!(
            r#"[{{"type":"tool_use","name":"Bash","id":"{id}","input":{{"command":"ls /tmp/proj"}}}}]"#
        )
    };
    let result = |id: &str, content: &str, is_error: bool| {
        format!(
            r#"[{{"type":"tool_result","tool_use_id":"{id}","content":"{content}","is_error":{is_error}}}]"#
        )
    };
    let ok = claude_body(&[
        claude_line(T0, "user", "", &claude_text("hello")),
        claude_line(T0 + 1_000, "assistant", "", &bash("tu1")),
        claude_line(T0 + 2_000, "user", "", &result("tu1", "a.txt", false)),
        claude_line(T0 + 3_000, "assistant", "", &claude_text("done")),
    ]);
    let session = from_agent(&parse("claude-bash", "claude", &ok, now));
    assert_eq!(session.turns.len(), 1);
    assert_eq!(
        session.turns[0].items,
        [
            TurnItem::UserMessage {
                text: "hello".into()
            },
            TurnItem::Command {
                context: CommandContext { started_at: Some(T0 + 1_000), cwd: Some("/tmp/proj".into()) },
                command: "ls /tmp/proj".into(),
                exit_code: None,
                output: Some("a.txt".into()),
                end: CommandEnd::Succeeded,
            },
            TurnItem::AssistantMessage {
                text: "done".into()
            },
        ]
    );
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } if name == "Bash"
    )));

    let err = claude_body(&[
        claude_line(T0, "user", "", &claude_text("hello")),
        claude_line(T0 + 1_000, "assistant", "", &bash("tu2")),
        claude_line(T0 + 2_000, "user", "", &result("tu2", "nope", true)),
        claude_line(T0 + 3_000, "assistant", "", &claude_text("done")),
    ]);
    let session = from_agent(&parse("claude-bash-err", "claude", &err, now));
    assert_eq!(session.turns.len(), 1);
    assert_eq!(
        session.turns[0]
            .items
            .iter()
            .find(|item| matches!(item, TurnItem::Command { .. })),
        Some(&TurnItem::Command {
            context: CommandContext { started_at: Some(T0 + 1_000), cwd: Some("/tmp/proj".into()) },
            command: "ls /tmp/proj".into(),
            exit_code: None,
            output: Some("nope".into()),
            end: CommandEnd::Failed,
        })
    );
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } if name == "Bash"
    )));
}

#[test]
fn claude_file_changes_from_edit_tools() {
    let now = (T0 + 86_400_000) as u128;
    let edit = r#"[{"type":"tool_use","name":"Edit","id":"e1","input":{"file_path":"/tmp/proj/a.txt","old_string":"a","new_string":"b\nc"}}]"#;
    let multi = r#"[{"type":"tool_use","name":"MultiEdit","id":"e2","input":{"file_path":"/tmp/proj/b.txt","edits":[{"old_string":"a","new_string":"b"},{"old_string":"c\nd","new_string":"e\nf\ng"}]}}]"#;
    let write = r#"[{"type":"tool_use","name":"Write","id":"e3","input":{"file_path":"/tmp/proj/c.txt","content":"x\ny\nz"}}]"#;
    let bad = r#"[{"type":"tool_use","name":"Edit","id":"e4","input":{"file_path":"/tmp/proj/d.txt","old_string":"z","new_string":"qq"}}]"#;
    let err = r#"[{"type":"tool_result","tool_use_id":"e4","content":"failed","is_error":true}]"#;
    let body = claude_body(&[
        claude_line(T0, "user", "", &claude_text("hello")),
        claude_line(T0 + 1_000, "assistant", "", edit),
        claude_line(T0 + 2_000, "assistant", "", multi),
        claude_line(T0 + 3_000, "assistant", "", write),
        claude_line(T0 + 4_000, "assistant", "", bad),
        claude_line(T0 + 5_000, "user", "", err),
        claude_line(T0 + 6_000, "assistant", "", &claude_text("done")),
    ]);
    let session = from_agent(&parse("claude-file", "claude", &body, now));
    assert_eq!(session.turns.len(), 1);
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
                path: PathBuf::from("/tmp/proj/b.txt"),
                additions: Some(4),
                deletions: Some(3),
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
        TurnItem::AssistantMessage { text } if claude_edit_tool(text)
    )));
    let tool_names: Vec<&str> = session.turns[0]
        .items
        .iter()
        .filter_map(|item| match item {
            TurnItem::OtherTool { name } if claude_edit_tool(name) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_names, ["Edit"]);
}

#[test]
fn claude_tool_names_stay_separate_from_assistant_messages() {
    let calls = r#"[{"type":"text","text":"調べます"},{"type":"tool_use","name":"Read","id":"r1","input":{}},{"type":"tool_use","name":"Glob","id":"g1","input":{}}]"#;
    let body = claude_body(&[
        claude_line(T0, "user", "", &claude_text("hello")),
        claude_line(T0 + 1_000, "assistant", "", calls),
    ]);
    let session = from_agent(&parse("claude-tools", "claude", &body, (T0 + 10_000) as u128));
    assert!(session.turns[0].items.iter().any(|item| matches!(
        item, TurnItem::AssistantMessage { text } if text == "調べます"
    )));
    let tools: Vec<_> = session.turns[0].items.iter().filter_map(|item| match item {
        TurnItem::OtherTool { name } => Some(name.as_str()),
        _ => None,
    }).collect();
    assert_eq!(tools, ["Read", "Glob"]);
    let times = &session.turns[0].item_times;
    assert_eq!(times.len(), session.turns[0].items.len());
    assert!(times.keys().all(|&index| index < session.turns[0].items.len()));
    assert!(times.values().all(|time| time.started_at > 0 && time.updated_at >= time.started_at));
}

#[test]
fn claude_todowrite_plan() {
    let now = (T0 + 86_400_000) as u128;
    let todo = r#"[{"type":"tool_use","name":"TodoWrite","id":"t1","input":{"todos":[{"content":"read","status":"completed"},{"content":"edit","status":"in_progress"},{"content":"test","status":"pending"}]}}]"#;
    let body = claude_body(&[
        claude_line(T0, "user", "", &claude_text("hello")),
        claude_line(T0 + 1_000, "assistant", "", todo),
        claude_line(T0 + 2_000, "assistant", "", &claude_text("done")),
    ]);
    let session = from_agent(&parse("claude-todo", "claude", &body, now));
    assert_eq!(session.turns.len(), 1);
    let plans: Vec<_> = session.turns[0]
        .items
        .iter()
        .filter(|item| matches!(item, TurnItem::Plan { .. }))
        .cloned()
        .collect();
    assert_eq!(
        plans,
        [TurnItem::Plan {
            steps: vec![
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
            ],
        }]
    );
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::OtherTool { name } if name == "TodoWrite"
    )));
    assert!(!session.turns[0].items.iter().any(|item| matches!(
        item,
        TurnItem::AssistantMessage { text } if text == "TodoWrite"
    )));
}

#[test]
fn claude_turn_usage_and_effort() {
    let now = (T0 + 86_400_000) as u128;
    let usage_m1 = r#"{"input_tokens":10,"cache_read_input_tokens":4,"cache_creation_input_tokens":1,"output_tokens":6,"output_tokens_details":{"thinking_tokens":2}}"#;
    let usage_m2 = r#"{"input_tokens":5,"cache_read_input_tokens":2,"cache_creation_input_tokens":3,"output_tokens":1}"#;
    let usage_m3 = r#"{"input_tokens":8,"cache_read_input_tokens":1,"cache_creation_input_tokens":1,"output_tokens":3,"output_tokens_details":{"thinking_tokens":4}}"#;
    let assistant = |at: u64, id: &str, usage: &str, text: &str, extra: &str| {
        format!(
            r#"{{"timestamp":{at},"type":"assistant"{extra},"sessionId":"sess-claude","cwd":"/tmp/proj","message":{{"id":"{id}","role":"assistant","usage":{usage},"content":[{{"type":"text","text":"{text}"}}]}}}}"#
        )
    };
    let body = claude_body(&[
        claude_line(T0, "user", "", &claude_text("hello")),
        assistant(T0 + 1_000, "m1", usage_m1, "one", r#","effort":"low""#),
        assistant(T0 + 1_100, "m1", usage_m1, "one", ""),
        assistant(T0 + 2_000, "m2", usage_m2, "two", r#","perTurnEffort":"high""#),
        claude_line(T0 + 3_000, "user", "", &claude_text("again")),
        assistant(T0 + 4_000, "m3", usage_m3, "three", r#","effort":"medium""#),
    ]);
    let session = from_agent(&parse("claude-usage", "claude", &body, now));
    assert_eq!(session.turns.len(), 2);
    assert_eq!(
        session.turns[0].usage,
        Some(TokenUsage {
            input: 15,
            cached_input: 6,
            cache_write: 4,
            output: 7,
            reasoning: 2,
        })
    );
    assert_eq!(
        session.turns[1].usage,
        Some(TokenUsage {
            input: 8,
            cached_input: 1,
            cache_write: 1,
            output: 3,
            reasoning: 4,
        })
    );
    assert_eq!(session.model.effort, Some(ReasoningEffort::High));
    assert_eq!(
        session.context,
        Some(ContextWindow {
            used: 10,
            max: None,
            auto_compact_threshold: None,
        })
    );
}
