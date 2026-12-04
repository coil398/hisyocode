use hisyocode_core::agent::{AgentEvent, ThreadEvent, UsageState};
use hisyocode_core::agent::location::Location;
use hisyocode_core::event_replay::ThreadMeta;
use hisyocode_core::model_prefs::{ModelPrefs, ModelPrice};
use hisyocode_core::session::TokenUsage;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::usage::{quote_usage, PriceSource, Rates};
use hisyocode_core::usage_history::{
    day_label, from_events, inherited_prefix, limit_display, merge_limit, AgyCache, LimitCache, ModelSummary,
    Project, ThreadUsage, UsageReport, UsageThread,
};

const NOW: u64 = 1_795_953_600_000;

#[test]
fn limit_cache_loads_rows_without_an_account_as_default() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".hisyocode");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("usage-limits.json"), r#"{
        "local": [{
            "location": {"type": "native"},
            "provider": "claude",
            "state": {
                "type": "known",
                "snapshot": {"windows": [{"label": "5h", "usedPercent": 20, "windowMinutes": 300}]},
                "at_ms": 123
            }
        }],
        "remotes": {}
    }"#).unwrap();

    let mut cache = LimitCache::load(home.path());
    assert_eq!(cache.local.len(), 1);
    assert_eq!(cache.local[0].account, None);
    assert!(matches!(cache.local[0].state, UsageState::Known { at_ms: 123, .. }));
    let mut work = cache.local[0].state.clone();
    let UsageState::Known { snapshot, at_ms } = &mut work else { unreachable!() };
    snapshot.windows[0].used_percent = 71.;
    *at_ms = 124;
    assert!(cache.merge(None, &Location::Native, "claude", Some("work"), &work));
    cache.save(home.path()).unwrap();

    let cache = LimitCache::load(home.path());
    assert_eq!(cache.local.len(), 2);
    assert!(matches!(cache.local[0].state, UsageState::Known { at_ms: 123, .. }));
    assert_eq!(cache.local[1].account.as_deref(), Some("work"));
    assert_eq!(cache.local[1].state, work);
}

#[test]
fn antigravity_parent_and_subagent_count_by_thread_day_and_model() {
    const PARENT: &str = "11111111-1111-4111-8111-111111111111";
    const CHILD: &str = "22222222-2222-4222-8222-222222222222";
    let home = tempfile::tempdir().unwrap();
    let brain = home.path().join(".gemini/antigravity-cli/brain");
    let path = |id: &str| brain.join(id).join(".system_generated/logs/transcript.jsonl");
    for (id, fixture) in [
        (PARENT, include_str!("fixtures/usage/agy-parent.jsonl")),
        (CHILD, include_str!("fixtures/usage/agy-child.jsonl")),
    ] {
        let file = path(id);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, fixture.trim_end()).unwrap();
    }
    let descriptors = brain.join(PARENT).join(".system_generated/subagents");
    std::fs::create_dir_all(&descriptors).unwrap();
    std::fs::write(descriptors.join(format!("{CHILD}.json")), serde_json::json!({
        "conversationId": CHILD,
        "subagentDescriptor": {"role": "Auditor"},
        "state": "SUBAGENT_STATE_DEAD"
    }).to_string()).unwrap();
    let key = ThreadKey("other:agy/h-parent".into());
    let project = project("ws", "Project");
    let table: Rates = serde_json::from_value(serde_json::json!({
        "gemini/gemini-fixture": {
            "input_cost_per_token": 0.0001, "output_cost_per_token": 0.0002,
            "cache_read_input_token_cost": 0.00001
        }
    })).unwrap();
    let mut prefs = ModelPrefs::default();
    prefs.prices.insert("agy-unpriced".into(), ModelPrice {
        input: "1000".into(), output: "2000".into(), cache_read: None, cache_write: None,
    });
    let mut cache = AgyCache::default();
    let read = |cache: &mut AgyCache| ThreadUsage {
        records: cache.read(home.path(), &Location::Native, PARENT),
        limits: None,
    };
    let usage = read(&mut cache);
    let report = UsageReport::collect(
        [source(&key, "agy", &project, &usage)], 2, NOW, |_| Some(0), &prefs, Some(&table),
    ).unwrap();
    assert_eq!(report.days[0].providers["agy"].tokens.input, 1200);
    assert_eq!(report.days[1].providers["agy"].tokens.input, 12700);
    assert_eq!(report.models.len(), 3);
    assert_eq!(report.models[&("agy".into(), "gemini-fixture".into())].cached(), 3480);
    assert_eq!(report.models[&("agy".into(), "agy-unpriced".into())].cost, None);
    assert_eq!(report.models[&("agy".into(), "不明".into())].tokens.output, 3);
    assert_eq!(report.threads[&key].1.tokens.output, 93);
    assert_cost(report.total.cost, 0.2408);

    let totals = usage.totals("agy", None, &prefs, Some(&table));
    let summary = ModelSummary::collect([source(&key, "agy", &project, &usage)], &prefs, Some(&table));
    assert_eq!(totals.tokens, report.total.tokens);
    assert_eq!(summary.total.tokens, report.total.tokens);
    assert_eq!(summary.total.cost, report.total.cost);
    assert_eq!(read(&mut cache).records.len(), 4);

    use std::io::Write;
    let mut child = std::fs::OpenOptions::new().append(true).open(path(CHILD)).unwrap();
    writeln!(child, r#"3,"type":"PLANNER_RESPONSE","created_at":"2026-11-29T00:06:00Z","model":"gemini-fixture","output_tokens":8}}"#).unwrap();
    assert_eq!(read(&mut cache).totals("agy", None, &prefs, Some(&table)).tokens.output, 101);
}

