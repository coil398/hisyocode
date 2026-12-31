use super::*;
use crate::agent::ThreadId;
use serde_json::json;

#[test]
fn codex_weekly_reset_survives_delayed_observations() {
    let mut cache = LimitCache::default();
    let place = Location::Wsl { distro: "Ubuntu".into() };
    let weekly = |at_ms, used_percent, reset| UsageState::Known {
        at_ms,
        snapshot: crate::agent::RateLimitSnapshot {
            windows: vec![RateWindow { label: "Weekly".into(), used_percent,
                window_minutes: Some(10_080), resets_at_ms: Some(reset) }],
            plan: Some("promax".into()),
        },
    };
    let mut observe = |state| cache.merge(None, &place, "codex", None, &state);
    assert!(observe(weekly(1, 47., 1798843752000)));
    assert!(observe(weekly(2, 0., 1798928579000)));
    assert!(!observe(weekly(3, 47., 1798843752000)));
    assert!(observe(weekly(4, 1., 1798928578000)));
    assert!(!observe(weekly(2, 0., 1798928579000)));
    assert_eq!(cache.local[0].state, weekly(4, 1., 1798928578000));
    assert!(cache.merge(None, &place, "codex", Some("other"), &weekly(5, 47., 1798843752000)));
}

#[test]
fn remove_local_drops_only_the_matching_entry() {
    let known = UsageState::Known {
        at_ms: 1,
        snapshot: crate::agent::RateLimitSnapshot {
            windows: vec![RateWindow { label: "7d".into(), used_percent: 1., window_minutes: None, resets_at_ms: None }],
            plan: None,
        },
    };
    let mut cache = LimitCache::default();
    cache.merge(None, &Location::Native, "codex", None, &known);
    cache.merge(None, &Location::Native, "codex", Some("work"), &known);
    assert!(cache.remove_local(&Location::Native, "codex", Some("work")));
    assert!(!cache.remove_local(&Location::Native, "codex", Some("work")));
    assert_eq!(cache.local.len(), 1);
    assert!(cache.local[0].account.is_none());
}

#[test]
fn claude_limit_event_keeps_plan_and_model_windows_from_the_previous_value() {
    let window = |label: &str, used_percent| RateWindow { label: label.into(), used_percent, window_minutes: None, resets_at_ms: None };
    let known = |at_ms, plan: Option<&str>, windows| UsageState::Known {
        at_ms, snapshot: crate::agent::RateLimitSnapshot { windows, plan: plan.map(str::to_owned) },
    };
    let mut cache = LimitCache::default();
    cache.merge(None, &Location::Native, "claude", None, &known(1, Some("max"), vec![window("7d", 1.), window("Fable 週間", 5.)]));
    cache.merge(None, &Location::Native, "claude", None, &known(2, None, vec![window("5h", 2.), window("7d-overage", 3.)]));
    let UsageState::Known { snapshot, .. } = &cache.local[0].state else { panic!() };
    assert_eq!(snapshot.plan.as_deref(), Some("max"));
    let labels: Vec<_> = snapshot.windows.iter().map(|w| w.label.as_str()).collect();
    assert_eq!(labels, ["5h", "Fable 週間"]);
    cache.merge(None, &Location::Native, "claude", None, &known(3, Some("pro"), vec![window("7d", 4.)]));
    let UsageState::Known { snapshot, .. } = &cache.local[0].state else { panic!() };
    assert_eq!(snapshot.windows.iter().map(|w| w.label.as_str()).collect::<Vec<_>>(), ["7d"]);
    cache.merge(None, &Location::Native, "codex", None, &known(1, Some("Plus"), vec![window("Weekly", 1.)]));
    cache.merge(None, &Location::Native, "codex", None, &known(2, None, vec![window("Weekly", 2.)]));
    let UsageState::Known { snapshot, .. } = &cache.local[1].state else { panic!() };
    assert_eq!(snapshot.plan, None);
}

