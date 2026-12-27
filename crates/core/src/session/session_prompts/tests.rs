use super::*;
use std::io::Cursor;

fn read_transcript(reader: impl BufRead, provider: Provider) -> io::Result<RecordedPrompts> {
    TranscriptRows::default().read(reader, provider)
}

fn tally(provider: Provider, records: &[Value]) -> ContextTally {
    let jsonl = records.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    read_transcript(Cursor::new(jsonl), provider).unwrap().context
}

fn category_tokens(data: &ContextBreakdown) -> Vec<(&str, u64)> {
    data.categories.iter().map(|category| (category.id.as_str(), category.tokens)).collect()
}

#[test]
fn claude_context_report_reads_tables_colors_and_token_units() {
    let data = reported_context(concat!(
        "<local-command-stdout>\x1b[1m## Context Usage\x1b[0m\n",
        "Opus · 45.2k/1.2M tokens\n",
        "| Category | Tokens | Percentage |\n| --- | --- | --- |\n",
        "| \x1b[36mSystem prompt\x1b[0m | 3.1k | 0.3% |\n",
        "| Memory Files (project) | 12,345 | 1.0% |\n",
        "| Free space | 1m | 83.3% |\n",
        "| Messages | 20k | 1.7% |\n",
        "| Other Data | 500 | 0.1% |\n",
        "</local-command-stdout>",
    )).unwrap();
    assert_eq!(data.source, ContextBreakdownSource::Reported);
    assert_eq!((data.total_tokens, data.window_tokens), (Some(45_200), Some(1_200_000)));
    assert_eq!(category_tokens(&data), [
        ("system_prompt", 3_100), ("memory", 12_345), ("messages", 20_000), ("other_data", 500),
    ]);
    assert_eq!(data.categories.iter().map(|row| row.label.as_str()).collect::<Vec<_>>(),
        ["システム指示", "メモリ", "会話", "Other Data"]);
    let inferred = reported_context("<local-command-stdout>\nSystem tools 2k 2%\nFree space: 98k tokens (98%)\n</local-command-stdout>").unwrap();
    assert_eq!(inferred.window_tokens, Some(100_000));
    assert_eq!(category_tokens(&inferred), [("system_tools", 2_000)]);
    for (header, total) in [("45k / 200k tokens", 45_000), ("12,345 / 200,000 tokens", 12_345)] {
        let data = reported_context(&format!("local-command-stdout\n{header}\nMessages: 1k tokens")).unwrap();
        assert_eq!((data.total_tokens, data.window_tokens), (Some(total), Some(200_000)));
    }
}

#[test]
fn claude_local_context_report_stops_at_the_end_of_the_category_table() {
    use serde_json::json;
    let header = concat!(
        "**Model:** Opus 5.5\nModel: Opus 5.5\nTokens: 123\n",
        "**Tokens:** 45k / 200k (22.5%)\n",
        "| Category | Tokens | Percentage |\n| --- | --- | --- |\n",
        "| MCP tools | 5k | 2.5% |\n",
        "| System tools | 8k | 4% |\n",
        "| MCP server instructions | 1k | 0.5% |\n",
        "| Compact buffer | 15k | 7.5% |\n",
        "| Messages | 16k | 8% |\n",
        "| MCP tools (deferred) | 60k | 30% |\n",
        "| System tools (deferred) | 12k | 6% |\n",
    );
    let server_table = "| Server | Tools | Tokens |\n| sample-server | 23 | 60k |\n";
    for content in [
        format!("<local-command-stdout>## Context Usage\n{header}### Other MCP tools, by server\n{server_table}</local-command-stdout>"),
        format!("{header}{server_table}"),
    ] {
        let data = tally(Provider::Claude, &[json!({
            "type":"system", "subtype":"local_command", "content": content,
        })]).breakdown(&[]).unwrap();
        assert_eq!(data.source, ContextBreakdownSource::Reported);
        assert_eq!((data.total_tokens, data.window_tokens), (Some(45_000), Some(200_000)));
        assert_eq!(category_tokens(&data), [
            ("mcp_tools", 5_000), ("system_tools", 8_000), ("mcp_instructions", 1_000),
            ("autocompact_buffer", 15_000), ("messages", 16_000),
        ]);
        assert_eq!(&data.categories[2].label, "MCP サーバー指示");
        assert_eq!(&data.categories[3].label, "自動圧縮の余白");
    }
    let text_report = reported_context(concat!(
        "<local-command-stdout>## Context Usage\n",
        "**Model:** Opus 5.5\nModel: Opus 5.5\n**Tokens:** 123\nTokens: 123\n",
        "MCP tools (deferred): 60k tokens\nAutocompact buffer: 15k tokens\n",
        "</local-command-stdout>",
    )).unwrap();
    assert_eq!(category_tokens(&text_report), [("autocompact_buffer", 15_000)]);
}