fn load_fixture(name: &str) -> (ThreadMeta, Vec<ThreadEvent>) {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/usage");
    let meta =
        serde_json::from_slice(&std::fs::read(base.join(format!("{name}.meta.json"))).unwrap())
            .unwrap();
    let lines = std::fs::read_to_string(base.join(format!("{name}.jsonl"))).unwrap();
    let events = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (meta, events)
}

fn rates() -> Rates {
    serde_json::from_str(include_str!("fixtures/usage/rates.json")).unwrap()
}

fn project(key: &str, name: &str) -> Project {
    Project {
        key: key.into(),
        name: name.into(),
        detail: None,
    }
}

fn source<'a>(
    key: &'a ThreadKey,
    provider: &'a str,
    project: &'a Project,
    usage: &'a ThreadUsage,
) -> UsageThread<'a> {
    UsageThread {
        key,
        provider,
        project,
        title: &key.0,
        tier: None,
        usage,
    }
}

fn assert_cost(actual: Option<f64>, expected: f64) {
    assert!(
        (actual.unwrap() - expected).abs() < 1e-9,
        "{actual:?} != {expected}"
    );
}

#[test]
fn aggregates_replayed_usage_by_day_provider_model_and_workspace() {
    let names = ["h-usage-codex", "h-usage-claude", "h-usage-opencode"];
    let usage = names.map(|name| {
        let (meta, events) = load_fixture(name);
        from_events(name, Some(&meta), &events, 0).1
    });
    let keys = names.map(|name| ThreadKey(name.into()));
    let northwind = project("workspace:1", "Northwind");
    let tools = project("/projects/tools", "Tools");
    let threads = || {
        [
            source(&keys[0], "codex", &northwind, &usage[0]),
            source(&keys[1], "claude", &northwind, &usage[1]),
            source(&keys[2], "opencode", &tools, &usage[2]),
        ]
    };
    let table = rates();
    let prefs = ModelPrefs::default();
    let week = UsageReport::collect(threads(), 7, NOW, |_| Some(0), &prefs, Some(&table)).unwrap();
    assert_eq!(week.days.len(), 7);
    assert_eq!(day_label(week.days[0].index), "11/23");
    assert_eq!(day_label(week.days[6].index), "11/29");
    assert_eq!(week.days[0].total.token_count(), 0);
    assert_eq!(week.days[4].providers.len(), 2);
    assert_eq!(week.days[4].providers["codex"].tokens.input, 100_000);
    assert_eq!(week.days[6].providers["codex"].tokens.input, 300_000);
    assert_eq!(week.total.tokens.input, 660_000);
    assert_eq!(week.total.cached(), 752_000);
    assert_eq!(week.total.tokens.output, 144_000);
    assert_eq!(week.total.token_count(), 1_556_000);
    assert_eq!(
        week.models[&("codex".into(), "gpt-fixture".into())]
            .tokens
            .input,
        100_000
    );
    assert_eq!(
        week.models[&("codex".into(), "gpt-fixture-next".into())]
            .tokens
            .input,
        300_000
    );
    assert_eq!(week.projects[&northwind].tokens.input, 630_000);
    assert_eq!(week.projects[&tools].tokens.input, 30_000);
    assert_eq!(week.threads[&keys[1]].1.tokens.output, 48_000);
    assert_cost(week.providers["claude"].cost, 2.313);
    assert_cost(week.total.cost, 5.511);
    assert!(week.total.estimated && week.total.unpriced);
    assert!(week.providers["opencode"].unpriced);
    assert_eq!(week.providers["opencode"].cost, None);
    assert!(!week.providers["opencode"].estimated);

    let month = UsageReport::collect(threads(), 30, NOW, |_| Some(0), &prefs, Some(&table)).unwrap();
    assert_eq!(month.days.len(), 30);
    assert_eq!(month.days[18].providers["codex"].tokens.input, 700_000);
    assert_eq!(month.providers["codex"].tokens.input, 1_100_000);
    assert_cost(month.total.cost, 7.561);
}