#[test]
fn usage_history_combined_reports_cover_both_ranges() {
    let now = 40 * DAY_SECONDS as u64 * 1_000 + 12_000;
    let day = DAY_SECONDS as u64 * 1_000;
    let record = |at_ms, model: Option<&str>, input, reported| UsageRecord {
        at_ms, model: model.map(str::to_owned), service_tier: None,
        usage: TokenUsage { input, ..TokenUsage::default() }, cost_basis: None, reported,
    };
    let usage = ThreadUsage { records: vec![
        record(now - 31 * day, Some("priced"), 19, None),
        record(now + 20, Some("priced"), 7, None),
        record(now - 29 * day - 12_001, Some("priced"), 11, Some(0.1)),
        record(now - 6 * day - 12_001, Some("priced"), 5, Some(0.2)),
        record(now, None, 3, None),
        record(now + 1, Some("priced"), 23, None),
        record(now, Some("priced"), 2, Some(0.3)),
        record(now, None, 0, None),
    ], limits: None };
    let project = Project { key: "project".into(), name: "Project".into(), detail: Some("path".into()) };
    let keys = [ThreadKey("one".into()), ThreadKey("two".into())];
    let threads = || ["claude", "codex"].into_iter().zip(&keys).map(|(provider, key)| UsageThread {
        key, provider, project: &project, title: provider, tier: Some("fast"), usage: &usage,
    });
    let prefs = ModelPrefs::default();
    let rates = serde_json::from_value(json!({"priced": {
        "input_cost_per_token": 0.125, "output_cost_per_token": 0.25, "provider_specific_entry": {"fast": 2},
    }})).unwrap();
    let offset = |at| Some(if at >= now - 28 * day { 0 } else { 3_600 });
    let (summary, reports, next) = collect_reports(threads(), now, offset, &prefs, Some(&rates));
    assert_eq!(summary.total.tokens.input, 140);
    assert_eq!(summary.models["priced"].tokens.input, 134);
    assert_eq!(summary.models[UNKNOWN_MODEL].tokens.input, 6);
    assert_eq!(summary.models[UNKNOWN_MODEL].cost, None);
    assert!((summary.total.cost.unwrap() - 25.7).abs() < 1e-9);
    assert_eq!(next, Some(now + 1));
    let [week, month] = reports.unwrap();
    for (report, days, input, cost) in [(&week, 7, 10, 0.6), (&month, 30, 42, 1.2)] {
        assert_eq!(report.days.len(), days);
        assert_eq!(report.days.last().unwrap().index, 40);
        assert_eq!(report.days.last().unwrap().total.tokens.input, 10);
        assert_eq!(report.total.tokens.input, input);
        assert_eq!(report.providers["claude"].tokens.input, input / 2);
        assert!((report.total.cost.unwrap() - cost).abs() < 1e-9);
    }
    assert_eq!(month.days[0].total.tokens.input, 22);
    assert_eq!(month.days[22].total.tokens.input, 10);
    let bad_day = now - 31 * day;
    let offset = |at| (at != bad_day).then_some(0);
    let (all, reports, next) = collect_reports(threads(), now, offset, &prefs, Some(&rates));
    assert_eq!(reports.unwrap_err(), bad_day);
    assert_eq!(all.total, summary.total);
    assert_eq!(next, Some(now + 1));
}