#[test]
fn claude_structured_context_takes_precedence_over_report_text() {
    use serde_json::json;
    let usage = json!({
        "total_tokens": 45000, "raw_max_tokens": 200000, "percentage": 22.5,
        "categories": [
            {"name":"Messages", "tokens":40000, "kind":"used"},
            {"name":"System tools", "tokens":5000, "kind":"used"},
            {"name":"MCP tools", "tokens":60000, "kind":"deferred"},
            {"name":"Free space", "tokens":155000, "kind":"free"},
            {"name":"Compact buffer", "tokens":15000, "kind":"buffer"},
            {"name":"System tools", "tokens":12000, "kind":"deferred"},
            {"name":"Free space", "tokens":155000, "kind":"free"},
            {"name":"Memory", "tokens":1000, "kind":"used"},
        ]
    });
    let text = "<local-command-stdout>9k / 100k tokens\nMessages: 9k tokens</local-command-stdout>";
    let record = json!({"type":"system", "subtype":"local_command", "contextUsage":usage, "content":text});
    let data = tally(Provider::Claude, &[record]).breakdown(&[]).unwrap();
    assert_eq!(data.source, ContextBreakdownSource::Reported);
    assert_eq!((data.total_tokens, data.window_tokens), (Some(45_000), Some(200_000)));
    assert_eq!(category_tokens(&data), [
        ("messages", 40_000), ("system_tools", 5_000),
        ("autocompact_buffer", 15_000), ("memory", 1_000),
    ]);

    let empty_categories = json!({"total_tokens":45000, "raw_max_tokens":200000, "categories":[]});
    let record = json!({"type":"system", "subtype":"local_command", "contextUsage":empty_categories});
    let user_message = json!({"type":"user", "message":{"content":"estimated transcript input"}});
    let fallback = tally(Provider::Claude, &[record, user_message]).breakdown(&[]).unwrap();
    assert_eq!(fallback.source, ContextBreakdownSource::Transcript);
    assert_eq!(category_tokens(&fallback), [("messages", 6)]);
}

#[test]
fn claude_context_report_expires_on_conversation_or_compaction() {
    use serde_json::json;
    let records = [
        json!({"type":"user", "isVisibleInTranscriptOnly":true, "message":{"content":[
            {"type":"text", "text":"<local-command-stdout>\n45k / 200k tokens\nMessages: 45k tokens\n</local-command-stdout>"}
        ]}}),
        json!({"type":"system", "subtype":"turn_duration"}),
    ];
    assert_eq!(tally(Provider::Claude, &records).breakdown(&[]).unwrap().source, ContextBreakdownSource::Reported);
    for next in [
        json!({"type":"user", "message":{"content":"new message"}}),
        json!({"type":"assistant", "message":{"content":[{"type":"output_text","text":"new reply"}]}}),
        json!({"type":"assistant", "message":{"content":[{"type":"tool_use","name":"read","input":{}}]}}),
        json!({"type":"user", "message":{"content":[{"type":"tool_result","content":"output"}]}}),
        json!({"type":"system", "subtype":"compact_boundary"}),
    ] {
        let input: Vec<_> = records.iter().cloned().chain([next]).collect();
        let startup = [Instruction { source: "CLAUDE.md".into(), text: "startup file".into() }];
        let data = tally(Provider::Claude, &input).breakdown(&startup).unwrap();
        assert_eq!(data.source, ContextBreakdownSource::Transcript);
        assert_ne!(data.total_tokens, Some(45_000));
    }
}