#[test]
fn marks_estimates_and_keeps_reported_cost_when_the_remainder_is_unpriced() {
    let (meta, events) = load_fixture("h-usage-claude");
    let (_, usage) = from_events(&meta.thread_id, Some(&meta), &events, 0);
    let key = ThreadKey(meta.thread_id.clone());
    let project = project("workspace:1", "Northwind");
    let mut prefs = ModelPrefs::default();
    let thread = || source(&key, "claude", &project, &usage);
    let reported = UsageReport::collect([thread()], 7, NOW, |_| Some(0), &prefs, None).unwrap();
    assert_cost(reported.total.cost, 2.1);
    assert!(!reported.total.estimated);
    assert!(reported.total.unpriced);

    prefs.prices.insert(
        "claude-fixture".into(),
        ModelPrice {
            input: "2".into(),
            output: "5".into(),
            cache_read: Some("0.2".into()),
            cache_write: Some("2.5".into()),
        },
    );
    let table = rates();
    let custom = UsageReport::collect([thread()], 7, NOW, |_| Some(0), &prefs, Some(&table)).unwrap();
    assert_cost(custom.total.cost, 0.957);
    assert!(custom.total.estimated);
    assert!(!custom.total.unpriced);

    let usage = TokenUsage {
        input: 100_000,
        ..TokenUsage::default()
    };
    let quote = |model, reported| quote_usage(Some(&table), model, &usage, None, &prefs, reported);
    assert_eq!(
        quote("claude-fixture", Some(900.)).unwrap().source,
        PriceSource::Custom
    );
    assert_eq!(
        quote("gpt-fixture", Some(0.)).unwrap().source,
        PriceSource::Reported
    );
    assert_eq!(
        quote("gpt-fixture", None).unwrap().source,
        PriceSource::Table
    );
    assert_eq!(quote("missing", None), None);
}

#[test]
fn uses_latest_limits_and_calculates_reset_with_an_injected_clock() {
    let (meta, events) = load_fixture("h-usage-codex");
    let (_, usage) = from_events(&meta.thread_id, Some(&meta), &events, 0);
    let mut state = UsageState::Unknown;
    merge_limit(&mut state, usage.limits.as_ref().unwrap());
    merge_limit(&mut state, &UsageState::Unknown);
    let UsageState::Known { snapshot, at_ms } = &state else {
        panic!("missing limits")
    };
    assert_eq!(snapshot.plan.as_deref(), Some("Plus"));
    let session = &snapshot.windows[0];
    let display = limit_display(session, NOW);
    assert_eq!(display.used_percent, 34.5);
    assert_eq!(display.percent, "34.5%");
    assert_eq!(display.reset.as_deref(), Some("あと 2 時間 27 分"));
    let weekly = &snapshot.windows[1];
    assert_eq!(limit_display(weekly, NOW).reset.as_deref(), Some("あと 2 日 14 時間"));
    assert_eq!(
        limit_display(session, session.resets_at_ms.unwrap() - 1).reset.as_deref(),
        Some("あと 1 分未満")
    );
    assert_eq!(
        limit_display(session, session.resets_at_ms.unwrap()).reset,
        None
    );
    let mut unavailable = session.clone();
    unavailable.resets_at_ms = None;
    assert_eq!(limit_display(&unavailable, NOW).reset, None);
    unavailable.resets_at_ms = Some(0);
    assert_eq!(limit_display(&unavailable, NOW).reset, None);

    let older = UsageState::Known {
        snapshot: snapshot.clone(),
        at_ms: at_ms - 1,
    };
    let latest = state.clone();
    merge_limit(&mut state, &older);
    assert_eq!(state, latest);

    let (meta, events) = load_fixture("h-usage-claude");
    let (_, usage) = from_events(&meta.thread_id, Some(&meta), &events, 0);
    let Some(UsageState::Known { snapshot, .. }) = usage.limits else {
        panic!("missing limits")
    };
    assert_eq!(limit_display(&snapshot.windows[0], NOW).percent, "88.0%");
    assert_eq!(limit_display(&snapshot.windows[1], NOW).percent, "51.0%");
}