#[test]
fn usage_history_compact_log_matches_full_replay_and_fork_prefix() {
    use crate::agent::{ItemPhase, TurnOutcome};
    let dir = tempfile::tempdir().unwrap();
    let id = "fork";
    let turn = |id: &str| id.to_owned();
    let usage = |input| AgentEvent::Usage { usage: TokenUsage { input, ..TokenUsage::default() } };
    let item = |kind, text: String| AgentEvent::Item {
        turn_id: turn("implicit"), item_id: "cmd".into(), phase: ItemPhase::Completed, kind, text,
        exit_code: None, outcome: None,
    };
    let events = [
        AgentEvent::Started { native_session_id: "native".into(), model: "first".into() },
        AgentEvent::RateLimits { snapshot: crate::agent::RateLimitSnapshot { windows: Vec::new(), plan: None } },
        AgentEvent::AvailableCommands { commands: Vec::new() },
        AgentEvent::Delta { turn_id: turn("implicit"), item_id: "cmd".into(),
            stream: DeltaStream::CommandOutput, text: "出力\n\"".repeat(8_000) },
        item(ItemKind::Other { name: "tool_result".into() }, "出力\n\"".repeat(8_000)),
        usage(10),
        AgentEvent::TurnCompleted { turn_id: turn("implicit"), outcome: TurnOutcome::Completed },
        AgentEvent::TurnStarted { turn_id: turn("throw-away") },
        usage(100),
        AgentEvent::TurnReverted { before_turn_id: turn("throw-away"), native_session_id: Some("rewound".into()) },
        AgentEvent::Started { native_session_id: "fork-native".into(), model: "second".into() },
        AgentEvent::Title { title: "Saved title".into() },
        AgentEvent::TurnStarted { turn_id: turn("new") },
        AgentEvent::ReportedUsage { records: vec![crate::session::ReportedUsage {
            request: None, model: "reported".into(), usage: TokenUsage { input: 12, ..TokenUsage::default() },
            cost_usd: Some(serde_json::Number::from_f64(0.25).unwrap()), service_tier: Some("fast".into()),
        }] },
        usage(8),
        AgentEvent::TurnCompleted { turn_id: turn("new"), outcome: TurnOutcome::Completed },
    ];
    let meta = ThreadMeta {
        thread_id: id.into(), agent: "claude".into(), title: Some("Meta title".into()), parent: Some("parent".into()),
        side_session: false, account_profile: None, cwd: None, location: None, native_session_id: None, model: None,
    };
    for (index, event) in events.into_iter().enumerate().rev() {
        let record = |thread: &str| ThreadEvent {
            thread_id: ThreadId(thread.into()), seq: index as u64 + 1, at_ms: 100 + index as u64, event: event.clone(),
        };
        if index < 7 {
            crate::events::append(dir.path(), &record("parent")).unwrap();
        }
        if index >= 7 || inherited_by_fork(&event) {
            crate::events::append(dir.path(), &record(id)).unwrap();
            if index == 4 {
                crate::events::append(dir.path(), &record(id)).unwrap();
            }
        }
    }
    let full_parent = crate::events::load(dir.path(), "parent").unwrap();
    let full_child = crate::events::load(dir.path(), id).unwrap();
    let parent = UsageLog::load(&crate::events::log_path(dir.path(), "parent").unwrap(), false).unwrap();
    let child = UsageLog::load(&crate::events::log_path(dir.path(), id).unwrap(), true).unwrap();
    let inherited = inherited_prefix(&full_child, &full_parent);
    assert_eq!(inherited, 5);
    assert_eq!(child.prefix.inherited_from(&parent.prefix), inherited);
    let (full_session, full_usage) = from_events(id, Some(&meta), &full_child, inherited);
    let (session, usage) = child.replay(id, Some(&meta));
    assert_eq!(session.id, full_session.id);
    assert_eq!(session.title, full_session.title);
    assert_eq!(session.usage, full_session.usage);
    let compact = usage.after_prefix(inherited);
    assert!(compact.as_ref() == &full_usage);
    assert_eq!(compact.tokens().input, 8);
    assert_eq!(compact.breakdown("claude", None, &ModelPrefs::default(), None).total.cost, Some(0.25));
}