#[test]
fn claude_system_records_count_only_hook_additional_context() {
    use serde_json::json;
    let records = [
        json!({"type":"user", "message":{"content":"user message"}}),
        json!({"type":"system", "subtype":"local_command", "content":"<command-name>/help</command-name>"}),
        json!({"type":"system", "subtype":"notification", "content":"a notice"}),
        json!({"type":"system", "subtype":"hook_response", "hook_event":"SessionStart",
            "outcome":"success", "stdout":"screen notification"}),
        json!({"type":"system", "subtype":"hook_response", "hook_event":"SessionStart",
            "outcome":"success", "stdout":r#"{"hookSpecificOutput":{"additionalContext":"hook context"}}"#}),
    ];
    let before = tally(Provider::Claude, &records).breakdown(&[]).unwrap();
    assert_eq!(category_tokens(&before), [("instructions", 3), ("messages", 3)]);
    let after: Vec<_> = records.into_iter().chain([
        json!({"type":"system", "subtype":"compact_boundary"}),
        json!({"type":"user", "isCompactSummary":true, "message":{"content":"summary text"}}),
    ]).collect();
    let data = tally(Provider::Claude, &after).breakdown(&[]).unwrap();
    assert_eq!(category_tokens(&data), [("messages", 3)]);
}

#[test]
fn claude_context_tally_resets_turn_content_and_keeps_startup_instructions() {
    use serde_json::json;
    let old = [
        json!({"type":"user", "message":{"content":"old user text"}}),
        json!({"type":"assistant", "message":{"content":[
            {"type":"text","text":"old reply"}, {"type":"thinking","thinking":"old thought"},
            {"type":"tool_use","name":"read","input":{"path":"old"}}
        ]}}),
        json!({"type":"user", "message":{"content":[{"type":"tool_result","content":[
            {"type":"text","text":"old output<system-reminder>old reminder</system-reminder>"}
        ]}]}}),
        json!({"type":"attachment", "attachment":{"type":"prompt_snapshot","systemPrompt":"snapshot prompt"}}),
        json!({"type":"attachment", "attachment":{"type":"invoked_skills","skills":[{"content":"a skill body"}]}}),
    ];
    let startup = [Instruction { source: "CLAUDE.md".into(), text: "startup file".into() }];
    let reminder = "<system-reminder>old reminder</system-reminder>";
    let before = tally(Provider::Claude, &old).breakdown(&startup).unwrap();
    assert_eq!(category_tokens(&before), [
        ("instructions", 3 + estimate_tokens(reminder) + 3 + 3), ("messages", 5), ("reasoning", 2),
        ("tool_calls", 4), ("tool_results", 2),
    ]);
    let input: Vec<_> = old.into_iter().chain([
        json!({"type":"system", "subtype":"compact_boundary"}),
        json!({"type":"user", "isMeta":true, "isCompactSummary":true, "message":{"content":"summary text"}}),
    ]).collect();
    assert_eq!(category_tokens(&tally(Provider::Claude, &input).breakdown(&startup).unwrap()),
        [("instructions", 3), ("messages", 3)]);
}

#[test]
fn codex_compacted_replaces_prior_messages_and_instructions() {
    use serde_json::json;
    let startup = json!({
        "type":"message","role":"user",
        "content":[{"type":"input_text","text":"workspace rules"}],
        "internal_chat_message_metadata_passthrough":{"content_item_kinds":["agents_md.instructions"]}
    });
    let old = [
        json!({"type":"session_meta","payload":{"base_instructions":"base instructions"}}),
        json!({"type":"response_item","payload":startup}),
        json!({"type":"response_item","payload":{"type":"message","role":"developer","content":"old rule".repeat(1000)}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":"old question"}}),
    ];
    let before = tally(Provider::Codex, &old).breakdown(&[]).unwrap();
    assert_eq!(category_tokens(&before), [("instructions", 2_007), ("messages", 3)]);
    for startup_in_history in [false, true] {
        let mut history = vec![
            json!({"type":"message","role":"developer","content":"new rule"}),
            json!({"type":"message","role":"system","content":"system rules"}),
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"new question"}]}),
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"new reply"}]}),
            json!({"type":"reasoning","summary":[{"type":"summary_text","text":"a thought"}]}),
            json!({"type":"function_call","name":"read","arguments":"{}"}),
            json!({"type":"function_call_output","output":"file text"}),
        ];
        if startup_in_history {
            history.insert(0, startup.clone());
        }
        let input: Vec<_> = old.iter().cloned().chain([
            json!({"type":"compacted","payload":{"replacement_history":history,"message":"summary text"}}),
            json!({"type":"event_msg","payload":{"type":"context_compacted"}}),
        ]).collect();
        let after = tally(Provider::Codex, &input).breakdown(&[]).unwrap();
        assert_eq!(category_tokens(&after), [
            ("instructions", 12), ("messages", 8), ("reasoning", 2),
            ("tool_calls", 2), ("tool_results", 2),
        ]);
    }
}

#[test]
fn codex_context_tally_resets_turn_content_and_keeps_base_and_agents_md() {
    use serde_json::json;
    let old = [
        json!({"type":"session_meta","payload":{"base_instructions":"base instructions"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
            {"type":"input_text","text":"workspace rules"}, {"type":"input_text","text":"cwd info"},
            {"type":"input_text","text":"question here"}
        ],"internal_chat_message_metadata_passthrough":{"content_item_kinds":[
            "agents_md.instructions","environments.environment_context","text"
        ]}}}),
        json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"reply now"}]}}),
        json!({"type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"a summary"}],
            "content":[{"type":"reasoning_text","text":"a thought"}]}}),
        json!({"type":"response_item","payload":{"type":"function_call","name":"read","arguments":r#"{"path":"fixture"}"#}}),
        json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"edit","input":"some text"}}),
        json!({"type":"response_item","payload":{"type":"function_call_output","output":"file text"}}),
        json!({"type":"response_item","payload":{"type":"custom_tool_call_output","output":[{"type":"input_text","text":"finished"}]}}),
    ];
    let before = tally(Provider::Codex, &old).breakdown(&[]).unwrap();
    assert_eq!(category_tokens(&before), [
        ("instructions", 9), ("messages", 5), ("reasoning", 4), ("tool_calls", 8), ("tool_results", 4),
    ]);
    for boundary in [json!({"type":"event_msg","payload":{"type":"context_compacted"}}), json!({"type":"compacted"})] {
        let input: Vec<_> = old.iter().cloned().chain([boundary, json!({"type":"response_item","payload":{
            "type":"message","role":"assistant","content":[{"type":"output_text","text":"after compact"}]
        }})]).collect();
        assert_eq!(category_tokens(&tally(Provider::Codex, &input).breakdown(&[]).unwrap()),
            [("instructions", 7), ("messages", 3)]);
    }
}

#[test]
fn path_scoped_rules_stay_visible_without_counting_as_startup_tokens() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let project = home.join("repo");
    let always = "Project instructions";
    let scoped = "---\npaths: ['src/**']\n---\nCheck tests before editing.";
    write(home, "repo/CLAUDE.md", always);
    write(home, "repo/.claude/rules/project.md", scoped);
    write(home, ".claude/rules/user.md", scoped);
    let thread = uuid::Uuid::new_v4().to_string();
    write(home, &format!(".claude/projects/repo/{thread}.jsonl"),
        r#"{"type":"user","message":{"content":"Hello"}}"#);
    let fs = crate::session::session_hooks::Filesystems::default()
        .resolve(home.to_owned(), &Location::Native).unwrap();
    let query = Query {
        provider: Provider::Claude, location: Location::Native, cwd: Some(project),
        thread, native_id: None,
    };
    let prompts = Reader::default().read(home, &query, &fs);
    assert_eq!(prompts.instructions.iter().filter(|file| file.text.as_ref() == scoped).count(), 2);
    let breakdown = prompts.context_breakdown.unwrap();
    assert_eq!(
        category_tokens(&breakdown),
        [("instructions", estimate_tokens(always)), ("messages", estimate_tokens("Hello"))],
    );
}

