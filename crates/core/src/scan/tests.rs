use super::*;
use std::io::Write;

mod store;

#[test]
fn stale_scan_cleanup_keeps_current_process_snapshots() {
    let temp = tempfile::tempdir().unwrap();
    let dead = i32::MAX as u32;
    let stale = temp.path().join(format!("hisyocode-scan-{dead}-0"));
    let current = temp.path().join(format!("hisyocode-scan-{}-0", std::process::id()));
    fs::create_dir(&stale).unwrap();
    fs::write(stale.join("scan.db"), "snapshot").unwrap();
    fs::create_dir(&current).unwrap();

    clean_stale_scan_snapshots(temp.path(), |pid| {
        assert_eq!(pid, dead);
        PidState::Dead
    });

    assert!(!stale.exists());
    assert!(current.is_dir());
}

#[test]
fn stale_scan_cleanup_removes_only_canonical_snapshot_names() {
    let temp = tempfile::tempdir().unwrap();
    let dead = u32::MAX;
    let stale = temp.path().join(format!("hisyocode-scan-{dead}-0"));
    let other = [
        temp.path().join(format!("hisyocode-scan-{dead}-backup")),
        temp.path().join(format!("hisyocode-scan-{dead}-00")),
        temp.path().join("hisyocode-scan-01-0"),
    ];
    for path in std::iter::once(&stale).chain(&other) {
        fs::create_dir(path).unwrap();
    }

    let mut queries = Vec::new();
    clean_stale_scan_snapshots(temp.path(), |pid| {
        queries.push(pid);
        PidState::Dead
    });

    assert_eq!(queries, [dead]);
    assert!(!stale.exists());
    assert!(other.iter().all(|path| path.is_dir()));
}

#[test]
fn stale_scan_cleanup_keeps_unknown_snapshots_and_queries_each_pid_once() {
    let temp = tempfile::tempdir().unwrap();
    let unknown = u32::MAX;
    let snapshots: Vec<_> = (0..16).map(|serial| {
        let path = temp.path().join(format!("hisyocode-scan-{unknown}-{serial}"));
        fs::create_dir(&path).unwrap();
        path
    }).collect();
    let mut queries = Vec::new();
    clean_stale_scan_snapshots(temp.path(), |pid| {
        queries.push(pid);
        PidState::Unknown
    });

    assert_eq!(queries, [unknown]);
    assert!(snapshots.iter().all(|path| path.is_dir()));
}

#[test]
fn claude_hit_your_limit_messages_are_usage_limits() {
    for message in [
        "You've hit your session limit · resets 12:30am (Asia/Tokyo)",
        "You've hit your 5-hour limit · resets 12:30am (Asia/Tokyo)",
        "You've hit your weekly limit · resets Oct 22, 2:50am (Asia/Tokyo)",
    ] {
        assert_eq!(classify_error(message), ErrorClass::UsageLimit, "{message}");
    }
}

#[cfg(unix)]
#[test]
fn session_walk_follows_target_directories_once_and_ignores_cycles() {
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().join("sessions");
    let target = workspace.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(target.join("session.jsonl"), "{}\n").unwrap();
    symlink(&target, root.join("linked")).unwrap();
    symlink(&target, root.join("second-alias")).unwrap();
    symlink(&root, target.join("cycle")).unwrap();
    let files = walk_files(&root, FileKind::Jsonl, now_ms(), false);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, root.join("linked/session.jsonl"));
}

fn agent_from(name: &str, lines: &str) -> Agent {
    let p = std::env::temp_dir().join(format!("hisyocode-reason-{name}-{}.jsonl", std::process::id()));
    let mut f = fs::File::create(&p).unwrap();
    f.write_all(lines.as_bytes()).unwrap();
    f.flush().unwrap();
    let s = parse_jsonl(&p, "codex", 1, 1, true).expect("agent");
    let _ = fs::remove_file(&p);
    s
}

// 同じタイムスタンプ+同じ本文のメッセージが挟まって出ると
// turn id (t-<ts>:<hash>) が衝突して React の key が重複していた。
// 連番サフィックスで一意になること
#[test]
fn same_ts_same_text_turns_get_unique_ids() {
    let mk = |role: &str, typ: &str| {
        format!(
            "{{\"timestamp\":\"2026-08-24T00:00:10Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"{role}\",\"content\":[{{\"type\":\"{typ}\",\"text\":\"same text\"}}]}}}}\n"
        )
    };
    let mut body = String::new();
    body.push_str("{\"timestamp\":\"2026-08-24T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"dup-1\",\"cwd\":\"/proj\",\"model\":\"gpt-5\"}}\n");
    body.push_str(&mk("user", "input_text"));
    body.push_str(&mk("assistant", "output_text"));
    body.push_str(&mk("user", "input_text"));
    let s = agent_from("dup", &body);
    let ids: std::collections::HashSet<&str> = s.turns.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids.len(), s.turns.len(), "turn ids must be unique: {:?}", s.turns.iter().map(|t| &t.id).collect::<Vec<_>>());
    assert!(s.turns.len() >= 2);
}

// 壊れた行・バイナリ・切断JSONが混じっても有効行だけ拾って落ちないこと
#[test]
fn corrupt_jsonl_lines_are_skipped() {
    let mut body = String::new();
    body.push_str("{\"timestamp\":\"2026-08-24T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"corrupt-1\",\"cwd\":\"/proj\",\"model\":\"gpt-5\"}}\n");
    body.push_str("not json at all\n");
    body.push_str("{\"truncated\":\"li\n"); // 切断行
    body.push('\0'); // バイナリ
    body.push_str(&"x".repeat(200_000)); // 巨大ゴミ行
    body.push('\n');
    body.push_str("{\"timestamp\":\"2026-08-24T00:00:02Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"hello after garbage\"}]}}\n");
    let s = agent_from("corrupt", &body);
    assert_eq!(s.session_id, "corrupt-1");
    assert!(s.turns.iter().any(|t| t.text.contains("hello after garbage")));
}

#[test]
fn codex_token_count_total() {
    let s = agent_from(
        "tok",
        r#"{"timestamp":"2026-08-24T00:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":120000,"cached_input_tokens":100000,"output_tokens":2500,"reasoning_output_tokens":800},"last_token_usage":{"input_tokens":15000,"output_tokens":150}}}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":130000,"cached_input_tokens":110000,"output_tokens":3000,"reasoning_output_tokens":900}}}}
"#,
    );
    assert_eq!(s.tokens_in, 130000);
    assert_eq!(s.tokens_out, 3900);
    assert_eq!(s.token_stats.cached, 110000);
    assert_eq!(s.token_stats.reason, 900);
    assert_eq!(s.token_stats.output, 3000);
}

#[test]
fn claude_usage_still_adds() {
    let s = agent_from(
        "claude-tok",
        r#"{"type":"assistant","message":{"usage":{"input_tokens":10,"output_tokens":4},"content":[{"type":"text","text":"hi"}]}}
{"type":"assistant","message":{"usage":{"input_tokens":12,"output_tokens":5},"content":[{"type":"text","text":"yo"}]}}
"#,
    );
    assert_eq!(s.tokens_in, 22);
    assert_eq!(s.tokens_out, 9);
}