#[test]
fn usage_history_prices_mixed_claude_speeds_and_marks_missing_tiers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.jsonl");
    std::fs::write(&path, r#"
{"type":"user","timestamp":1795780800000,"message":{"role":"user","content":"one"}}
{"type":"assistant","timestamp":1795780800001,"requestId":"r1","message":{"id":"m1","model":"claude-test","usage":{"input_tokens":8,"speed":"standard","service_tier":"standard"},"content":[{"type":"text","text":"one"}]}}
{"type":"assistant","timestamp":1795780800002,"requestId":"r1","message":{"id":"m1","model":"claude-test","usage":{"input_tokens":10},"content":[{"type":"text","text":"one"}]}}
{"type":"user","timestamp":1795780800003,"message":{"role":"user","content":"two"}}
{"type":"assistant","timestamp":1795780800004,"requestId":"r2","message":{"id":"m2","model":"claude-test","usage":{"input_tokens":10,"speed":"fast","service_tier":"standard"},"content":[{"type":"text","text":"two"}]}}
{"type":"user","timestamp":1795780800005,"message":{"role":"user","content":"three"}}
{"type":"assistant","timestamp":1795780800006,"requestId":"r3","message":{"id":"m3","model":"claude-test","usage":{"input_tokens":10,"speed":null,"service_tier":null},"content":[{"type":"text","text":"three"}]}}
"#).unwrap();
    let now = 1_795_780_800_010;
    let agent = crate::scan::parsers::parse_jsonl(&path, "claude", now.into(), now.into()).unwrap();
    let session = crate::session::from_agent(&agent);
    let prefs = ModelPrefs::default();
    let rates: Rates = serde_json::from_value(json!({"claude-test": {
        "input_cost_per_token": 0.125, "output_cost_per_token": 0.25,
        "provider_specific_entry": {"fast": 2}
    }})).unwrap();
    let usage = ThreadUsage::from_session(&session);
    assert_eq!(usage.records.len(), 3);
    assert_eq!(usage.records[0].usage.input, 10);
    assert_eq!(usage.records[1].usage.input, 10);
    let quote = |index: usize, thread_tier| {
        usage.records[index].quote("claude", thread_tier, &prefs, Some(&rates)).unwrap()
    };
    assert_eq!(quote(0, Some("fast")), UsageQuote { usd: 1.25, source: PriceSource::Table });
    assert_eq!(quote(1, Some("standard")), UsageQuote { usd: 2.5, source: PriceSource::Table });
    assert_eq!(quote(2, Some("fast")), UsageQuote { usd: 2.5, source: PriceSource::TableThreadTier });
    assert_eq!(quote(2, None), UsageQuote { usd: 1.25, source: PriceSource::TableUnknownTier });

    // 保存履歴でも日別、モデル別、スレッドの見積もりが一致する。
    let mut events = Vec::new();
    let mut push = |event| events.push(ThreadEvent {
        thread_id: ThreadId("mixed".into()),
        seq: events.len() as u64 + 1,
        at_ms: now,
        event,
    });
    push(AgentEvent::Started { native_session_id: "mixed".into(), model: "claude-test".into() });
    for turn in &session.turns {
        let turn_id = turn.index.to_string();
        push(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
        if !turn.reported_usage.is_empty() {
            push(AgentEvent::ReportedUsage { records: turn.reported_usage.clone() });
        }
        push(AgentEvent::Usage { usage: turn.usage.clone().unwrap() });
        push(AgentEvent::TurnCompleted { turn_id, outcome: crate::agent::TurnOutcome::Completed });
    }
    let events = serde_json::from_slice::<Vec<ThreadEvent>>(&serde_json::to_vec(&events).unwrap()).unwrap();
    let (_, replayed) = from_events("mixed", None, &events, 0);
    let key = ThreadKey("mixed".into());
    let project = Project { key: "project".into(), name: "Project".into(), detail: None };
    let thread = || UsageThread {
        key: &key, provider: "claude", project: &project, title: "Mixed", tier: Some("fast"), usage: &replayed,
    };
    let (summary, reports, _) = collect_reports([thread()], now, |_| Some(0), &prefs, Some(&rates));
    let [report, _] = reports.unwrap();
    let breakdown = replayed.breakdown("claude", Some("fast"), &prefs, Some(&rates));
    assert_eq!(report.total.tokens.input, 30);
    assert_eq!(report.days[6].total, report.total);
    assert_eq!(report.total, summary.total);
    assert_eq!(report.total, breakdown.total);
    assert_eq!(report.total.cost, Some(6.25));
    assert_eq!(report.total.tier_note(), Some("スレッド区分で概算"));
}

#[test]
fn codex_prices_each_response_on_its_own_day_and_skips_repeated_snapshots() {
    let meta = ThreadMeta {
        thread_id: "t".into(), agent: "codex".into(), model: Some("a".into()),
        title: None, parent: None, side_session: false, account_profile: None,
        cwd: None, location: None, native_session_id: None,
    };
    let mut events = Vec::new();
    let mut push = |at_ms, event| events.push(ThreadEvent {
        thread_id: ThreadId("t".into()), seq: events.len() as u64 + 1, at_ms, event,
    });
    push(0, AgentEvent::TurnStarted { turn_id: "one".into() });
    let first = TokenUsage { input: 200_000, cached_input: 190_000, ..Default::default() };
    let second = TokenUsage { input: 300_000, cached_input: 290_000, ..Default::default() };
    for (at, usage) in [(1, &first), (86_400_001, &first), (86_400_002, &second)] {
        push(at, AgentEvent::Usage { usage: usage.clone() });
        push(at, AgentEvent::ReportedUsage { records: vec![crate::session::ReportedUsage {
            request: None, model: "a".into(), usage: usage.clone(), cost_usd: None, service_tier: None,
        }] });
    }
    push(86_400_003, AgentEvent::Started { native_session_id: "native".into(), model: "b".into() });
    push(86_400_004, AgentEvent::Usage { usage: second });
    let (session, history) = from_events("t", Some(&meta), &events, 0);
    assert_eq!(session.usage.input, 20_000);
    assert_eq!(session.usage.cached_input, 480_000);
    assert_eq!(history.tokens(), session.usage);
    assert_eq!(history.records.iter().map(|r| r.at_ms).collect::<Vec<_>>(), [1, 86_400_002]);
    assert_eq!(from_events("t", Some(&meta), &events, 3).1.tokens().cached_input, 290_000);
    let rates: Rates = serde_json::from_value(json!({"a": {
        "input_cost_per_token": 0.000008, "cache_read_input_token_cost": 0.0000004,
        "output_cost_per_token": 0.00004, "input_cost_per_token_above_272k_tokens": 0.000016,
        "cache_read_input_token_cost_above_272k_tokens": 0.0000008
    }})).unwrap();
    let mut replay = event_replay::EventReplay::new("t", &meta);
    replay.append(&events[..3]);
    assert_eq!(replay.usage().tokens().input, 10_000);
    replay.append(&events[3..]);
    assert!(history == replay.usage());
    for usage in [history, ThreadUsage::from_session(&session)] {
        let total = usage.breakdown("codex", None, &ModelPrefs::default(), Some(&rates)).total;
        assert!((total.cost.unwrap() - 0.548).abs() < 1e-10);
    }
}

#[test]
fn usage_reader_continues_growing_codex_logs_like_a_full_read() {
    use std::io::Write;
    use crate::agent::{ItemPhase, TurnOutcome};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.jsonl");
    let meta = ThreadMeta {
        thread_id: "t".into(), agent: "codex".into(), title: Some("題名".into()), parent: Some("parent".into()),
        side_session: false, account_profile: None, cwd: None, location: None, native_session_id: None, model: None,
    };
    let usage = |input| AgentEvent::Usage { usage: TokenUsage { input, ..TokenUsage::default() } };
    let hook = |phase| AgentEvent::Item {
        turn_id: "one".into(), item_id: "hook".into(), phase,
        kind: ItemKind::Hook { event: "PreToolUse".into(), label: Default::default(), status: crate::agent::HookStatus::Running, source: Default::default(), duration_ms: None }, text: "確認".into(),
        exit_code: None, outcome: None,
    };
    let output = |turn: &str, text: &str| AgentEvent::Delta {
        turn_id: turn.into(), item_id: "cmd".into(), stream: DeltaStream::CommandOutput, text: text.into(),
    };
    let start = |turn: &str| AgentEvent::TurnStarted { turn_id: turn.into() };
    let events = [
        AgentEvent::Started { native_session_id: "native".into(), model: "a".into() },
        start("one"), hook(ItemPhase::Started), output("one", "出力"), usage(10),
        output("one", "続き"), hook(ItemPhase::Completed), usage(20),
        AgentEvent::TurnCompleted { turn_id: "one".into(), outcome: TurnOutcome::Completed },
        start("two"), usage(30), AgentEvent::TurnReverted { before_turn_id: "two".into(), native_session_id: None },
        output("late", "開始の通知がないターン"), start("three"), usage(40),
        AgentEvent::Error { message: "失敗".into(), fatal: true },
    ];
    let line = |seq: usize, event: &AgentEvent| {
        let event = ThreadEvent { thread_id: ThreadId("t".into()), seq: seq as u64, at_ms: 100 + seq as u64, event: event.clone() };
        serde_json::to_string(&event).unwrap() + "\n"
    };
    let check = |reader: &mut UsageReader, resumed: bool| {
        assert_eq!(reader.tail.is_some(), resumed);
        let (session, usage) = reader.read(&path, "t", Some(&meta), true).unwrap();
        let full = UsageLog::load(&path, true).unwrap();
        assert_eq!(reader.prefix.0.len(), full.prefix.0.len());
        assert!(reader.prefix.0.iter().zip(full.prefix.0.iter()).all(|(a, b)| a.at_ms == b.at_ms && a.digest == b.digest));
        let (full_session, full_usage) = full.replay("t", Some(&meta));
        assert_eq!(session.id, full_session.id);
        assert_eq!(session.title, full_session.title);
        assert_eq!(session.model, full_session.model);
        assert_eq!(session.usage, full_session.usage);
        for inherited in [0, 6] {
            assert!(usage.after_prefix(inherited) == full_usage.after_prefix(inherited));
        }
        session.usage.input
    };
    let append = |text: &str| {
        std::fs::File::options().create(true).append(true).open(&path).unwrap().write_all(text.as_bytes()).unwrap();
    };
    let mut reader = UsageReader::default();
    for (index, event) in events.iter().enumerate() {
        // 書きかけの行、書き終えた行、同じ行の書き直しを順に読む。
        let line = line(index + 1, event);
        let half = line.len() / 2;
        let half = (half..).find(|&at| line.is_char_boundary(at)).unwrap();
        append(&line[..half]);
        check(&mut reader, index != 0);
        append(&line[half..]);
        check(&mut reader, true);
        append(&line);
    }
    assert_eq!(check(&mut reader, true), 70);
    assert!(reader.tail.as_ref().unwrap().replay.turns().iter().all(|turn| turn.items.is_empty()));

    // 順番が戻った記録は、並べ替えるために全体を読む。
    append(&line(3, &usage(5)));
    check(&mut reader, true);
    assert!(reader.tail.is_none());

    // 短くなった記録と、同じ長さで書き換えられた記録は続きから読まない。
    std::fs::write(&path, [line(1, &start("one")), line(2, &usage(7))].concat()).unwrap();
    assert_eq!(check(&mut reader, false), 7);
    std::fs::write(&path, line(1, &start("one"))).unwrap();
    assert_eq!(check(&mut reader, true), 0);
    std::fs::write(&path, line(1, &start("two"))).unwrap();
    append(&line(2, &usage(9)));
    assert_eq!(check(&mut reader, true), 9);
}