#[test]
fn leaves_inherited_usage_out_of_the_fork_and_replays_a_revert() {
    let (meta, parent) = load_fixture("h-usage-codex");
    let mut fork: Vec<_> = parent
        .iter()
        .filter(|record| !matches!(record.event, AgentEvent::RateLimits { .. }))
        .cloned()
        .collect();
    fork.push(ThreadEvent {
        thread_id: fork[0].thread_id.clone(),
        seq: 100,
        at_ms: NOW - 10,
        event: AgentEvent::TurnReverted {
            before_turn_id: "new-model".into(),
            native_session_id: None,
        },
    });
    let inherited = inherited_prefix(&fork, &parent);
    assert_eq!(inherited, parent.len() - 1);
    let (_, copied) = from_events("fork", Some(&meta), &fork, inherited);
    assert!(copied.records.is_empty());
    let (_, reverted) = from_events("fork", Some(&meta), &fork, 0);
    let key = ThreadKey("fork".into());
    let project = project("workspace:1", "Northwind");
    let report = UsageReport::collect(
        [source(&key, "codex", &project, &reverted)],
        7,
        NOW,
        |_| Some(0),
        &ModelPrefs::default(),
        None,
    )
    .unwrap();
    assert_eq!(report.total.tokens.input, 100_000);
    assert!(!report
        .models
        .contains_key(&("codex".into(), "gpt-fixture-next".into())));
}

#[test]
fn conflicting_request_counts_keep_the_turn_total_and_use_reported_cost() {
    let (meta, mut events) = load_fixture("h-usage-claude");
    for event in &mut events {
        if let AgentEvent::ReportedUsage { records } = &mut event.event {
            records[0].usage.input = 500_000;
        }
    }
    let (session, usage) = from_events(&meta.thread_id, Some(&meta), &events, 0);
    let key = ThreadKey(meta.thread_id.clone());
    let project = project("workspace:1", "Northwind");
    let report = UsageReport::collect(
        [source(&key, "claude", &project, &usage)],
        7,
        NOW,
        |_| Some(0),
        &ModelPrefs::default(),
        Some(&rates()),
    )
    .unwrap();
    assert_eq!(report.total.tokens, session.usage);
    assert_cost(report.total.cost, 2.223);
    assert!(report.total.estimated);
    assert!(!report.total.unpriced);
}

#[test]
fn aggregates_and_labels_days_at_local_midnight() {
    let (meta, mut events) = load_fixture("h-usage-codex");
    let midnight_jst = 1_795_878_000_000; // 2026-11-29 00:00:00 +09:00
    for event in &mut events {
        event.at_ms = match event.seq {
            1..=4 => midnight_jst - 86_400_001,
            5..=8 => midnight_jst - 1,
            9..=12 => midnight_jst,
            _ => midnight_jst + 1,
        };
    }
    let (_, usage) = from_events(&meta.thread_id, Some(&meta), &events, 0);
    let key = ThreadKey(meta.thread_id.clone());
    let project = project("workspace:1", "Northwind");
    let collect = |now| {
        UsageReport::collect(
            [source(&key, "codex", &project, &usage)],
            2,
            now,
            |_| Some(9 * 3_600),
            &ModelPrefs::default(),
            None,
        )
        .unwrap()
    };

    let before = collect(midnight_jst - 1);
    assert_eq!(day_label(before.days[1].index), "11/28");
    assert_eq!(before.days[1].total.tokens.input, 100_000);
    assert_eq!(before.total.tokens.input, 800_000);

    let after = collect(midnight_jst);
    assert_eq!(day_label(after.days[0].index), "11/28");
    assert_eq!(day_label(after.days[1].index), "11/29");
    assert_eq!(after.days[0].total.tokens.input, 100_000);
    assert_eq!(after.days[1].total.tokens.input, 300_000);
    assert_eq!(after.total.tokens.input, 400_000);
}