#[test]
fn no_context_breakdown_without_a_readable_transcript() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    write(home, ".codex/AGENTS.md", "local file with instructions");
    let fs = crate::session::session_hooks::Filesystems::default()
        .resolve(home.to_owned(), &Location::Native).unwrap();
    let mut reader = Reader::default();
    let query = Query {
        provider: Provider::Codex, location: Location::Native, cwd: None,
        thread: "019d9ae1-9afe-7d92-8d3d-9d372536083a".into(), native_id: None,
    };
    let missing = reader.read(home, &query, &fs);
    assert!(!missing.instructions.is_empty());
    assert_eq!(missing.context_breakdown, None);
    write(home, &format!(".codex/sessions/rollout-{}.jsonl", query.thread), "");
    assert_eq!(reader.read(home, &query, &fs).context_breakdown, None);
    let serialized = serde_json::to_value(&missing).unwrap();
    assert!(serialized.get("context_breakdown").is_none());
    assert_eq!(serde_json::from_value::<Prompts>(serialized).unwrap(), missing);
}

fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn sources(rows: &[Instruction], root: &Path) -> Vec<String> {
    let root = fs::canonicalize(root).unwrap();
    rows.iter()
        .map(|row| {
            fs::canonicalize(&row.source)
                .unwrap()
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

#[test]
fn new_providers_read_instruction_files_for_the_selected_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    for file in [
        ".cursor/rules/user.mdc",
        ".cursor/rules/ignored.md",
        ".config/opencode/AGENTS.md",
        ".config/devin/AGENTS.md",
        ".grok/rules/user.md",
        ".grok/rules/nested/ignored.md",
        "work/AGENTS.md",
        "work/repo/.git",
        "work/repo/AGENTS.md",
        "work/repo/CLAUDE.md",
        "work/repo/.cursor/rules/nested/project.mdc",
        "work/repo/.grok/rules/project.md",
        "work/repo/pkg/AGENTS.md",
        "work/repo/sibling/AGENTS.md",
    ] {
        write(home, file, "instructions");
    }
    let filesystem = crate::session::session_hooks::Filesystems::default()
        .resolve(home.to_owned(), &Location::Native)
        .unwrap();
    let cases: [(_, _, &[&str]); 4] = [
        (
            AgentKind::Cursor,
            "cursor",
            &[
                ".cursor/rules/user.mdc",
                "work/repo/.cursor/rules/nested/project.mdc",
                "work/repo/CLAUDE.md",
                "work/repo/AGENTS.md",
                "work/repo/pkg/AGENTS.md",
            ],
        ),
        (
            AgentKind::OpenCode,
            "opencode",
            &[
                ".config/opencode/AGENTS.md",
                "work/repo/pkg/AGENTS.md",
                "work/repo/AGENTS.md",
                "work/AGENTS.md",
            ],
        ),
        (
            AgentKind::Grok,
            "grok",
            &[
                ".grok/rules/user.md",
                "work/repo/AGENTS.md",
                "work/repo/.grok/rules/project.md",
                "work/repo/pkg/AGENTS.md",
            ],
        ),
        (
            AgentKind::Devin,
            "devin",
            &[
                if cfg!(windows) {
                    "AppData/Roaming/devin/AGENTS.md"
                } else {
                    ".config/devin/AGENTS.md"
                },
                "work/repo/AGENTS.md",
                "work/repo/pkg/AGENTS.md",
            ],
        ),
    ];
    if cfg!(windows) {
        write(home, "AppData/Roaming/devin/AGENTS.md", "instructions");
    }
    let mut reader = Reader::default();
    for (agent, id, expected) in cases {
        let provider = Query::provider(&agent).unwrap();
        assert_eq!(Provider::for_id(id), Some(provider));
        let prompts = reader.read(
            home,
            &Query {
                provider,
                location: Location::Native,
                cwd: Some(home.join("work/repo/pkg")),
                thread: "missing".into(),
                native_id: None,
            },
            &filesystem,
        );
        assert_eq!(sources(&prompts.instructions, home), expected);
        assert!(prompts.turns.is_empty());
    }
}

#[test]
fn devin_reads_system_steps_for_the_native_session_in_turn_order() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let filesystem = crate::session::session_hooks::Filesystems::default()
        .resolve(home.to_owned(), &Location::Native)
        .unwrap();
    write(
        home,
        ".local/share/devin/cli/transcripts/quiet-river.json",
        r#"{
            "session_id":"quiet-river",
            "steps":[
                {"source":"system","timestamp":"2026-10-02T04:04:32.258323914+00:00","message":"initial instructions"},
                {"source":"agent","timestamp":"2026-10-02T04:04:33+00:00","message":"assistant output"},
                {"source":"user","timestamp":"2026-10-02T04:04:34+00:00","message":"typed question"},
                {"source":"system","timestamp":"2026-10-02T04:04:35+00:00","message":"<rules>project rules</rules>\nAPI_KEY=example-secret"},
                {"source":"user","timestamp":"2026-10-02T04:04:36+00:00","message":"another question"}
            ]
        }"#,
    );
    let mut reader = Reader::default();
    let mut query = Query {
        provider: Provider::Devin,
        location: Location::Native,
        cwd: None,
        thread: "h-managed".into(),
        native_id: Some("quiet-river".into()),
    };
    let prompts = reader.read(home, &query, &filesystem);
    let data = prompts.context_breakdown.as_ref().unwrap();
    assert_eq!(data.source, ContextBreakdownSource::Transcript);
    assert_eq!(category_tokens(data), [("instructions", 17), ("messages", 11)]);
    assert_eq!(
        &*prompts.turns,
        &[
            Arc::new(InjectedTurn {
                number: 1,
                timestamp: Some("2026-10-02T04:04:32.258323914+00:00".into()),
                context: vec![InjectedPrompt::Text("initial instructions".into())],
            }),
            Arc::new(InjectedTurn {
                number: 2,
                timestamp: Some("2026-10-02T04:04:34+00:00".into()),
                context: vec![InjectedPrompt::Text(
                    "<rules>project rules</rules>\nAPI_KEY=[伏字]".into()
                )],
            }),
        ]
    );
    query.native_id = Some("missing".into());
    assert_eq!(reader.read(home, &query, &filesystem), Prompts::default());
    query.native_id = Some("../transcripts/quiet-river".into());
    assert_eq!(reader.read(home, &query, &filesystem), Prompts::default());
}