#[test]
fn grok_chat_history_not_identity() {
    let dir = std::env::temp_dir().join(format!("hisyocode-grok-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let updates = dir.join("updates.jsonl");
    fs::write(
        &updates,
        r#"{"params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"You are Grok 4.6 released by xAI. You are an interactive CLI that helps users with software engineering tasks. Your main goal is to complete the user's request"}}}}
{"params":{"update":{"sessionUpdate":"user_message_chunk","content":{"text":"時計に秒を出して"}}}}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("chat_history.jsonl"),
        r#"{"type":"user","content":"時計に秒を出して"}
{"type":"assistant","content":"クリックで秒のオンオフにした。"}
"#,
    )
    .unwrap();
    fs::write(dir.join("summary.json"), r#"{"session_summary":"時計の秒表示","info":{"id":"abc-1"}}"#).unwrap();
    let s = parse_jsonl(&updates, "grok", 1, 1, true).expect("agent");
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(s.name, "時計の秒表示");
    assert!(s.turns.iter().any(|t| t.role == "user" && t.text.contains("時計")));
    assert!(s.turns.iter().any(|t| t.role == "assistant" && t.text.contains("クリック")));
    assert!(!s.turns.iter().any(|t| t.text.contains("You are Grok")));
    assert_eq!(s.session_id, "abc-1");
}

#[test]
fn codex_detail_restores_large_exec_images_in_view_order_without_source_files() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let png = |width| {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(width, 12).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        format!("data:image/png;base64,{}", STANDARD.encode(bytes.into_inner()))
    };
    let output = serde_json::json!({
        "type": "custom_tool_call_output", "call_id": "call", "output": [
            {"type": "input_text", "text": "x".repeat(120_000)},
            {"type": "input_image", "image_url": png(30)},
            {"type": "input_image", "image_url": png(40)}
        ]
    });
    let lines = format!(r#"{{"timestamp":"2026-11-26T00:00:00Z","type":"session_meta","payload":{{"id":"images","cwd":"/missing"}}}}
{{"timestamp":"2026-11-26T00:00:01Z","type":"event_msg","payload":{{"type":"task_started","turn_id":"turn"}}}}
{{"timestamp":"2026-11-26T00:00:02Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"charts"}}]}}}}
{{"timestamp":"2026-11-26T00:00:03Z","type":"response_item","payload":{{"type":"custom_tool_call","name":"exec","call_id":"call"}}}}
{{"timestamp":"2026-11-26T00:00:04Z","type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"ImageView","id":"exec-a","path":"file:///missing/a.png"}}}}}}
{{"timestamp":"2026-11-26T00:00:05Z","type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"ImageView","id":"exec-b","path":"file:///missing/b.png"}}}}}}
{{"timestamp":"2026-11-26T00:00:06Z","type":"response_item","payload":{output}}}
{{"timestamp":"2026-11-26T00:00:07Z","type":"event_msg","payload":{{"type":"task_complete","turn_id":"turn"}}}}
"#);
    let session = crate::session::from_agent(&agent_from("exec-images", &lines));
    let context = crate::session::conversation_image::ImageContext::from(&session);
    let images: Vec<_> = session.turns.iter().flat_map(|turn| &turn.items).flat_map(|item| match item {
        TurnItem::OutputImages { images, tool: true } => images.as_slice(),
        _ => &[],
    }).collect();
    assert_eq!(images.len(), 2);
    for (image, (name, width)) in images.iter().zip([("a.png", 30), ("b.png", 40)]) {
        assert_eq!(image.filename(), name);
        let decoded = image.load(&context).unwrap().decode(2560, 2560).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (width, 12));
    }
}

#[test]
fn codex_shell_results_do_not_add_preview_cards_to_history() {
    let mut scan = CodexBuild::default();
    scan.note_item(&serde_json::json!({
        "type":"function_call","name":"exec_command","call_id":"shell",
        "arguments":{"cmd":"cat README.md"},
    }), 1);
    scan.note_item(&serde_json::json!({
        "type":"function_call_output","call_id":"shell","output":"ui://server/panel",
    }), 2);
    scan.note_item(&serde_json::json!({
        "type":"custom_tool_call_output","call_id":"other",
        "output":[{"type":"text","text":"```html\n<h1>README</h1>\n```"}],
    }), 3);
    assert!(matches!(&scan.trace.extras[..], [(1, TurnItem::Command { command, .. })]
        if command == "cat README.md"));
    scan.note_event(&serde_json::json!({
        "type":"mcp_tool_call_end","call_id":"mcp","result":{"content":[{
            "type":"resource","resource":{"mimeType":"text/html","text":"<p>Panel</p>"}
        }]},
    }), 4);
    assert!(matches!(&scan.trace.extras[..], [_, (4, TurnItem::OutputPreviews { previews })]
        if previews.len() == 1 && previews[0].source == "<p>Panel</p>"));
}

#[test]
fn codex_new_log_format_keeps_user_and_assistant_text() {
    let s = agent_from(
        "codex-new-format",
        r##"{"timestamp":"2026-11-26T00:00:00Z","type":"session_meta","payload":{"id":"t9","cwd":"/tmp/demo/repo"}}
{"timestamp":"2026-11-26T00:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"u1"}}
{"timestamp":"2026-11-26T00:00:01Z","type":"response_item","payload":{"type":"message","id":"m1","role":"user","content":[{"type":"input_text","text":"このフォルダで ls を実行して"}]}}
{"timestamp":"2026-11-26T00:00:02Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"UserMessage","id":"m1","content":[{"type":"Text","text":"このフォルダで ls を実行して"}]}}}
{"timestamp":"2026-11-26T00:00:03Z","type":"response_item","payload":{"type":"message","id":"m2","role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":"note.txt があります。","annotations":[],"logprobs":[]}]}}
{"timestamp":"2026-11-26T00:00:03Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"AgentMessage","id":"m2","content":[{"type":"Text","text":"note.txt があります。"}]}}}
{"timestamp":"2026-11-26T00:00:04Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"u1","last_agent_message":"note.txt があります。"}}
"##,
    );
    let roles: Vec<(String, String)> = s.turns.iter().map(|t| (t.role.clone(), t.text.clone())).collect();
    assert!(roles.iter().any(|(r, t)| r == "user" && t.contains("ls を実行")), "{roles:?}");
    assert!(roles.iter().any(|(r, t)| r == "assistant" && t.contains("note.txt")), "{roles:?}");
}

#[test]
fn codex_new_log_format_with_commentary_tool_and_final_answer() {
    let s = agent_from(
        "codex-new-format-full",
        r##"{"timestamp":"2026-11-26T00:00:00Z","type":"session_meta","payload":{"id":"t9","cwd":"/tmp/demo/repo"}}
{"timestamp":"2026-11-26T00:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"u1"}}
{"timestamp":"2026-11-26T00:00:01Z","type":"response_item","payload":{"type":"message","id":"m1","role":"user","content":[{"type":"input_text","text":"このフォルダで ls を実行して"}]}}
{"timestamp":"2026-11-26T00:00:02Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"UserMessage","id":"m1","content":[{"type":"Text","text":"このフォルダで ls を実行して"}]}}}
{"timestamp":"2026-11-26T00:00:03Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"AgentMessage","id":"m2","phase":"commentary","content":[{"type":"Text","text":"ls を実行します。"}]}}}
{"timestamp":"2026-11-26T00:00:03Z","type":"response_item","payload":{"type":"message","id":"m2","role":"assistant","status":"completed","phase":"commentary","content":[{"type":"output_text","text":"ls を実行します。"}]}}
{"timestamp":"2026-11-26T00:00:03Z","type":"response_item","payload":{"type":"custom_tool_call","id":"c1","status":"completed","call_id":"call_1","name":"exec","input":"text(await tools.exec_command({cmd:\"ls\",workdir:\"/tmp/demo/repo\"}))"}}
{"timestamp":"2026-11-26T00:00:04Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"CommandExecution","id":"exec-1","process_id":"1","command":["/bin/zsh","-lc","ls"],"cwd":"file:///tmp/demo/repo","parsed_cmd":[{"type":"list_files","cmd":"ls","path":null}],"source":"unified_exec_startup","status":"completed","aggregated_output":"note.txt\n","exit_code":0}}}
{"timestamp":"2026-11-26T00:00:04Z","type":"response_item","payload":{"type":"custom_tool_call_output","id":"o1","call_id":"call_1","output":[{"type":"input_text","text":"Script completed\nOutput:\n"}]}}
{"timestamp":"2026-11-26T00:00:05Z","type":"response_item","payload":{"type":"message","id":"m3","role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":"`note.txt`\n\n$a^2 + b^2 = c^2$\n\n$$\\int_0^1 x\\,dx = \\frac{1}{2}$$"}]}}
{"timestamp":"2026-11-26T00:00:05Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"AgentMessage","id":"m3","phase":"final_answer","content":[{"type":"Text","text":"`note.txt`\n\n$a^2 + b^2 = c^2$\n\n$$\\int_0^1 x\\,dx = \\frac{1}{2}$$"}]}}}
{"timestamp":"2026-11-26T00:00:06Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"u1","last_agent_message":"note.txt があります。"}}
"##,
    );
    let dump: Vec<(String, String)> = s.turns.iter().map(|t| (t.role.clone(), t.text.clone())).collect();
    assert!(s.turns.iter().any(|t| t.role == "assistant" && t.text.contains("note.txt")), "{dump:?}");
    assert!(s.turns.iter().any(|t| t.role == "assistant" && t.text.contains("ls を実行します")), "{dump:?}");
    let full = crate::session::from_agent(&s);
    let items: Vec<String> = full.turns.iter().flat_map(|t| t.items.iter().map(|i| format!("{i:?}"))).collect();
    assert!(items.iter().any(|i| i.contains("AssistantMessage") && i.contains("note.txt")), "{items:?}");
    assert!(items.iter().any(|i| i.contains("Command") && i.contains("ls") && i.contains("note.txt")), "{items:?}");
    assert!(!s.turns.iter().any(|t| t.text.trim() == "none"), "{dump:?}");
}

#[test]
fn codex_name_skips_skills_instructions() {
    let s = agent_from(
        "codex-name",
        r#"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/Users/x/sample-app"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"<skills_instructions> ## Skills A skill is a se-contained capability. </skills_instructions>"}}
{"timestamp":"2026-08-24T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"市況に銘柄を足せるようにする"}}
"#,
    );
    assert_eq!(s.name, "市況に銘柄を足せるようにする");
    assert!(!s.name.contains("skills"));
    assert!(!s.turns.iter().any(|t| t.text.contains("skills_instructions")));
}

#[test]
fn codex_name_skips_injected_agents_md() {
    let s = agent_from(
        "codex-agentsmd",
        r##"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"t2","cwd":"/Users/x/repo"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"# AGENTS.md instructions <INSTRUCTIONS> <!-- AUTO-GENERATED --> do stuff"}}
{"timestamp":"2026-08-24T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"Reply with {\"result\":\"ok\"}"}}
"##,
    );
    assert_eq!(s.name, "Reply with {\"result\":\"ok\"}");
    assert!(!s.name.contains("INSTRUCTIONS"));
    assert!(!s.turns.iter().any(|t| t.text.contains("AUTO-GENERATED")));
}

#[test]
fn codex_name_keeps_real_agents_md_mention() {
    let s = agent_from(
        "codex-real-agentsmd",
        r##"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"t3","cwd":"/Users/x/repo"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"# AGENTS.md を更新してテスト手順を追記"}}
"##,
    );
    assert_eq!(s.name, "# AGENTS.md を更新してテスト手順を追記");
}

#[test]
fn codex_sub_skips_permissions_name() {
    let s = agent_from(
        "codex-sub",
        r#"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"c1","cwd":"/Users/x/sample-app","parent_id":"t1"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"<permissions instructions> </permissions instructions>"}}
{"timestamp":"2026-08-24T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"既存PRのメタデータを読み取り専用で確認するだけ"}}
"#,
    );
    assert_eq!(s.name, "既存PRのメタデータを読み取り専用で確認するだけ");
    assert!(!s.name.contains("permissions"));
}

#[test]
fn codex_child_names_its_first_prompt_after_a_large_header() {
    let path = std::env::temp_dir().join(format!("hisyocode-codex-child-title-{}.jsonl", std::process::id()));
    let events = [
        serde_json::json!({"type":"session_meta", "payload":{
            "id":"child", "cwd":"/work/repo",
            "source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent","agent_role":"explorer"}}}
        }}),
        serde_json::json!({"type":"response_item", "payload":{
            "type":"message","role":"developer","content":[{"type":"input_text","text":"x".repeat(220_000)}]
        }}),
        serde_json::json!({"type":"event_msg", "payload":{"type":"user_message","message":"接続の入口とログを調べる"}}),
        serde_json::json!({"type":"ignored","payload":{"text":"x".repeat(220_000)}}),
    ];
    let lines = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    fs::write(&path, lines).unwrap();
    let now = now_ms();
    let child = parse_jsonl(&path, "codex", now, now, false).unwrap();
    assert_eq!(child.name, "接続の入口とログを調べる");
    assert_eq!(child.parent_id, "parent");
    assert_eq!(child.codex.agent_role.as_deref(), Some("explorer"));
    let _ = fs::remove_file(path);
}

#[test]
fn strip_keeps_user_query() {
    let t = strip_wrapper("<skills_instructions> ## Skills A skill is a se</skills_instructions>\n<user_query>時計に秒を出して</user_query>");
    assert_eq!(t, "時計に秒を出して");
}

#[test]
fn reasoning_from_event_msg() {
    let s = agent_from(
        "event",
        r#"{"timestamp":"2026-08-24T00:00:00Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"ドメインリロード待ちと判断"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"agent_message","message":"Unityはまだdomain reload待ち"}}
"#,
    );
    let a = s.turns.iter().find(|t| t.role == "assistant").unwrap();
    assert!(a.text.contains("Unity"));
    assert!(a.reasoning.contains("ドメインリロード"));
}

#[test]
fn reasoning_from_item_completed() {
    let s = agent_from(
        "item",
        r#"{"timestamp":"2026-08-24T00:00:00Z","type":"item.completed","item":{"type":"reasoning","summary":[{"type":"summary_text","text":"既存Libraryを使う"}]}}
{"timestamp":"2026-08-24T00:00:01Z","type":"item.completed","item":{"type":"agent_message","text":"初回反映に時間がかかっています","role":"assistant"}}
"#,
    );
    let a = s.turns.iter().find(|t| t.role == "assistant").unwrap();
    assert!(a.text.contains("初回反映"));
    assert!(a.reasoning.contains("既存Library"));
}

#[test]
fn claude_notes_between_tools_read_as_replies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, r#"{"timestamp":"2026-08-24T00:00:00Z","type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":""}]}}
{"timestamp":"2026-08-24T00:00:00Z","type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"テストを確認してから直します。\n\n"}]}}
{"timestamp":"2026-08-24T00:00:01Z","type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"取り消しました"}]}}
"#).unwrap();
    let s = parse_jsonl(&path, "claude", 1, 1, true).unwrap();
    let replies: Vec<_> = s.turns.iter().filter(|t| t.role == "assistant").map(|t| t.text.as_str()).collect();
    assert_eq!(replies, ["テストを確認してから直します。", "取り消しました"]);
    assert!(s.turns.iter().all(|t| t.reasoning.is_empty()));
    // 作業は続いているので、承認待ちにはしない。
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.lines().take(2).collect::<Vec<_>>().join("\n")).unwrap();
    assert_eq!(parse_jsonl(&path, "claude", 1, 1, true).unwrap().status, "running");
}

#[test]
fn fat_encrypted_reasoning_is_kept() {
    let blob = "A".repeat(130_000);
    let line = format!(
        r#"{{"timestamp":"2026-08-24T00:00:00Z","type":"response_item","payload":{{"type":"ReasoningItem","encrypted_content":"{blob}","summary":[{{"type":"summary_text","text":"ディスク消費を避ける"}}]}}}}
{{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{{"type":"agent_message","message":"方針は維持"}}}}
"#
    );
    let s = agent_from("fat", &line);
    let a = s.turns.iter().find(|t| t.role == "assistant").unwrap();
    assert!(a.reasoning.contains("ディスク消費"));
}

#[test]
fn parent_thread_from_session_meta() {
    let s = agent_from(
        "meta",
        r#"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"child-1","thread_id":"child-1","parent_thread_id":"main-9","cwd":"/proj","model":"codex-auto-review"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"agent_message","message":"レビューします"}}
"#,
    );
    assert_eq!(s.parent_id, "main-9");
    assert_eq!(s.session_id, "child-1");
    assert!(!s.agent_kind.is_empty());
}

fn stub(
    id: &str,
    sid: &str,
    cwd: &str,
    started: u64,
    model: &str,
    parent: &str,
) -> Agent {
    Agent {
        title_from_provider: false,
        id: id.into(),
        name: id.into(),
        slug: id.into(),
        status: "waiting".into(),
        runtime: "codex".into(),
        model: model.into(),
        provider: String::new(),
        task: String::new(),
        last_event: String::new(),
        started_at: started,
        last_beat_at: started + 1000,
        tokens_in: 0,
        tokens_out: 0,
        token_stats: TokenUse::default(),
        files: vec![],
        logs: vec![],
        heartbeat: vec![],
        waiting_notified: false,
        session_id: sid.into(),
        cwd: cwd.into(),
        path: format!("{cwd}/{id}.jsonl"),
        turns: vec![],
        goal: String::new(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: parent.into(),
        agent_kind: if model.contains("auto-review") { "サブ".into() } else { String::new() },
        touching: String::new(),
    host: String::new(),
    host_ip: String::new(),
    host_url: String::new(),
        continues: String::new(),
        chain: vec![],
        head_uuid: String::new(),
        tail_uuid: String::new(),
        first_text: String::new(),
        recorded_branch: None,
        codex: CodexTrace::default(),
        claude: ClaudeTrace::default(),
        grok: GrokTrace::default(),
        opencode: OpenCodeTrace::default(),
    }
}

#[test]
fn auto_reviews_pair_one_each() {
    let agents = link_parents(vec![
        stub("m1", "s1", "/proj", 1000, "gpt", ""),
        stub("m2", "s2", "/proj", 2000, "gpt", ""),
        stub("m3", "s3", "/proj", 3000, "gpt", ""),
        stub("m4", "s4", "/proj", 4000, "gpt", ""),
        stub("r1", "c1", "/proj", 5000, "codex-auto-review", ""),
        stub("r2", "c2", "/proj", 6000, "codex-auto-review", ""),
        stub("r3", "c3", "/proj", 7000, "codex-auto-review", ""),
        stub("r4", "c4", "/proj", 8000, "codex-auto-review", ""),
    ]);
    let kids: Vec<_> = agents
        .iter()
        .filter(|s| s.model.contains("auto-review"))
        .map(|s| s.parent_id.clone())
        .collect();
    let uniq: std::collections::HashSet<_> = kids.iter().cloned().collect();
    assert_eq!(kids.len(), 4);
    assert_eq!(uniq.len(), 4);
}

#[test]
fn fork_merges_into_root_agent() {
    let mut fork = stub("fork1", "s2", "/proj", 5000, "gpt", "");
    fork.continues = "s1".into();
    fork.status = "running".into();
    let agents = dedupe(vec![stub("m1", "s1", "/proj", 1000, "gpt", ""), fork]);
    assert_eq!(agents.len(), 1);
    let a = &agents[0];
    assert_eq!(a.id, "m1");
    assert_eq!(a.session_id, "s1");
    assert_eq!(a.status, "running");
    assert_eq!(a.chain.len(), 2);
    assert_eq!(a.chain[0], "/proj/m1.jsonl");
}

#[test]
fn leaf_uuid_links_fork() {
    let mut parent = stub("m1", "s1", "/proj", 1000, "gpt", "");
    parent.tail_uuid = "u-old".into();
    let mut fork = stub("fork1", "s2", "/proj", 5000, "gpt", "");
    fork.head_uuid = "u-old".into();
    let mut v = vec![parent, fork];
    link_continuations(&mut v);
    assert_eq!(v[1].continues, "s1");
    assert_eq!(dedupe(v).len(), 1);
}

fn write_jsonl(dir: &Path, name: &str, lines: &str) -> PathBuf {
    let p = dir.join(name);
    let mut f = fs::File::create(&p).unwrap();
    f.write_all(lines.as_bytes()).unwrap();
    f.flush().unwrap();
    p
}

// claude 形式の実フォーマットで fork を作り、パース→連鎖→畳み込み→詳細結合まで通す
#[test]
fn claude_fork_merges_end_to_end() {
    let dir = std::env::temp_dir().join(format!("hisyocode-fork-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let root = write_jsonl(
        &dir,
        "root.jsonl",
        concat!(
            r#"{"type":"user","sessionId":"root-s","uuid":"u1","timestamp":"2026-09-20T10:00:00Z","cwd":"/proj","message":{"role":"user","content":[{"type":"text","text":"original task text here"}]}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"root-s","uuid":"u2","parentUuid":"u1","timestamp":"2026-09-20T10:00:05Z","cwd":"/proj","message":{"role":"assistant","content":[{"type":"text","text":"working on it"}]}}"#,
            "\n"
        ),
    );
    // TUI 側の fork: 先頭に leafUuid=u2 の summary が来て、別 sessionId で続く
    let fork = write_jsonl(
        &dir,
        "fork.jsonl",
        concat!(
            r#"{"type":"summary","summary":"続きの作業","leafUuid":"u2"}"#,
            "\n",
            r#"{"type":"user","sessionId":"fork-s","uuid":"u3","parentUuid":"u2","timestamp":"2026-09-24T10:00:00Z","cwd":"/proj","message":{"role":"user","content":[{"type":"text","text":"followup text from send"}]}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"fork-s","uuid":"u4","parentUuid":"u3","timestamp":"2026-09-24T10:00:05Z","cwd":"/proj","message":{"role":"assistant","content":[{"type":"text","text":"continued answer"}]}}"#,
            "\n"
        ),
    );
    let t_root = parse_time(Some(&serde_json::json!("2026-09-20T10:00:30Z"))).unwrap();
    let t_fork = parse_time(Some(&serde_json::json!("2026-09-24T10:00:30Z"))).unwrap();
    let mut agents = vec![
        parse_jsonl(&root, "claude", t_root.into(), 1, false).unwrap(),
        parse_jsonl(&fork, "claude", t_fork.into(), 1, false).unwrap(),
    ];
    assert_eq!(agents[0].tail_uuid, "u2");
    assert_eq!(agents[1].head_uuid, "u2");
    assert_eq!(agents[1].session_id, "fork-s");
    link_continuations_inner(&mut agents, &[]);
    assert_eq!(agents[1].continues, "root-s");

    let merged = dedupe(agents);
    assert_eq!(merged.len(), 1);
    let m = &merged[0];
    assert_eq!(m.session_id, "root-s");
    assert_eq!(m.name, "original task text here");
    assert_eq!(m.chain.len(), 2);
    assert!(m.chain[0].ends_with("root.jsonl"));
    assert!(m.chain[1].ends_with("fork.jsonl"));

    // 詳細は両ファイルをフルパースして時系列で結合する
    let d = merge_detail(m).unwrap();
    let texts: Vec<&str> = d.turns.iter().map(|t| t.text.as_str()).collect();
    assert!(texts.contains(&"original task text here"));
    assert!(texts.contains(&"followup text from send"));
    assert!(texts.contains(&"continued answer"));
    let user_pos = texts.iter().position(|t| *t == "followup text from send").unwrap();
    let ans_pos = texts.iter().position(|t| *t == "continued answer").unwrap();
    assert!(user_pos < ans_pos);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn claude_subagents_with_parent_session_id_stay_separate() {
    let dir = std::env::temp_dir().join(format!("hisyocode-subagents-{}", std::process::id()));
    let project = dir.join("project");
    let subagents = project.join("parent-s").join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    let parent = write_jsonl(
        &project,
        "parent-s.jsonl",
        "{\"type\":\"user\",\"sessionId\":\"parent-s\",\"uuid\":\"p1\",\"timestamp\":\"2026-09-20T10:00:00Z\",\"cwd\":\"/proj\",\"message\":{\"role\":\"user\",\"content\":\"parent task\"}}\n",
    );
    let child_line = |id: &str, uuid: &str| format!(
        "{{\"parentUuid\":null,\"isSidechain\":true,\"agentId\":\"{id}\",\"type\":\"user\",\"sessionId\":\"parent-s\",\"uuid\":\"{uuid}\",\"timestamp\":\"2026-09-20T10:00:05Z\",\"cwd\":\"/proj\",\"message\":{{\"role\":\"user\",\"content\":\"child task {id}\"}}}}\n"
    );
    let child1 = write_jsonl(&subagents, "agent-one.jsonl", &child_line("one", "c1"));
    let child2 = write_jsonl(&subagents, "agent-two.jsonl", &child_line("two", "c2"));
    fs::write(child1.with_extension("meta.json"),
        r#"{"agentType":"explorer","description":"Inspect login status","finished":true,"model":"claude-haiku-5-5"}"#).unwrap();
    fs::write(child2.with_extension("meta.json"), r#"{"agentType":"explorer","finished":false}"#).unwrap();
    let now = parse_time(Some(&serde_json::json!("2026-09-20T10:01:00Z"))).unwrap();
    let agents = vec![parent, child1, child2]
        .into_iter()
        .map(|path| parse_jsonl(&path, "claude", now.into(), now.into(), false).unwrap())
        .collect();
    let agents = link_parents(dedupe(agents));
    assert_eq!(agents.len(), 3);
    let parent = agents.iter().find(|a| a.path.ends_with("parent-s.jsonl")).unwrap();
    assert_eq!(parent.chain.len(), 1);
    let children: Vec<_> = agents.iter().filter(|a| a.agent_kind == "サブ").collect();
    assert_eq!(children.len(), 2);
    assert!(children.iter().all(|a| a.parent_id == "parent-s"));
    assert!(children.iter().all(|a| a.chain.len() == 1));
    let sessions: Vec<_> = agents.iter().map(crate::session::from_agent).collect();
    let top: Vec<_> = sessions.iter()
        .filter(|s| crate::subagents::parent(&sessions, s).is_none()).collect();
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].title.as_deref(), Some("parent task"));
    let children = crate::subagents::children(&sessions, top[0]);
    assert_eq!(children.len(), 2);
    let finished = children.iter().find(|s| s.id.0 == "agent-one").unwrap();
    assert_eq!(finished.title.as_deref(), Some("Inspect login status"));
    assert_ne!(finished.turns.last().unwrap().status, crate::session::TurnStatus::Running);
    let active = children.iter().find(|s| s.id.0 == "agent-two").unwrap();
    assert_eq!(active.title.as_deref(), Some("child task two"));
    assert_eq!(active.turns.last().unwrap().status, crate::session::TurnStatus::Running);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn claude_tool_result_links_codex_rollout_within_parent_activity() {
    let dir = std::env::temp_dir().join(format!("hisyocode-cross-parent-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let parent = write_jsonl(&dir, "claude.jsonl", r#"{"type":"user","sessionId":"parent-s","timestamp":"2026-09-20T10:00:00.050Z","cwd":"/proj","message":{"role":"user","content":"Start a Codex run"}}
{"type":"assistant","sessionId":"parent-s","timestamp":"2026-09-20T10:00:00.100Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"codex exec"}}]}}
{"type":"user","sessionId":"parent-s","timestamp":"2026-09-20T10:00:00.850Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"text","text":"thread id: 019d9ae1-9afe-7d92-8d3d-9d372536083a; preexisting thread: 019d9ae1-9afe-7d92-8d3d-9d372536083b; future thread: 019d9ae1-9afe-7d92-8d3d-9d372536083d"}]}]}}
{"type":"assistant","sessionId":"parent-s","timestamp":"2026-09-20T10:00:00.900Z","message":{"role":"assistant","content":"019d9ae1-9afe-7d92-8d3d-9d372536083c"}}
"#);
    let touched = parse_time(Some(&serde_json::json!("2026-09-20T10:00:00.999Z"))).unwrap();
    let mut agents = vec![parse_jsonl(&parent, "claude", touched.into(), touched.into(), false).unwrap()];
    for (suffix, timestamp) in [("a", "200"), ("b", "001"), ("c", "200"), ("d", "950"), ("aa", "200")] {
        let native = format!("019d9ae1-9afe-7d92-8d3d-9d372536083{suffix}");
        let line = serde_json::json!({
            "timestamp": format!("2026-09-20T10:00:00.{timestamp}Z"),
            "type": "session_meta",
            "payload": {"id": native, "cwd": "/proj", "model": "gpt"}
        });
        let path = write_jsonl(&dir, &format!("rollout-{native}.jsonl"), &line.to_string());
        // Real file mtimes are at or after the first event.
        let at = parse_time(line.get("timestamp")).unwrap();
        agents.push(parse_jsonl(&path, "codex", at.into(), at.into(), false).unwrap());
    }
    let agents = link_parents(agents);
    assert_eq!(agents[1].parent_id, "parent-s");
    assert!(agents[2..].iter().all(|a| a.parent_id.is_empty()));
    let _ = fs::remove_dir_all(&dir);
}

// hisyocode が送った記録だけを手がかりに、uuid が無くても cwd+本文+時刻で繋ぐ
#[test]
fn send_journal_links_continuation() {
    let dir = std::env::temp_dir().join(format!("hisyocode-fork-j-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let root = write_jsonl(
        &dir,
        "root.jsonl",
        concat!(
            r#"{"type":"user","sessionId":"root-s","uuid":"u1","timestamp":"2026-09-24T09:00:00Z","cwd":"/proj","message":{"role":"user","content":[{"type":"text","text":"some earlier task"}]}}"#,
            "\n"
        ),
    );
    let fork = write_jsonl(
        &dir,
        "fork.jsonl",
        concat!(
            r#"{"type":"user","sessionId":"fork-s","uuid":"u9","timestamp":"2026-09-24T10:00:10Z","cwd":"/proj","message":{"role":"user","content":[{"type":"text","text":"please continue the work"}]}}"#,
            "\n"
        ),
    );
    let marks = vec![crate::send::SentMark {
        runtime: "claude".into(),
        session_id: "root-s".into(),
        cwd: "/proj".into(),
        text: "please continue the work".into(),
        at: parse_time(Some(&serde_json::json!("2026-09-24T10:00:00Z"))).unwrap(),
    }];
    let t_root = parse_time(Some(&serde_json::json!("2026-09-24T09:00:30Z"))).unwrap();
    let t_fork = parse_time(Some(&serde_json::json!("2026-09-24T10:00:30Z"))).unwrap();
    let mut agents = vec![
        parse_jsonl(&root, "claude", t_root.into(), 1, false).unwrap(),
        parse_jsonl(&fork, "claude", t_fork.into(), 1, false).unwrap(),
    ];
    link_continuations_inner(&mut agents, &marks);
    assert_eq!(agents[1].continues, "root-s");
    assert_eq!(dedupe(agents).len(), 1);

    // 本文が違う・cwd が違う・元セッション自身、は繋がない
    let other = write_jsonl(
        &dir,
        "other.jsonl",
        concat!(
            r#"{"type":"user","sessionId":"other-s","uuid":"u8","timestamp":"2026-09-24T10:00:10Z","cwd":"/elsewhere","message":{"role":"user","content":[{"type":"text","text":"please continue the work"}]}}"#,
            "\n"
        ),
    );
    let mut v = vec![
        parse_jsonl(&root, "claude", t_root.into(), 1, false).unwrap(),
        parse_jsonl(&other, "claude", t_fork.into(), 1, false).unwrap(),
    ];
    link_continuations_inner(&mut v, &marks);
    assert!(v[1].continues.is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn watcher_subset_waits_for_the_shared_scan_cache() {
    let dir = std::env::temp_dir().join(format!("hisyocode-scan-contention-{}", std::process::id()));
    let roots = ["first", "second"].map(|name| ScanRoot {
        path: dir.join(name),
        runtime: "claude".into(),
        kind: "jsonl".into(),
    });
    let write = |root: &ScanRoot, id: &str| {
        fs::create_dir_all(&root.path).unwrap();
        let log = serde_json::json!({
            "type": "user", "sessionId": id,
            "message": {"role": "user", "content": format!("prompt {id}")},
        });
        write_jsonl(&root.path, &format!("{id}.jsonl"), &log.to_string())
    };
    let first = write(&roots[0], "first");
    write(&roots[1], "second");
    let all_paths = roots.iter().map(|root| root.path.clone()).collect();
    let claude = ClaudeStatuses::new(Instant::now());
    let mut snapshot = ScanSnapshot::default();
    assert_eq!(snapshot.external_sessions(&roots, &all_paths, &claude).len(), 2);
    fs::remove_file(first).unwrap();
    write(&roots[0], "replacement");

    std::thread::scope(|scope| {
        let cache_in_use = SCANNING.lock().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (scan_tx, scan_rx) = std::sync::mpsc::channel();
        let selected = HashSet::from([roots[0].path.clone()]);
        let roots = &roots;
        scope.spawn(move || {
            ready_tx.send(()).unwrap();
            let agents = snapshot.external_sessions(roots, &selected, &claude);
            scan_tx.send(agents).unwrap();
        });
        ready_rx.recv().unwrap();
        let early = scan_rx.recv_timeout(Duration::from_millis(100));
        drop(cache_in_use);
        assert!(matches!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
        let ids: HashSet<_> = scan_rx.recv_timeout(Duration::from_secs(5)).unwrap()
            .into_iter().map(|agent| agent.session_id).collect();
        assert_eq!(ids, HashSet::from(["replacement".to_owned(), "second".to_owned()]));
    });
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn claude_session_records_override_status_only_for_live_processes() {
    let home = std::env::temp_dir().join("claude-record-status");
    let projects = home.join(".claude/projects");
    let sessions = home.join(".claude/sessions");
    let proc_root = home.join("proc");
    fs::create_dir_all(&projects).unwrap();
    fs::create_dir_all(&sessions).unwrap();

    let now = now_ms();
    let old = now - WAITING_MS - 1;
    for (pid, id, record_status, proc_start, modified, expected) in [
        (101, "busy", "busy", "4321", old, "running"),
        (102, "idle", "idle", "4321", now, "idle"),
        (103, "reused-pid", "busy", "1234", old, "idle"),
        (104, "dead-pid", "busy", "4321", old, "idle"),
        (105, "shell", "shell", "4321", now, "running"),
    ] {
        let record = serde_json::json!({
            "pid": pid, "sessionId": id, "procStart": proc_start, "status": record_status,
        });
        fs::write(sessions.join(format!("{pid}.json")), record.to_string()).unwrap();
        if id != "dead-pid" {
            let proc = proc_root.join(pid.to_string());
            fs::create_dir_all(&proc).unwrap();
            let stat = format!("{pid} (claude) code) S {} 4321 0\n", "0 ".repeat(18));
            fs::write(proc.join("stat"), stat).unwrap();
        }
        let log = serde_json::json!({
            "type": "user", "sessionId": id, "cwd": "/proj",
            "message": {"role": "user", "content": "a prompt"},
        });
        let path = write_jsonl(&projects, &format!("{id}.jsonl"), &log.to_string());
        let mut agent = parse_jsonl(&path, "claude", modified, now, false).unwrap();
        let mut records = ClaudeSessions { proc_root: Some(proc_root.clone()), ..ClaudeSessions::default() };
        records.reload(&sessions, true);
        let statuses = records.effective_statuses();
        if let Some(status) = statuses.get(&agent.session_id) {
            apply_claude_status(&mut agent, *status);
        }
        assert_eq!(agent.status, expected, "{id}");
        if id == "idle" {
            agent.permit.kind = "input".into();
            apply_claude_status(&mut agent, ClaudeStatus::Idle);
            assert_eq!(agent.status, "waiting");
        }
    }
}

#[test]
fn collect_fixture_home_warns_and_retains_old_agents() {
    // Collection uses only files created inside the process temporary HOME.
    // keep=0 is the isolated test configuration default: old idle sessions remain visible.
    assert_eq!(keep_ms(), 0);
    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path();
    let projects = home.join(".claude/projects/fixture-project");
    fs::create_dir_all(&projects).unwrap();
    let old_at = now_ms().saturating_sub(48 * 60 * 60 * 1000) as u64;
    let log = serde_json::json!({
        "type": "user",
        "sessionId": "fixture-old-session",
        "uuid": "fixture-old-event",
        "timestamp": old_at,
        "cwd": "/fixture/project",
        "message": {"role": "user", "content": "fixture prompt"}
    });
    let old_path = projects.join("fixture-old-session.jsonl");
    fs::write(&old_path, format!("{log}\n")).unwrap();
    fs::File::options()
        .write(true)
        .open(&old_path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(old_at))
        .unwrap();
    let newer_log = serde_json::json!({
        "type": "user",
        "sessionId": "fixture-newer-session",
        "uuid": "fixture-newer-event",
        "timestamp": old_at + 5_000,
        "cwd": "/fixture/project",
        "message": {"role": "user", "content": "newer fixture prompt"}
    });
    let newer_path = projects.join("fixture-newer-session.jsonl");
    fs::write(&newer_path, format!("{newer_log}\n")).unwrap();
    fs::File::options()
        .write(true)
        .open(&newer_path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(old_at + 5_000))
        .unwrap();

    // An unreadable DB must not hide the sessions of other providers.
    let devin_dir = home.join(".local/share/devin/cli");
    fs::create_dir_all(&devin_dir).unwrap();
    let db = devin_dir.join("sessions.db");
    fs::write(&db, b"fixture database").unwrap();

    let roots = [
        ScanRoot {
            path: home.join(".claude/projects"),
            runtime: "claude".into(),
            kind: "jsonl".into(),
        },
        ScanRoot {
            path: devin_dir,
            runtime: "devin".into(),
            kind: "devin-db".into(),
        },
    ];
    let changed = roots.iter().map(|root| root.path.clone()).collect();
    let _scan = SCANNING.lock().unwrap_or_else(|error| error.into_inner());
    let agents = ScanSnapshot::default().collect_locked(
        &roots,
        &changed,
        FIRST_PARSE,
        &ClaudeStatuses::new(Instant::now()),
        false,
    );
    assert_eq!(agents.len(), 2, "both isolated session fixtures should be collected");
    let old = agents
        .iter()
        .find(|agent| agent.session_id == "fixture-old-session")
        .unwrap();
    let newer = agents
        .iter()
        .find(|agent| agent.session_id == "fixture-newer-session")
        .unwrap();
    assert!(now_ms().saturating_sub(old.last_beat_at as u128) > 86_400_000);
    assert!(newer.last_beat_at > old.last_beat_at);
    assert!(agents.windows(2).any(|w| w[0].last_beat_at > w[1].last_beat_at));
    for w in agents.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        assert!(
            status_rank(&a.status) < status_rank(&b.status)
                || (status_rank(&a.status) == status_rank(&b.status)
                    && a.last_beat_at >= b.last_beat_at),
            "sort broken: {} {} -> {} {}",
            a.status,
            a.last_beat_at,
            b.status,
            b.last_beat_at
        );
    }
    for agent in &agents {
        assert!(!agent.id.is_empty());
        assert!(agent.chain.len() <= 8, "runaway chain on {}", agent.id);
    }
}

#[test]
fn unrelated_agents_stay_separate() {
    let a = stub("m1", "s1", "/proj", 1000, "gpt", "");
    let b = stub("m2", "s2", "/proj", 2000, "gpt", "");
    assert_eq!(dedupe(vec![a, b]).len(), 2);
}

#[test]
fn explicit_parent_thread_wins() {
    let agents = link_parents(vec![
        stub("m1", "s1", "/proj", 1000, "gpt", ""),
        stub("m2", "s2", "/proj", 2000, "gpt", ""),
        stub("r1", "c1", "/proj", 5000, "codex-auto-review", "s1"),
    ]);
    let r = agents.iter().find(|s| s.id == "r1").unwrap();
    assert_eq!(r.parent_id, "s1");
}

#[test]
fn main_codex_in_same_cwd_is_not_sub() {
    let agents = link_parents(vec![
        stub("sample-app", "s1", "/Users/x/sample-app", 1000, "gpt-5.4", ""),
        stub("sample-run", "s2", "/Users/x/sample-app", 2000, "gpt-5.6-sol", "s1"),
    ]);
    let run = agents.iter().find(|s| s.id == "sample-run").unwrap();
    assert!(run.parent_id.is_empty(), "{}", run.parent_id);
    assert!(run.agent_kind.is_empty(), "{}", run.agent_kind);
    let main = agents.iter().find(|s| s.id == "sample-app").unwrap();
    assert!(main.parent_id.is_empty());
}

#[test]
fn codex_native_spawn_keeps_the_logged_parent() {
    let child = list_agent_from(
        "thread-spawn",
        r#"{"timestamp":"2026-09-20T10:00:01Z","type":"session_meta","payload":{"id":"child-c","cwd":"/other","model":"gpt-5.6-sol","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent-c","depth":1,"agent_role":"explorer"}}}}}
"#,
    );
    let parent = stub("main", "parent-c", "/proj", 1, "gpt", "");
    let agents = link_parents(vec![parent, child]);
    assert_eq!(agents[1].agent_kind, "サブ");
    assert_eq!(agents[1].parent_id, "parent-c");
}

#[test]
fn item_parent_id_is_not_session_parent() {
    let s = agent_from(
        "item-parent",
        r#"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"main-1","cwd":"/Users/x/sample-app","model":"gpt-5.6-sol"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"response_item","payload":{"type":"Message","parent_id":"item-99","text":"hello"}}
{"timestamp":"2026-08-24T00:00:02Z","type":"event_msg","payload":{"type":"agent_message","message":"作業する"}}
"#,
    );
    assert!(s.parent_id.is_empty(), "{}", s.parent_id);
    assert!(s.agent_kind.is_empty(), "{}", s.agent_kind);
    assert_eq!(s.session_id, "main-1");
}

#[test]
fn team_name_is_not_sub() {
    let s = agent_from(
        "team",
        r#"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/proj","model":"gpt-5.6-sol"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"agent_message","message":"hi","teamName":"sample"}}
"#,
    );
    assert!(s.agent_kind.is_empty(), "{}", s.agent_kind);
    assert!(s.parent_id.is_empty());
}

fn list_agent_from(name: &str, lines: &str) -> Agent {
    let p = std::env::temp_dir().join(format!(
        "hisyocode-list-{name}-{}-{}.jsonl",
        std::process::id(),
        now_ms()
    ));
    let mut f = fs::File::create(&p).unwrap();
    f.write_all(lines.as_bytes()).unwrap();
    f.flush().unwrap();
    let s = parse_jsonl(&p, "codex", 1, 1, false).expect("agent");
    let _ = fs::remove_file(&p);
    s
}

#[test]
fn list_scan_reads_model_after_fat_meta() {
    let pad = "x".repeat(20_000);
    let lines = format!(
        "{{\"timestamp\":\"2026-08-24T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"t1\",\"cwd\":\"/proj\",\"instructions\":\"{pad}\"}}}}\n{{\"timestamp\":\"2026-08-24T00:00:01Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"session_configured\",\"model\":\"gpt-5.6-sol\"}}}}\n{{\"timestamp\":\"2026-08-24T00:00:02Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"hi\"}}}}\n"
    );
    let s = list_agent_from("fat-meta", &lines);
    assert_eq!(s.model, "gpt-5.6-sol");
}

#[test]
fn list_scan_sniffs_model_in_truncated_meta() {
    let pad = "x".repeat(600_000);
    let lines = format!(
        "{{\"timestamp\":\"2026-08-24T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"t1\",\"model\":\"o3\",\"instructions\":\"{pad}\"}}}}\n{{\"timestamp\":\"2026-08-24T00:00:02Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"hi\"}}}}\n"
    );
    let s = list_agent_from("sniff", &lines);
    assert_eq!(s.model, "o3");
}

#[test]
fn list_scan_reads_turn_context_model() {
    let s = list_agent_from(
        "turn",
        "{\"timestamp\":\"2026-08-24T00:00:00Z\",\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/proj\",\"model\":\"gpt-5.2\"}}\n{\"timestamp\":\"2026-08-24T00:00:01Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"agent_message\",\"message\":\"ok\"}}\n",
    );
    assert_eq!(s.model, "gpt-5.2");
}

#[test]
fn toml_model_skips_provider() {
    assert_eq!(
        parse_toml_model("model_provider = \"openai\"\nmodel = \"gpt-5.2\"\n"),
        "gpt-5.2"
    );
    assert_eq!(parse_toml_model("model_reasoning_effort = \"high\"\n"), "");
}

#[test]
fn name_is_first_user_not_last_nudge() {
    let lines = r#"{"timestamp":"2026-08-24T13:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/Users/x/hisyocode"}}
{"timestamp":"2026-08-24T13:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Slack を OAuth でつなぐ"}}
{"timestamp":"2026-08-24T13:02:00Z","type":"event_msg","payload":{"type":"agent_message","message":"やります"}}
{"timestamp":"2026-08-24T13:10:00Z","type":"event_msg","payload":{"type":"user_message","message":"早くやれや時間の無駄"}}
"#;
    let s = agent_from("name-first", lines);
    assert_eq!(s.name, "Slack を OAuth でつなぐ");
    assert!(s.task.contains("早くやれ") || s.last_event.contains("早くやれ"));
}

#[test]
fn list_name_ignores_tail_nudge() {
    let mut lines = String::from(
        "{\"timestamp\":\"2026-08-24T13:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"t1\",\"cwd\":\"/Users/x/hisyocode\"}}\n{\"timestamp\":\"2026-08-24T13:00:01Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"市況に銘柄を足せるようにする\"}}\n",
    );
    for i in 0..80 {
        lines.push_str(&format!(
            "{{\"timestamp\":\"2026-08-24T13:01:{i:02}Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"作業{i}\"}}}}\n"
        ));
    }
    lines.push_str("{\"timestamp\":\"2026-08-24T13:10:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"早くやれや時間の無駄\"}}\n");
    let s = list_agent_from("name-tail", &lines);
    assert_eq!(s.name, "市況に銘柄を足せるようにする");
    assert!(!s.name.contains("早く"));
}

#[test]
fn codex_goal_scan_ignores_ordinary_user_text() {
    let lines = r#"{"timestamp":"2026-08-24T13:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/proj"}}
{"timestamp":"2026-08-24T13:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"goal is to finish"}}
"#;
    let agent = agent_from("goal-ordinary-text", lines);
    assert!(crate::session::from_agent(&agent).goal.is_none());
}

#[test]
fn claude_goal_scan_treats_pause_as_clear() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_jsonl(dir.path(), "claude.jsonl", r#"{"type":"user","sessionId":"t1","timestamp":"2026-08-24T13:00:00Z","cwd":"/proj","message":{"role":"user","content":"/goal ship the recap"}}
"#);
    let scan_goal = || parse_jsonl(&path, "claude", 1, 1, true).unwrap().goal;
    assert_eq!(scan_goal(), "ship the recap");
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", r#"{"type":"user","sessionId":"t1","timestamp":"2026-08-24T13:00:01Z","cwd":"/proj","message":{"role":"user","content":"/goal pause"}}"#).unwrap();
    assert!(scan_goal().is_empty());
}

#[test]
fn codex_goal_scan_keeps_progress_and_applies_commands_and_clear() {
    use crate::session::{from_agent, GoalStatus, ThreadGoal};
    let lines = r#"{"timestamp":"2026-08-24T13:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/proj"}}
{"timestamp":"2026-08-24T13:00:02Z","type":"event_msg","payload":{"type":"thread_goal_updated","goal":{"objective":"ship the recap","status":"active","tokensUsed":250,"tokenBudget":1000,"timeUsedSeconds":20}}}
"#;
    let ordinary = r#"{"timestamp":"2026-08-24T13:00:03Z","type":"event_msg","payload":{"type":"user_message","message":"goal is to finish"}}
"#;
    let repeated = r#"{"timestamp":"2026-08-24T13:00:04Z","type":"event_msg","payload":{"type":"user_message","message":"/goal ship the recap"}}
"#;
    let active = ThreadGoal {
        objective: "ship the recap".into(), status: GoalStatus::Active,
        tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20,
    };
    let s = agent_from("goal-progress-with-chat", &format!("{lines}{ordinary}"));
    assert_eq!(from_agent(&s).goal.as_ref(), Some(&active));
    let s = agent_from("goal-progress-with-repeat", &format!("{lines}{ordinary}{repeated}"));
    assert_eq!(from_agent(&s).goal.as_ref(), Some(&active));
    let commands = r#"{"timestamp":"2026-08-24T13:00:05Z","type":"event_msg","payload":{"type":"user_message","message":"/goal pause"}}
"#;
    let s = agent_from("goal-progress", &format!("{lines}{ordinary}{repeated}{commands}"));
    assert_eq!(s.goal, "停止 · ship the recap");
    assert_eq!(from_agent(&s).goal, Some(ThreadGoal {
        objective: "ship the recap".into(), status: GoalStatus::Paused,
        tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20,
    }));
    let cleared = r#"{"timestamp":"2026-08-24T13:00:06Z","type":"event_msg","payload":{"type":"thread_goal_cleared"}}
"#;
    let s = agent_from("goal-cleared", &format!("{lines}{commands}{cleared}"));
    assert!(s.goal.is_empty());
    assert!(from_agent(&s).goal.is_none());
}

#[test]
fn name_uses_goal_over_nudge() {
    let lines = r#"{"timestamp":"2026-08-24T13:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/proj"}}
{"timestamp":"2026-08-24T13:00:02Z","type":"event_msg","payload":{"type":"thread_goal_updated","goal":{"objective":"ウィジェットを直す","status":"active"}}}
{"timestamp":"2026-08-24T13:10:00Z","type":"event_msg","payload":{"type":"user_message","message":"早くやれや時間の無駄"}}
"#;
    let s = agent_from("name-goal", lines);
    assert_eq!(s.name, "ウィジェットを直す");
}

#[test]
fn devin_titles_strip_hisyocode_wrappers_in_listing() {
    let now = now_ms();
    let cut = "<hisyocode_project> hisyocode のプロジェクトの指示です。このスレッドのこれから先のすべての依頼に適用してください。 後の依頼に <...";
    let closed = "<hisyocode_project>指示</hisyocode_project>題名";
    let agents = devin_build_agents(
        [cut, closed]
            .into_iter()
            .enumerate()
            .map(|(i, title)| DevinRow {
                id: format!("fixture-{i}"),
                cwd: format!("/proj/fixture-{i}"),
                model: String::new(),
                created: now as u64,
                beat: now as u64,
                title: title.into(),
                hidden: false,
                tokens: Some((0, 0, 0)),
                last_msg: None,
            })
            .collect(),
        now as u128,
        &HashSet::new(),
        &HashMap::new(),
        Path::new("fixture.db"),
        |_| ((0, 0, 0), String::new()),
    )
    .unwrap();
    assert_eq!(agents[0].name, "fixture-0");
    assert_eq!(agents[1].name, "題名");
    assert!(agents.iter().all(|agent| !agent.name.contains("hisyocode_")));
}

#[test]
fn nudge_is_detected() {
    assert!(looks_like_nudge("早くやれや時間の無駄"));
    assert!(looks_like_nudge("まだ？"));
    assert!(!looks_like_nudge("Slack を OAuth でつなぐ"));
}

#[test]
fn walk_keeps_newest_not_first_traversed() -> std::io::Result<()> {
    // 400上限は「新しい順」。アルファベット順で早い古いファイルに
    // 新しいファイルが押し出されないことを確認
    let dir = std::env::temp_dir().join(format!("hisyocode-walk-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let now = now_ms() as u64;
    for i in 0..420 {
        // 古いものを名前順で先頭に、新しいものを末尾に置く
        let (name, age) = if i < 20 {
            (format!("zz-{i:04}"), 0u64) // 新しい(名前は末尾)
        } else {
            (format!("aa-{i:04}"), 3_600_000u64) // 古い(名前は先頭)
        };
        let p = dir.join(format!("{name}.jsonl"));
        fs::write(&p, "{\"type\":\"user\"}\n").unwrap();
        // touch -d は GNU 専用。BSD touch は拒否するので mtime が全部同じになる。
        let mtime = UNIX_EPOCH + std::time::Duration::from_secs((now - age) / 1000);
        std::fs::File::options()
            .write(true)
            .open(&p)?
            .set_modified(mtime)?;
    }
    let cands = walk_files(&dir, FileKind::Jsonl, now_ms(), false);
    let zz = cands.iter().filter(|c| c.path.to_string_lossy().contains("zz-")).count();
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(zz, 20, "新しいファイルが400上限の外に落ちた");
    assert_eq!(cands.len(), 400);
    Ok(())
}

#[test]
fn walk_drops_stale_and_keeps_newest_inside_the_window() -> std::io::Result<()> {
    // 実ホームは使わない。walk の窓の外は候補に入らず、窓の中では新しい 400 件が残る。
    let dir = std::env::temp_dir().join(format!(
        "hisyocode-walk-window-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(dir.join("sessions/2026/01")).unwrap();
    let now = now_ms();
    let window = walk_ms();
    let set_mtime = |path: &Path, age_ms: u128| -> std::io::Result<()> {
        let secs = now.saturating_sub(age_ms) / 1000;
        std::fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(secs as u64))?;
        Ok(())
    };
    let newest = dir.join("sessions/2026/01/newest.jsonl");
    fs::write(&newest, "{\"type\":\"user\"}\n").unwrap();
    set_mtime(&newest, 1_000)?;
    for i in 0..420 {
        let path = dir.join(format!("sessions/2026/01/old-{i:04}.jsonl"));
        fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
        set_mtime(&path, 60_000 + u128::from(i as u32) * 1_000)?;
    }
    let stale = dir.join("sessions/2026/01/stale.jsonl");
    fs::write(&stale, "{\"type\":\"user\"}\n").unwrap();
    set_mtime(&stale, window.saturating_add(60_000))?;
    // auth.json は jsonl ではないので走査対象外（中身は読まない）
    fs::write(dir.join("auth.json"), b"do-not-read").unwrap();

    let cands = walk_files(&dir, FileKind::Jsonl, now, false);
    assert!(
        cands.iter().any(|c| c.path == newest),
        "窓の中の最新ファイルが400上限の外に落ちた"
    );
    assert!(
        cands.iter().all(|c| c.path != stale),
        "walk の窓より古いファイルが候補に残った"
    );
    assert_eq!(cands.len(), 400);
    assert!(cands.iter().all(|c| c.path.extension().and_then(|e| e.to_str()) == Some("jsonl")));
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn idle_cap_does_not_hide_other_runtimes() {
    // 1ランタイムの idle が上限を超えても、他ランタイムの idle は残る
    let now = now_ms() as u64;
    let mk = |rt: &str, i: usize| Agent {
        id: format!("{rt}:{i}"),
        runtime: rt.into(),
        status: "idle".into(),
        last_beat_at: now.saturating_sub(i as u64 * 60_000),
        ..Default::default()
    };
    let mut agents = Vec::new();
    for i in 0..50 {
        agents.push(mk("devin", i));
    }
    for i in 0..2 {
        agents.push(mk("claude", i));
    }
    let out = prune_idle(agents, now_ms());
    let devin = out.iter().filter(|a| a.runtime == "devin").count();
    let claude = out.iter().filter(|a| a.runtime == "claude").count();
    assert_eq!(claude, 2, "claude の idle が消えた");
    assert!(devin >= 8 && devin <= 40);
}

#[test]
fn urlencoding_decode_never_panics_on_multibyte() {
    // % の直後がマルチバイトだと byte slice が境界を切って panic していた
    let _ = urlencoding_decode("%あ");
    let _ = urlencoding_decode("%");
    let _ = urlencoding_decode("%2");
    let _ = urlencoding_decode("a%zz");
    // UTF-8 の % エンコードは文字化けせず戻る
    assert_eq!(urlencoding_decode("%E3%81%82"), "あ");
    assert_eq!(urlencoding_decode("a%20b"), "a b");
    // user_query の閉じタグが先に来る壊れた入力でも落ちない
    let _ = strip_wrapper("</user_query>先に来る<user_query>中身");
}

#[test]
fn provider_switch_scan_strips_handoff_after_other_wrappers() {
    let wrapped = crate::providers::provider_switch::wrap_handoff_prompt("渡した履歴", "ユーザーの続き");
    let planned = crate::session::plan_doc::wrap_planning_prompt(&wrapped);
    assert_eq!(strip_wrapper(&planned), "ユーザーの続き");
}

#[test]
fn strip_wrapper_removes_plan_instructions_from_user_text() {
    let user = "時計に秒を出して\nこの形式でお願いします";
    assert_eq!(strip_wrapper(&crate::session::plan_doc::wrap_planning_prompt(user)), user);
    assert!(strip_wrapper(&crate::session::plan_doc::wrap_planning_prompt("")).is_empty());
}

#[test]
fn datetime_ms_applies_timezone_offset_and_human_text_keeps_non_json_braces() {
    assert_eq!(
        datetime_ms("2026-01-02T09:00:00+09:00"),
        datetime_ms("2026-01-02T00:00:00Z")
    );
    assert_eq!(
        datetime_ms("2026-01-02T00:00:00-05:00"),
        datetime_ms("2026-01-02T05:00:00Z")
    );
    assert_eq!(human_text("{not json} hello"), "{not json} hello");
}