#[test]
fn claude_memory_walks_in_order_and_resolves_imports_to_four_hops() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "managed/CLAUDE.md", "managed");
    write(
        root,
        "managed/managed-settings.json",
        r#"{"claudeMd":"managed inline rules","env":{"KEY":"ignored"}}"#,
    );
    write(root, "home/.claude/CLAUDE.md", "@~/user.md");
    write(root, "home/user.md", "user rules");
    write(root, "repo/.git", "gitdir: /worktrees/repo");
    write(root, "CLAUDE.md", "outside repo");
    write(root, "repo/CLAUDE.md", "repo rules");
    write(root, "repo/.claude/CLAUDE.md", "project rules");
    write(root, "repo/CLAUDE.local.md", "local rules");
    write(root, "repo/pkg/CLAUDE.md",
        "See @docs/instructions\\ file.md and @another.md.\n`@inline.md`\n\x60\x60\x60\n@fenced.md\n\x60\x60\x60\n@../../home/user.md\n@.env.local");
    write(
        root,
        "repo/pkg/docs/instructions file.md",
        "@b.md @../another.md",
    );
    write(root, "repo/pkg/docs/b.md", "@c.md @../CLAUDE.md");
    write(root, "repo/pkg/docs/c.md", "@d.md");
    write(root, "repo/pkg/docs/d.md", "@e.md");
    for name in ["docs/e.md", "inline.md", "fenced.md", ".env.local"] {
        write(root, &format!("repo/pkg/{name}"), "must not load");
    }
    write(root, "repo/pkg/another.md", "another rule");

    let paths = SessionPaths {
        home: root.join("home"),
        cwd: Some(root.join("repo/pkg")),
        config: root.join("home/.claude"),
        managed: Some(root.join("managed")),
    };
    let rows = Reader::default().instructions(Provider::Claude, &paths);
    assert_eq!(
        sources(&rows, root),
        [
            "managed/CLAUDE.md",
            "managed/managed-settings.json",
            "home/.claude/CLAUDE.md",
            "home/user.md",
            "repo/CLAUDE.md",
            "repo/.claude/CLAUDE.md",
            "repo/CLAUDE.local.md",
            "repo/pkg/CLAUDE.md",
            "repo/pkg/docs/instructions file.md",
            "repo/pkg/docs/b.md",
            "repo/pkg/docs/c.md",
            "repo/pkg/docs/d.md",
            "repo/pkg/another.md",
        ]
    );
}

#[test]
fn codex_selects_one_nonempty_file_per_directory_and_respects_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "home/.codex/AGENTS.override.md", "global override");
    write(root, "home/.codex/AGENTS.md", "suppressed");
    write(
        root,
        "home/.codex/config.toml",
        "project_doc_fallback_filenames = ['RULES.md']\nproject_doc_max_bytes = 13",
    );
    write(root, "AGENTS.md", "outside repo");
    write(root, "repo/.git", "gitdir: /worktrees/repo");
    write(root, "repo/AGENTS.override.md", " \n");
    write(root, "repo/AGENTS.md", "root");
    write(root, "repo/a/RULES.md", "abc");
    write(
        root,
        "repo/a/b/AGENTS.override.md",
        "last source over the limit",
    );
    write(root, "repo/a/b/AGENTS.md", "suppressed");
    write(root, "repo/a/b/c/AGENTS.md", "past the limit");
    write(root, "plain/AGENTS.md", "parent without .git");
    write(root, "plain/cwd/AGENTS.md", "only the cwd");
    let mut paths = SessionPaths {
        home: root.join("home"),
        cwd: Some(root.join("repo/a/b/c")),
        config: root.join("home/.codex"),
        managed: None,
    };
    let mut reader = Reader::default();
    let rows = reader.instructions(Provider::Codex, &paths);
    assert_eq!(
        sources(&rows, root),
        [
            "home/.codex/AGENTS.override.md",
            "repo/AGENTS.md",
            "repo/a/RULES.md",
            "repo/a/b/AGENTS.override.md",
        ]
    );
    assert_eq!(&*rows[3].text, "last source over the limit");

    paths.cwd = Some(root.join("plain/cwd"));
    let rows = reader.instructions(Provider::Codex, &paths);
    assert_eq!(
        sources(&rows, root),
        ["home/.codex/AGENTS.override.md", "plain/cwd/AGENTS.md"]
    );
}

#[test]
fn claude_injected_prompts_keep_turn_boundaries_and_omit_typed_text() {
    let rows = read_transcript(
        Cursor::new(include_str!(
            "../../../tests/fixtures/claude/injected-prompts.jsonl"
        )),
        Provider::Claude,
    )
    .unwrap();
    assert_eq!(
        rows.turns
            .iter()
            .map(|turn| turn.number)
            .collect::<Vec<_>>(),
        [1, 3]
    );
    assert_eq!(
        rows.turns[0].timestamp.as_deref(),
        Some("2026-11-28T00:00:02Z")
    );
    let events = rows.turns[0].context.iter().filter_map(|prompt| match prompt {
        InjectedPrompt::Hook(context) => Some(context.event.as_str()),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(events, ["SessionStart", "UserPromptSubmit"]);
    assert_eq!(
        rows.turns[0].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(),
        [
            "startup context",
            "<system-reminder>Read A & B</system-reminder>",
            "before answering",
            "skill expansion",
            "attached notes",
            "<system_reminder>nested reminder</system_reminder>",
        ]
    );
    assert_eq!(
        rows.turns[1].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(),
        [
            "<command-name>/guide</command-name>",
            "CLI system prompt",
            "Authorization: [伏字]",
            "<system-reminder>before following up</system-reminder>",
        ]
    );
}

#[test]
fn claude_prefers_recorded_instruction_sources_and_groups_resume_context() {
    let recorded = read_transcript(Cursor::new(concat!(
        r#"{"type":"user","message":{"content":"first turn"}}"#, "\n",
        r#"{"type":"attachment","attachment":{"type":"instructions","files":[{"path":"/project/CLAUDE.md","content":"first source"},{"path":"/project/.env","content":"hidden"},{"path":"/home/rules.md","content":"second source"}]}}"#, "\n",
        r#"{"type":"assistant"}"#, "\n",
        r#"{"type":"attachment","attachment":{"type":"hook_additional_context","hookEvent":"SessionStart","content":["resumed"]}}"#, "\n",
        r#"{"type":"user","timestamp":"2026-11-28T00:02:00Z","message":{"content":"second turn"}}"#, "\n",
        r#"{"type":"attachment","attachment":{"type":"instructions","files":[{"path":"/project/deeper/CLAUDE.md","content":"new rules"}]}}"#,
    )), Provider::Claude).unwrap();
    let files = recorded.instructions.unwrap();
    assert_eq!(
        files
            .iter()
            .map(|file| file.source.as_str())
            .collect::<Vec<_>>(),
        ["/project/CLAUDE.md", "/home/rules.md"]
    );
    assert_eq!(recorded.turns.len(), 1);
    assert_eq!(recorded.turns[0].number, 2);
    assert_eq!(
        recorded.turns[0].timestamp.as_deref(),
        Some("2026-11-28T00:02:00Z")
    );
    assert_eq!(
        recorded.turns[0].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(),
        ["resumed", "/project/deeper/CLAUDE.md\n\nnew rules"]
    );
}

#[test]
fn codex_and_antigravity_only_show_recorded_injections() {
    let codex = read_transcript(Cursor::new(concat!(
        r#"{"type":"event_msg","payload":{"type":"task_started"}}"#, "\n",
        r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"developer context"}]}}"#, "\n",
        r#"{"type":"response_item","payload":{"type":"message","role":"user","internal_chat_message_metadata_passthrough":{"content_item_kinds":["user.text","agents_md.instructions"]},"content":[{"type":"input_text","text":"user text"},{"type":"input_text","text":"repository context"}]}}"#,
    )), Provider::Codex).unwrap();
    assert_eq!(
        codex.turns[0].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(),
        ["developer context", "repository context"]
    );

    let agy = read_transcript(
        Cursor::new(concat!(
            r#"{"type":"SYSTEM_MESSAGE","content":"startup"}"#,
            "\n",
            r#"{"type":"USER_INPUT","content":"user text"}"#,
            "\n",
            r#"{"type":"SYSTEM_MESSAGE","content":"added context"}"#,
            "\n",
            r#"{"type":"PLANNER_RESPONSE","content":"reply","tool_calls":[{"name":"read","args":{"path":"file"}}]}"#,
            "\n",
            r#"{"type":"GENERIC","content":"tool output"}"#,
        )),
        Provider::Antigravity,
    )
    .unwrap();
    assert_eq!(agy.turns[0].number, 1);
    assert_eq!(agy.turns[0].context.iter().map(InjectedPrompt::text).collect::<Vec<_>>(), ["startup", "added context"]);
    assert_eq!(category_tokens(&agy.context.breakdown(&[]).unwrap()), [
        ("instructions", 4), ("messages", 3), ("tool_calls", 4), ("tool_results", 2),
    ]);
}

#[test]
fn codex_reads_recorded_hook_prompt_fragments() {
    let recorded = read_transcript(Cursor::new(include_str!("../../../tests/fixtures/codex/hook-prompt.jsonl")), Provider::Codex).unwrap();
    assert_eq!(recorded.turns[0].context, [InjectedPrompt::Hook(HookContext {
        event: "UserPromptSubmit".into(),
        text: "追加の指示".into(),
    })]);
}

fn assert_same_as_full_read(reader: &mut Reader, path: &Path) -> Arc<RecordedPrompts> {
    let cached = reader.recorded(path, Provider::Claude).unwrap();
    let full = Reader::default().recorded(path, Provider::Claude).unwrap();
    assert_eq!(cached.turns, full.turns);
    assert_eq!(cached.instructions, full.instructions);
    assert_eq!(cached.context.records, full.context.records);
    assert_eq!(cached.context.breakdown(&[]), full.context.breakdown(&[]));
    cached
}

#[test]
fn appended_transcripts_continue_from_the_last_read() {
    use std::io::Write;

    let user = |text: &str| format!("{}\n", serde_json::json!({"type":"user","message":{"content":text}}));
    let meta = |text: &str| format!("{}\n", serde_json::json!({"type":"user","isMeta":true,"message":{"content":text}}));
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("session.jsonl");
    let mut raw = user("first") + &meta("early note");
    for turn in 0..200 {
        raw += &user(&format!("prompt {turn}"));
        raw += &meta(&format!("note {turn}"));
    }
    fs::write(&path, &raw).unwrap();
    let mut reader = Reader::default();
    let before = assert_same_as_full_read(&mut reader, &path);
    assert_eq!(before.turns.len(), 201);

    // The last turn is still open. Finishing it for display must not close it for later rows.
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(meta("same turn").as_bytes()).unwrap();
    let after = assert_same_as_full_read(&mut reader, &path);
    assert_eq!(after.turns.last().unwrap().context.len(), 2);

    // A row can be visible before its newline, or cut in the middle.
    let row = meta("split row");
    let (start, end) = row.split_at(20);
    file.write_all(start.as_bytes()).unwrap();
    assert_same_as_full_read(&mut reader, &path);
    file.write_all(end.trim_end().as_bytes()).unwrap();
    assert_same_as_full_read(&mut reader, &path);
    file.write_all(b"\n").unwrap();
    let after = assert_same_as_full_read(&mut reader, &path);
    assert_eq!(after.turns.last().unwrap().context.len(), 3);

    // Rows already read are not parsed again: an edit that leaves the tail intact goes unnoticed.
    let mut edit = fs::OpenOptions::new().write(true).open(&path).unwrap();
    edit.seek(SeekFrom::Start(raw.find("early note").unwrap() as u64)).unwrap();
    edit.write_all(b"EDITED").unwrap();
    file.write_all(user("another").as_bytes()).unwrap();
    let resumed = reader.recorded(&path, Provider::Claude).unwrap();
    assert_eq!(resumed.turns[0].context[0].text(), "early note");

    // A shorter file and a replaced file start over.
    fs::write(&path, user("short") + &meta("rewritten")).unwrap();
    let short = assert_same_as_full_read(&mut reader, &path);
    assert_eq!(short.turns.len(), 1);
    let replacement = temp.path().join("replacement.jsonl");
    fs::write(&replacement, raw + &meta("longer than before")).unwrap();
    fs::rename(&replacement, &path).unwrap();
    assert_eq!(assert_same_as_full_read(&mut reader, &path).turns.len(), 201);
}

#[test]
fn caches_file_content_and_checks_symlink_targets_and_credential_values() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let file = root.join("AGENTS.md");
    write(
        root,
        "AGENTS.md",
        "api_key: fake-key\nsk-ant-aaaaaaaaaaaaaaaaaa",
    );
    let mut reader = Reader::default();
    let text = reader.file(&file).unwrap().1;
    assert!(Arc::ptr_eq(&text, &reader.file(&file).unwrap().1));
    assert_eq!(redact(&text), "api_key: [伏字]\n[伏字]");
    write(root, "AGENTS.md", "updated text");
    assert_eq!(&*reader.file(&file).unwrap().1, "updated text");
    write(root, "credentials/unmarked.md", "must not read");
    assert!(reader.file(&root.join("credentials/unmarked.md")).is_none());
    #[cfg(unix)]
    {
        let link = root.join("public.md");
        std::os::unix::fs::symlink(root.join("credentials/unmarked.md"), &link).unwrap();
        assert!(reader.file(&link).is_none());
    }
}

#[test]
fn transcript_lru_caches_multiple_threads_and_resumes_after_mtime_touch() {
    use std::io::Write;
    use std::time::Duration;

    let user = |text: &str| format!("{}\n", serde_json::json!({"type":"user","message":{"content":text}}));
    let meta = |text: &str| format!("{}\n", serde_json::json!({"type":"user","isMeta":true,"message":{"content":text}}));
    let temp = tempfile::tempdir().unwrap();
    let path_a = temp.path().join("a.jsonl");
    let path_b = temp.path().join("b.jsonl");
    let raw_a = user("a0") + &meta("note a0") + &user(&"x".repeat(200));
    let raw_b = user("b0") + &meta("note b0");
    fs::write(&path_a, &raw_a).unwrap();
    fs::write(&path_b, &raw_b).unwrap();

    let mut reader = Reader::default();
    let a0 = reader.recorded(&path_a, Provider::Claude).unwrap();
    assert_eq!(a0.turns.len(), 1);
    let offset_a0 = raw_a.len() as u64;
    let b0 = reader.recorded(&path_b, Provider::Claude).unwrap();
    assert_eq!(b0.turns.len(), 1);
    assert_eq!(reader.transcripts.len(), 2);

    // Edit an already-read row in A without changing the 128-byte tail anchor, then append.
    // Switching A -> B -> A must resume A from offset_a0 instead of re-reading byte 0.
    let mut edit = fs::OpenOptions::new().write(true).open(&path_a).unwrap();
    edit.seek(SeekFrom::Start(raw_a.find("note a0").unwrap() as u64)).unwrap();
    edit.write_all(b"EDITED!").unwrap();
    let mut append = fs::OpenOptions::new().append(true).open(&path_a).unwrap();
    append.write_all(meta("same turn").as_bytes()).unwrap();
    let a1 = reader.recorded(&path_a, Provider::Claude).unwrap();
    assert_eq!(a1.turns[0].context[0].text(), "note a0");
    assert_eq!(a1.turns[1].context[0].text(), "same turn");
    let target_a = fs::canonicalize(&path_a).unwrap();
    let cached_a = reader.transcripts.iter().find(|entry| entry.path == target_a).unwrap();
    assert!(cached_a.rows.offset > offset_a0);

    // Touch mtime without changing file size: resumes incrementally and reuses cached prompts.
    let modified = fs::metadata(&path_a).unwrap().modified().unwrap() + Duration::from_secs(5);
    fs::OpenOptions::new().write(true).open(&path_a).unwrap().set_modified(modified).unwrap();
    let a2 = reader.recorded(&path_a, Provider::Claude).unwrap();
    assert!(Arc::ptr_eq(&a1, &a2));

    // Evicts oldest entry when exceeding TRANSCRIPT_CACHE_LIMIT (8).
    let mut extra_paths = Vec::new();
    for i in 0..TRANSCRIPT_CACHE_LIMIT {
        let p = temp.path().join(format!("extra-{i}.jsonl"));
        fs::write(&p, user(&format!("extra {i}"))).unwrap();
        reader.recorded(&p, Provider::Claude).unwrap();
        extra_paths.push(fs::canonicalize(&p).unwrap());
    }
    assert_eq!(reader.transcripts.len(), TRANSCRIPT_CACHE_LIMIT);
    let target_b = fs::canonicalize(&path_b).unwrap();
    assert!(!reader.transcripts.iter().any(|entry| entry.path == target_b));
    assert!(!reader.transcripts.iter().any(|entry| entry.path == target_a));
    assert!(reader.transcripts.iter().any(|entry| entry.path == extra_paths[TRANSCRIPT_CACHE_LIMIT - 1]));
}

#[test]
fn value_tokens_matches_serialized_json_without_allocating() {
    let cases = [
        Value::Null,
        serde_json::json!(""),
        serde_json::json!("hello world"),
        serde_json::json!("日本語と\"quote\"\\slash\n\t\x08\x0c\x01"),
        serde_json::json!(true),
        serde_json::json!(false),
        serde_json::json!(0),
        serde_json::json!(-12345.6789),
        serde_json::json!([]),
        serde_json::json!({}),
        serde_json::json!({
            "command": "rg -n \"foo\\bar\" src/",
            "nested": {
                "items": [1, 2.5, null, true, false, "日本語テスト\n改行\x07"],
                "empty": [],
                "obj": {"a": "b"}
            }
        }),
    ];
    for value in &cases {
        let expected = match value {
            Value::Null => 0,
            Value::String(text) => estimate_tokens(text),
            _ => estimate_tokens(&value.to_string()),
        };
        assert_eq!(value_tokens(value), expected, "mismatch for {value}");
    }
}

#[test]
fn codex_transcript_path_uses_uuidv7_day_directory() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join(".codex");
    // Timestamp encoded in the top 48 bits of a UUIDv7.
    let started_at: u64 = 1_760_000_000_000;
    let raw = ((started_at as u128) << 80) | (7u128 << 76) | (0x8u128 << 60) | 0x1234;
    let id = uuid::Uuid::from_u128(raw).to_string();
    let day = config
        .join("sessions")
        .join(crate::sys::local_date(started_at).replace('-', "/"));
    fs::create_dir_all(&day).unwrap();
    let expected = day.join(format!("rollout-2025-10-09T00-00-00-{id}.jsonl"));
    fs::write(&expected, "{}\n").unwrap();

    let query = Query {
        provider: Provider::Codex,
        location: Location::Native,
        cwd: None,
        thread: id.clone(),
        native_id: Some(id),
    };
    let paths = SessionPaths {
        home: temp.path().to_owned(),
        cwd: None,
        config,
        managed: None,
    };
    assert_eq!(transcript_path(temp.path(), &query, &paths), Some(expected));
}
