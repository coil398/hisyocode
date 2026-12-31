use super::*;
use hisyocode_core::agent::{RateLimitSnapshot, ThreadEvent};
use hisyocode_core::event_replay::ThreadMeta;

#[test]
fn claude_thread_limits_use_the_account_that_emitted_each_event() {
    use crate::live::LocalAgent;
    use hisyocode_core::agent::{AgentEvent, FakeAdapter, FakeRule, FakeScript, StartParams, ThreadId};
    use hisyocode_core::session::{PermissionMode, TurnStatus};

    let home = super::super::tests::temp_home("thread-limit-accounts");
    let mut script = FakeScript::new("account-limits");
    script.provider_id = Some("claude".into());
    for (text, percent) in [("default", 23.), ("work", 84.)] {
        let UsageState::Known { snapshot, .. } = known_limit(1, percent) else { unreachable!() };
        script.rules.push(FakeRule {
            text: text.into(), events: vec![AgentEvent::RateLimits { snapshot }],
        });
    }
    let mut root = RootView::new();
    root.term_base = Some(home.clone());
    root.live = LivePanel::new(Box::new(LocalAgent::new(vec![Arc::new(FakeAdapter::new(script))])));
    let supervisor = root.live.supervisor_handle().unwrap();
    let feed = supervisor.limit_events();
    let provider = ProviderId("claude".into());
    let mut threads = Vec::new();
    for (text, account) in [("default", None), ("work", Some("work"))] {
        let id = supervisor.start(&provider, StartParams {
            project: None,
            side_session: false,
            account_profile: account.map(str::to_owned), cwd: home.clone(),
            additional_folders: Vec::new(), model: None, permission_mode: PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: None, service_tier: None,
            fork_from_native_id: None, effort: None, location: Location::Native,
        }).unwrap();
        supervisor.send(&id, text).unwrap();
        let LimitEvent::Observed(limit) = feed.recv_timeout(Duration::from_secs(2)).unwrap() else {
            panic!("expected rate limits");
        };
        root.usage_page.limits.merge(None, &limit.location, "claude", limit.account.as_deref(), &limit.state);
        let mut session = super::super::tests::session(&id.0, text, TurnStatus::Completed);
        session.agent = AgentKind::Claude;
        threads.push(session);
    }
    root.list = RootView::with_sessions(threads).list;
    root.live.refresh();
    for (index, expected) in [(0, 23.), (1, 84.)] {
        root.list.select(index);
        let header = root.thread_header_data();
        assert_eq!(header.limits.unwrap().snapshot.windows[0].used_percent, expected);
        assert!(header.usage.unwrap().lines.iter().any(|line| line.contains(&format!("{expected:.1}% 使用"))));
    }

    // The saved thread must resolve the same account without a live ThreadInfo.
    let work = root.list.sessions.iter().find(|session| display_title(session) == "work").unwrap();
    let key = ThreadKey::of(work);
    let work_id = ThreadId(work.id.0.clone());
    event_replay::save_meta(&home, &ThreadMeta {
        side_session: false,
        account_profile: Some("work".into()), thread_id: work_id.0,
        agent: "claude".into(), cwd: None, location: Some(Location::Native),
        title: None, native_session_id: None, model: None, parent: None,
    }).unwrap();
    root.live.threads.clear();
    root.select_key(&key);
    assert_eq!(root.thread_header_data().limits.unwrap().snapshot.windows[0].used_percent, 84.);
    root.usage_page.limits.local.retain(|limit| limit.account.is_none());
    root.live.usage.retain(|(_, account, _)| account.is_none());
    assert!(root.thread_header_data().limits.is_none());
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn limits_tab_renders_one_card_for_each_claude_account(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, ThreadId};
    let home = super::super::tests::temp_home("usage-limit-accounts");
    for (id, account, percent) in [("h-work", Some("work"), 84.), ("h-default", None, 23.)] {
        let UsageState::Known { snapshot, .. } = known_limit(123, percent) else { unreachable!() };
        let meta = ThreadMeta {
            side_session: false,
            account_profile: account.map(str::to_owned), thread_id: id.into(),
            agent: "claude".into(), cwd: None, location: Some(Location::Native),
            title: None, native_session_id: None, model: None, parent: None,
        };
        event_replay::persist(&home, &ThreadEvent {
            thread_id: ThreadId(id.into()), seq: 1, at_ms: 123,
            event: AgentEvent::RateLimits { snapshot },
        }, None).unwrap();
        event_replay::save_meta(&home, &meta).unwrap();
    }
    let (local, _) = LocalUsageCache::default().load(Some(&home), |_, _| None);
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.usage_page.open = true;
        root.usage_page.tab = Tab::Limits;
        root.usage_page.busy = true;
        root.usage_page.merge_history_limits(&local.threads);
        root
    });
    cx.simulate_resize(size(px(1400.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let default = cx.debug_bounds("usage-limit-card:claude").unwrap();
    let work = cx.debug_bounds("usage-limit-card:claude:work").unwrap();
    assert!(default.right() <= work.left());
    assert!(default.contains(&cx.debug_bounds("limit-window-週間-23.0%").unwrap().center()));
    assert!(work.contains(&cx.debug_bounds("limit-window-週間-84.0%").unwrap().center()));
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn thread_info_usage_uses_the_selected_provider_and_location(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::TurnStatus;

    let (_tx, rx) = mpsc::channel();
    let (view, cx) = cx.add_window_view(|_, _| {
        let location = Location::Wsl { distro: "Ubuntu".into() };
        let mut row = super::super::tests::session("info-usage", "会話", TurnStatus::Completed);
        row.agent = AgentKind::Claude;
        row.location = Some(location.clone());
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.fill.prefs.thread_info.visible = false;
        let now = 1_800_000_000_000;
        root.sidebar.now_ms = now;
        root.usage_page.limits.merge(None, &Location::Native, "claude", None, &known_limit(now, 98.));
        let mut probe = LimitProbe::new(location, ProviderId("claude".into()), None);
        probe.result = Some(rx);
        root.usage_page.limit_probes.push(probe);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        let point = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(point, gpui::Modifiers::default());
        draw(cx);
    };
    cx.simulate_resize(size(px(1800.), px(760.)));
    draw(cx);
    click(cx, "thread-info");
    assert!(cx.debug_bounds("thread-info-popover").is_some());
    assert!(cx.debug_bounds("thread-info-usage").is_none());
    assert!(cx.debug_bounds("limit-spinner").is_none());

    view.update(cx, |root, cx| {
        let now = root.sidebar.now_ms;
        let cached = UsageState::Known {
            snapshot: RateLimitSnapshot {
                plan: Some("Max".into()),
                windows: vec![
                    RateWindow {
                        label: "5h".into(), used_percent: 32., window_minutes: Some(300),
                        resets_at_ms: Some(now + 22 * 60_000),
                    },
                    RateWindow {
                        label: "7d".into(), used_percent: 13., window_minutes: Some(10_080),
                        resets_at_ms: Some(now + 3 * 24 * 60 * 60_000),
                    },
                ],
            },
            at_ms: now - 4 * 60_000,
        };
        let location = Location::Wsl { distro: "ubuntu".into() };
        root.usage_page.limits.merge(None, &location, "claude", None, &cached);
        cx.notify();
    });
    draw(cx);
    let panel = cx.debug_bounds("thread-info-popover").unwrap();
    for selector in ["thread-info-usage", "limit-window-5 時間-32.0%", "limit-window-週間-13.0%",
        "limit-age-4 分前", "limit-reset", "limit-spinner"]
    {
        assert!(panel.contains(&cx.debug_bounds(selector).unwrap().center()), "{selector}");
    }
    assert!(cx.debug_bounds("limit-window-週間-98.0%").is_none());
    click(cx, "thread-info-toggle-visible");
    cx.simulate_keystrokes("escape");
    draw(cx);
    let float = cx.debug_bounds("thread-info-float-card").unwrap();
    assert!(float.contains(&cx.debug_bounds("thread-info-usage").unwrap().center()));

    click(cx, "thread-info");
    click(cx, "thread-info-items");
    click(cx, "thread-info-toggle-usage");
    assert!(cx.debug_bounds("thread-info-float-card").unwrap().size.height < float.size.height);
    view.read_with(cx, |root, _| {
        assert!(root.fill.prefs.thread_info.hidden.contains(&super::super::ThreadInfoItem::Usage));
    });
    let panel = cx.debug_bounds("thread-info-popover").unwrap();
    assert!(panel.contains(&cx.debug_bounds("thread-info-usage").unwrap().center()));
}

#[gpui::test]
fn settings_usage_renders_antigravity_counts_and_omits_empty_models(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, ThreadId};

    let home = super::super::tests::temp_home("settings-usage");
    let id = "h-settings-agy";
    let native_id = "11111111-1111-4111-8111-111111111111";
    let agy = home.join(".gemini/antigravity-cli/brain").join(native_id).join(".system_generated/logs");
    std::fs::create_dir_all(&agy).unwrap();
    std::fs::write(agy.join("transcript.jsonl"), include_str!("../../../../../core/tests/fixtures/usage/agy-parent.jsonl")).unwrap();
    event_replay::save_meta(&home, &ThreadMeta {
        side_session: false,
        account_profile: None,
        thread_id: id.into(), agent: "agy".into(), cwd: None,
        location: Some(Location::Native), title: Some("Antigravity".into()),
        native_session_id: Some(native_id.into()), model: None, parent: None,
    }).unwrap();
    event_replay::append(&home, &ThreadEvent {
        thread_id: ThreadId(id.into()),
        seq: 1, at_ms: 1_795_950_000_000,
        event: AgentEvent::Started { native_session_id: native_id.into(), model: "unused".into() },
    }).unwrap();

    let sessions = crate::session_list::load_owned(&home, None).sessions;
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(sessions);
        root.term_base = Some(home.clone());
        root.desktop_services = true;
        root.list.select(0);
        root.settings.open = true;
        root.settings.select_page(crate::settings::Page::Data);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear());

    assert!(cx.debug_bounds("settings-usage-summary").is_some());
    view.read_with(cx, |root, _| {
        assert_eq!(root.usage_by_model_text(), concat!(
            "モデル別\n",
            "agy-unpriced · 入力 12.0k · キャッシュ 320 · 出力 10\n",
            "gemini-fixture · 入力 1.2k · キャッシュ 3.0k · 出力 60\n",
            "合計 · 入力 13.2k · キャッシュ 3.3k · 出力 70",
        ));
        let key = root.selected_key().unwrap();
        assert_eq!(root.refresh.usage_for(&key).map(|usage| &usage.total.tokens), Some(&TokenUsage {
            input: 13_200, cached_input: 3320, output: 70, ..TokenUsage::default()
        }));
    });
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn limit_rows_keep_the_latest_snapshot_per_provider_and_location() {
    let mut meta: ThreadMeta = serde_json::from_str(include_str!(
        "../../../../../core/tests/fixtures/usage/h-usage-codex.meta.json"
    )).unwrap();
    let records: Vec<ThreadEvent> = include_str!("../../../../../core/tests/fixtures/usage/h-usage-codex.jsonl")
        .lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let ubuntu = Location::Wsl { distro: "Ubuntu".into() };
    let debian = Location::Wsl { distro: "Debian".into() };
    let mut page = UsagePage::default();
    let mut local = LocalUsage::default();
    for (id, location, at, percent) in [
        ("native", None, 8, 20.),
        ("ubuntu-new", Some(ubuntu.clone()), 9, 60.),
        ("ubuntu-old", Some(Location::Wsl { distro: "ubuntu".into() }), 2, 45.),
    ] {
        meta.location = location;
        let mut records = records.clone();
        for record in &mut records {
            if let hisyocode_core::agent::AgentEvent::RateLimits { snapshot } = &mut record.event {
                record.at_ms = at;
                snapshot.windows[0].used_percent = percent;
            }
        }
        let (session, usage) = usage_history::from_events(id, Some(&meta), &records, 0);
        local.threads.push(Source::from_session(&session, ThreadKey(id.into()), Arc::new(usage), None));
    }
    let cached = known_limit(4, 31.);
    page.limits.merge(None, &ubuntu, "codex", None, &cached);
    page.limits.merge(None, &debian, "claude", None, &UsageState::Unknown);
    page.limits.merge(Some("remote"), &Location::Native, "codex", None, &cached);
    page.merge_history_limits(&local.threads);
    // A failed live probe retains the latest known limit.
    page.limits.merge(None, &ubuntu, "codex", None, &UsageState::Unknown);
    let rows: Vec<_> = page.limits.local.iter().map(|limit| {
        let measured = match &limit.state {
            UsageState::Known { snapshot, at_ms } => Some((*at_ms, snapshot.windows[0].used_percent)),
            UsageState::Unknown => None,
        };
        (&limit.location, limit.provider.as_str(), measured)
    }).collect();
    assert_eq!(rows, [
        (&ubuntu, "codex", Some((9, 60.))),
        (&debian, "claude", None),
        (&Location::Native, "codex", Some((8, 20.))),
    ]);
    assert_eq!(page.limits.remotes["remote"][0].state, cached);
    let probed = known_limit(10, 72.);
    assert!(page.limits.merge(None, &ubuntu, "codex", None, &probed));
    assert_eq!(page.limits.local[0].state, probed);
}

#[test]
fn account_usage_tooltips_use_the_selected_account() {
    let mut root = RootView::new();
    let now = root.sidebar.now_ms;
    for (account, percent) in [(None, 23.), (Some("work"), 84.)] {
        let state = known_limit(now, percent);
        root.usage_page.limits.merge(None, &Location::Native, "claude", account, &state);
    }

    let default = root.account_usage_tooltip("claude", None);
    assert!(default.contains("23.0% 使用"), "{default}");
    let work = root.account_usage_tooltip("claude", Some("work"));
    assert!(work.contains("84.0% 使用"), "{work}");
    assert_eq!(root.account_usage_tooltip("claude", Some("other")), "使用量はまだ届いていません");
}

#[test]
fn default_and_added_accounts_get_their_own_probe_and_card_value() {
    let codex = ProviderId("codex".into());
    let accounts = vec![(
        Location::Native,
        codex.clone(),
        AccountNames { labels: BTreeMap::new(), names: vec!["work".into()] },
    )];
    let mut probes = vec![LimitProbe::new(Location::Native, codex.clone(), Some("gone".into()))];
    sync_limit_probes(&mut probes, &[Location::Native], &[codex.clone()], &accounts);
    let found: Vec<_> = probes.iter().map(|probe| probe.account.as_deref()).collect();
    assert_eq!(found, [None, Some("work")]);
    let mut cache = LimitCache::default();
    let start = Instant::now();
    for (probe, used) in probes.iter_mut().zip([10., 70.]) {
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Some(known_limit(5, used)))).unwrap();
        probe.start(start, LIMIT_VISIBLE_INTERVAL, |_, _, _| rx);
        let state = probe.finish(start).unwrap().unwrap();
        cache.merge(None, &probe.location, probe.provider.as_str(), probe.account.as_deref(), &state);
    }
    assert_eq!(cache.local.len(), 2);
    assert_eq!(cache.local.iter().find(|limit| limit.account.is_none()).unwrap().state, known_limit(5, 10.));
    assert_eq!(cache.local.iter().find(|limit| limit.account.as_deref() == Some("work")).unwrap().state, known_limit(5, 70.));
}

#[test]
fn removed_accounts_and_signed_out_results_drop_only_their_own_value() {
    let codex = ProviderId("codex".into());
    let mut cache = LimitCache::default();
    let wsl = Location::Wsl { distro: "Ubuntu".into() };
    for (location, account) in [(Location::Native, None), (Location::Native, Some("work")), (Location::Native, Some("gone")), (wsl.clone(), Some("gone"))] {
        cache.merge(None, &location, "codex", account, &known_limit(5, 10.));
    }
    let accounts = vec![(
        Location::Native, codex.clone(),
        AccountNames { labels: BTreeMap::new(), names: vec!["work".into()] },
    )];
    assert!(drop_removed_account_limits(&mut cache, &accounts));
    let left: Vec<_> = cache.local.iter().map(|limit| (limit.location.clone(), limit.account.clone())).collect();
    assert_eq!(left, [(Location::Native, None), (Location::Native, Some("work".into())), (wsl, Some("gone".into()))]);
    let mut probe = LimitProbe::new(Location::Native, codex, Some("work".into()));
    let (tx, rx) = mpsc::channel();
    tx.send(Err("rate_probe_failed")).unwrap();
    probe.start(Instant::now(), LIMIT_VISIBLE_INTERVAL, |_, _, _| rx);
    assert_eq!(probe.finish(Instant::now()), None);
    assert_eq!(cache.local.len(), 3);
    let (tx, rx) = mpsc::channel();
    tx.send(Ok(None)).unwrap();
    probe.last_started = None;
    probe.start(Instant::now(), LIMIT_VISIBLE_INTERVAL, |_, _, _| rx);
    assert_eq!(probe.finish(Instant::now()), Some(None));
    assert!(cache.remove_local(&probe.location, probe.provider.as_str(), probe.account.as_deref()));
    assert_eq!(cache.local.len(), 2);
}

#[test]
fn local_history_does_not_restore_probed_providers() {
    let mut page = UsagePage { limit_providers: vec![ProviderId("codex".into()), ProviderId("agy".into())], ..Default::default() };
    let source = |provider: &str, remote: Option<&str>| {
        Source {
            key: ThreadKey("k".into()), title: String::new(), provider: provider.into(), tier: None, cwd: None,
            location: Location::Native, remote: remote.map(str::to_owned), account: None,
            usage: Arc::new(ThreadUsage { records: Vec::new(), limits: Some(known_limit(5, 10.)) }), agy: None,
        }
    };
    page.merge_history_limits(&[source("codex", None), source("antigravity", None), source("opencode", None), source("codex", Some("pc"))]);
    let local: Vec<_> = page.limits.local.iter().map(|limit| limit.provider.as_str().to_owned()).collect();
    assert_eq!(local, ["opencode"]);
    assert_eq!(page.limits.remotes["pc"].len(), 1);
}

fn known_limit(at_ms: u64, used_percent: f32) -> UsageState {
    UsageState::Known {
        at_ms,
        snapshot: RateLimitSnapshot {
            plan: Some("Plus".into()),
            windows: vec![RateWindow {
                label: "Weekly".into(),
                used_percent,
                window_minutes: Some(10_080),
                resets_at_ms: None,
            }],
        },
    }
}

#[test]
fn limit_probes_use_visible_and_background_cadence_per_key() {
    let start = Instant::now();
    let mut native = LimitProbe::new(Location::Native, ProviderId("agy".into()), None);
    let mut wsl = LimitProbe::new(Location::Wsl { distro: "Ubuntu".into() }, ProviderId("agy".into()), None);
    let (native_tx, native_rx) = mpsc::channel();
    let (wsl_tx, wsl_rx) = mpsc::channel();
    native.start(start, LIMIT_BACKGROUND_INTERVAL, |_, _, _| native_rx);
    wsl.start(start, LIMIT_BACKGROUND_INTERVAL, |_, _, _| wsl_rx);
    assert!(wsl.matches(&Location::Wsl { distro: "ubuntu".into() }, &ProviderId("agy".into()), None));
    let value = known_limit(9, 35.);
    native_tx.send(Ok(Some(value.clone()))).unwrap();
    assert_eq!(native.finish(start + Duration::from_secs(1)), Some(Some(value)));
    assert_eq!(wsl.finish(start + Duration::from_secs(1)), None);
    native.start(start + LIMIT_BACKGROUND_INTERVAL - Duration::from_secs(1), LIMIT_BACKGROUND_INTERVAL,
        |_, _, _| panic!("too early in background"));
    native.start(start + LIMIT_VISIBLE_INTERVAL - Duration::from_secs(1), LIMIT_VISIBLE_INTERVAL,
        |_, _, _| panic!("too early while visible"));
    let (_next_tx, next_rx) = mpsc::channel();
    native.start(start + LIMIT_VISIBLE_INTERVAL, LIMIT_VISIBLE_INTERVAL, |_, _, _| next_rx);
    assert_eq!(native.last_started, Some(start + LIMIT_VISIBLE_INTERVAL));
    wsl.start(start + LIMIT_BACKGROUND_INTERVAL, LIMIT_BACKGROUND_INTERVAL, |_, _, _| panic!("probe still running"));
    wsl_tx.send(Ok(None)).unwrap();
    assert_eq!(wsl.finish(start + LIMIT_BACKGROUND_INTERVAL), Some(None));
    let (_next_tx, next_rx) = mpsc::channel();
    wsl.start(start + LIMIT_BACKGROUND_INTERVAL, LIMIT_BACKGROUND_INTERVAL, |_, _, _| next_rx);
    assert_eq!(wsl.last_started, Some(start + LIMIT_BACKGROUND_INTERVAL));
}

#[test]
fn visible_limit_refresh_uses_data_age_and_refreshes_stale_agy() {
    let now = 1_800_000_000_000;
    let visible = LIMIT_VISIBLE_INTERVAL;
    let fresh = known_limit(now - 30_000, 20.);
    let stale = known_limit(now - 60 * 60_000, 30.);
    assert!(!limit_refresh_due(Some(&fresh), now, visible));
    assert!(limit_refresh_due(Some(&stale), now, visible));

    let mut agy = LimitProbe::new(Location::Native, ProviderId("agy".into()), None);
    let (tx, rx) = mpsc::channel();
    if limit_refresh_due(Some(&stale), now, visible) {
        agy.start(Instant::now(), visible, |_, _, _| rx);
    }
    assert!(agy.result.is_some());
    tx.send(Ok(Some(known_limit(now, 31.)))).unwrap();
    assert!(agy.finish(Instant::now()).is_some());

    let mut codex = LimitProbe::new(Location::Native, ProviderId("codex".into()), None);
    if limit_refresh_due(Some(&fresh), now, visible) {
        codex.start(Instant::now(), visible, |_, _, _| panic!("fresh data must not trigger a probe"));
    }
    assert!(codex.result.is_none());
}

#[test]
fn limits_refresh_after_window_reset_before_background_interval() {
    let fetched_at = 1_800_000_000_000;
    let reset_at = fetched_at + LIMIT_TURN_INTERVAL.as_millis() as u64 + 1;
    let mut state = known_limit(fetched_at, 90.);
    let UsageState::Known { snapshot, .. } = &mut state else { unreachable!() };
    snapshot.windows[0].resets_at_ms = Some(reset_at);
    let now = reset_at + 1;
    assert!(limit_reset_passed(Some(&state), now));
    assert!(limit_refresh_due(Some(&state), now, LIMIT_BACKGROUND_INTERVAL));

    let mut probe = LimitProbe::new(Location::Native, ProviderId("codex".into()), None);
    let start = Instant::now();
    let (tx, rx) = mpsc::channel();
    let mut rx = Some(rx);
    start_stale_limit_probes(std::iter::once(&mut probe), &[
        LocatedLimit { location: Location::Native, provider: ProviderId("codex".into()), account: None, state: state.clone() }
    ], start, now, LIMIT_BACKGROUND_INTERVAL, |_, _, _| rx.take().unwrap());
    assert_eq!(probe.last_started, Some(start));
    tx.send(Ok(Some(known_limit(now, 10.)))).unwrap();
    assert!(probe.finish(start + Duration::from_millis(1)).is_some());
    assert!(!limit_reset_passed(Some(&known_limit(now, 10.)), now + 1));
    assert!(!limit_refresh_due(Some(&known_limit(now, 10.)), now + 1, LIMIT_BACKGROUND_INTERVAL));
}

#[test]
fn turn_refresh_shares_in_flight_dedupe_and_has_a_cooldown() {
    let start = Instant::now();
    let mut probe = LimitProbe::new(Location::Native, ProviderId("codex".into()), None);
    let (tx, rx) = mpsc::channel();
    probe.start(start, LIMIT_BACKGROUND_INTERVAL, |_, _, _| rx);
    probe.turn_pending = true;
    let due = start + LIMIT_TURN_INTERVAL;
    probe.start(due, LIMIT_BACKGROUND_INTERVAL, |_, _, _| panic!("probe still running"));
    tx.send(Ok(None)).unwrap();
    probe.finish(due - Duration::from_secs(1));
    probe.start(due - Duration::from_secs(1), LIMIT_BACKGROUND_INTERVAL, |_, _, _| panic!("turn cooldown"));
    let (tx, rx) = mpsc::channel();
    probe.start(due, LIMIT_BACKGROUND_INTERVAL, |_, _, _| rx);
    assert!(!probe.turn_pending);
    assert_eq!(probe.last_started, Some(due));
    tx.send(Err("rate_probe_failed")).unwrap();
    assert_eq!(probe.finish(due), None);
    assert!(probe.failed(due));
    assert!(!probe.failed(due + LIMIT_ERROR_DURATION));
}

#[gpui::test]
fn unfocused_usage_page_leaves_limit_probes_stopped(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_path_buf());
        root.desktop_services = true;
        root.live.locations = vec![Location::Native];
        root.usage_page.open = true;
        root.usage_page.tab = Tab::Limits;
        root.usage_page.limit_cache_loaded = true;
        root.usage_page.limit_providers = vec![ProviderId("codex".into())];
        root
    });
    view.update(cx, |root, cx| {
        root.refresh_limits(false, cx);
        let probe = root.usage_page.limit_probes.first().unwrap();
        assert!(probe.last_started.is_none() && probe.result.is_none());
    });
}

#[gpui::test]
fn refresh_limits_imports_supervisor_providers_after_startup(cx: &mut gpui::TestAppContext) {
    use crate::live::LocalAgent;
    use hisyocode_core::agent::{FakeAdapter, FakeScript};
    let home = tempfile::tempdir().unwrap();
    let mut script = FakeScript::new("late-limit-provider");
    script.provider_id = Some("codex".into());
    let view = cx.new(|_| {
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_path_buf());
        root.desktop_services = true;
        root.live = LivePanel::new(Box::new(LocalAgent::new(vec![Arc::new(FakeAdapter::new(script))])));
        root.live.locations = vec![Location::Native];
        root.usage_page.limit_cache_loaded = true;
        root
    });
    view.update(cx, |root, cx| {
        assert!(root.usage_page.limit_providers.is_empty());
        root.refresh_limits(false, cx);
        assert_eq!(root.usage_page.limit_providers, [ProviderId("codex".into())]);
        assert_eq!(root.usage_page.limit_probes.len(), 1);
    });
}

#[gpui::test]
fn usage_report_accepts_completion_during_revision_changes_and_throttles(cx: &mut gpui::TestAppContext) {
    let view = cx.new(|_| {
        let mut root = RootView::new();
        root.usage_page.open = true;
        root.sidebar.now_ms = 1_795_780_800_010;
        root
    });
    view.update(cx, |root, cx| {
        root.refresh_usage_report(None, cx);
        assert!(root.usage_page.busy);
        root.refresh.revision += 1;
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert!(root.today_usage().is_some());
        assert_eq!(root.usage_page.data_revision, 1);
        assert_eq!(root.usage_page.next_refresh, Some(cx.background_executor().now() + Duration::from_secs(4)));
        let first_job = root.usage_page.report_job;
        root.refresh.revision += 1;
        root.refresh_usage_report(None, cx);
        assert_eq!(root.usage_page.report_job, first_job);
        assert!(!root.usage_page.busy);
        root.usage_page.next_refresh = None;
        root.refresh_usage_report(None, cx);
        assert!(root.usage_page.busy);
        assert!(root.usage_page.report_job > first_job);
        assert!(!root.usage_page.finish_report(first_job, None, LocalUsageCache::default(), Instant::now()));
        root.refresh.revision += 1;
        // A second explicit refresh during the job remains due after it completes.
        root.usage_page.next_refresh = None;
    });
    cx.run_until_parked();
    view.update(cx, |root, _| {
        assert!(root.today_usage().is_some());
        assert!(!root.usage_page.busy);
        assert!(root.usage_page.next_refresh.is_none());
    });
    view.update(cx, |root, cx| {
        root.usage_page.open = false;
        root.refresh_usage_report(None, cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert_eq!(root.usage_page.next_refresh, Some(cx.background_executor().now() + Duration::from_secs(10)));
    });
}

#[gpui::test]
fn a_failed_account_read_keeps_the_account_names(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let profiles = home.path().join(".hisyocode/codex-profiles");
    std::fs::create_dir_all(profiles.join("work")).unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::new();
        root.live.locations = vec![Location::Native];
        root.usage_page.open = true;
        root
    });
    let read = |cx: &mut gpui::TestAppContext| {
        view.update(cx, |root, cx| {
            root.usage_page.next_refresh = None;
            root.refresh_usage_report(Some(home.path().to_owned()), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| root.usage_page.limit_accounts.iter()
            .find(|(_, provider, _)| provider.as_str() == "codex").map(|(_, _, names)| names.names.clone()))
    };
    assert_eq!(read(cx), Some(vec!["work".to_owned()]));
    std::fs::remove_dir_all(&profiles).unwrap();
    std::fs::write(&profiles, "").unwrap();
    assert_eq!(read(cx), Some(vec!["work".to_owned()]));
    std::fs::remove_file(&profiles).unwrap();
    assert_eq!(read(cx), Some(Vec::new()));
}

#[cfg(unix)]
#[test]
fn an_unreadable_log_keeps_the_usage_already_read() {
    use std::os::unix::fs::PermissionsExt;
    use hisyocode_core::agent::{AgentEvent, ThreadEvent, ThreadId};
    let home = tempfile::tempdir().unwrap();
    event_replay::save_meta(home.path(), &ThreadMeta {
        thread_id: "one".into(), agent: "codex".into(), title: Some("one".into()), side_session: false,
        account_profile: None, cwd: None, location: None, native_session_id: None, model: None, parent: None,
    }).unwrap();
    event_replay::append(home.path(), &ThreadEvent {
        thread_id: ThreadId("one".into()), seq: 1, at_ms: 100,
        event: AgentEvent::Usage { usage: TokenUsage { input: 10, ..TokenUsage::default() } },
    }).unwrap();
    let mut cache = LocalUsageCache::default();
    let (before, _) = cache.load(Some(home.path()), |_, _| None);
    assert_eq!(before.threads.len(), 1);
    let path = events::log_path(home.path(), "one").unwrap();
    let mut log = std::fs::read(&path).unwrap();
    log.push(b'\n');
    std::fs::write(&path, log).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let (after, reads) = cache.load(Some(home.path()), |_, _| None);
    assert_eq!(reads, 1);
    assert!(after == before);
}

#[test]
fn usage_cache_reloads_only_changed_logs_and_updates_both_forks() {
    use hisyocode_core::agent::{AgentEvent, DeltaStream, ThreadEvent, ThreadId};
    let home = tempfile::tempdir().unwrap();
    let history = |id: &str, seq, event| ThreadEvent {
        thread_id: ThreadId(id.into()), seq, at_ms: seq * 100, event,
    };
    let delta = |text: &str| AgentEvent::Delta {
        turn_id: "legacy-turn".into(), item_id: "cmd".into(),
        stream: DeltaStream::CommandOutput, text: text.into(),
    };
    let usage = |input| AgentEvent::Usage { usage: TokenUsage { input, ..TokenUsage::default() } };
    for id in ["child-a", "child-b", "parent", "unchanged"] {
        event_replay::save_meta(home.path(), &ThreadMeta {
            thread_id: id.into(), agent: "codex".into(), title: Some(id.into()),
            parent: id.starts_with("child").then(|| "parent".into()),
            side_session: false, account_profile: None, cwd: None, location: None,
            native_session_id: None, model: None,
        }).unwrap();
        for event in [history(id, 1, delta("copied")), history(id, 2, usage(10))] {
            event_replay::append(home.path(), &event).unwrap();
        }
    }
    let mut cache = LocalUsageCache::default();
    let (first, reads) = cache.load(Some(home.path()), |_, _| None);
    assert_eq!(reads, 4);
    let tokens = |local: &LocalUsage, title: &str| {
        local.threads.iter().find(|source| source.title == title).unwrap().usage.tokens().input
    };
    assert_eq!(tokens(&first, "child-a"), 0);
    assert_eq!(tokens(&first, "child-b"), 0);
    assert_eq!(cache.load(Some(home.path()), |_, _| None).1, 0);

    event_replay::append(home.path(), &history("child-a", 3, usage(15))).unwrap();
    let (updated, reads) = cache.load(Some(home.path()), |_, _| None);
    assert_eq!(reads, 1);
    assert_eq!(tokens(&updated, "child-a"), 15);
    assert_eq!(tokens(&updated, "child-b"), 0);
    assert!(Arc::ptr_eq(&first.threads[3].usage, &updated.threads[3].usage));

    let mut meta = event_replay::load_meta(home.path(), "unchanged").unwrap();
    meta.title = Some("new title".into());
    event_replay::save_meta(home.path(), &meta).unwrap();
    let (updated, reads) = cache.load(Some(home.path()), |_, _| None);
    assert_eq!(reads, 1);
    assert_eq!(tokens(&updated, "new title"), 10);

    let parent_log = events::log_path(home.path(), "parent").unwrap();
    let modified = std::fs::metadata(&parent_log).unwrap().modified().unwrap();
    let replacement = parent_log.with_extension("replacement");
    let original = std::fs::read_to_string(&parent_log).unwrap();
    let changed = original.replace("copied", "edited");
    assert_ne!(changed, original);
    std::fs::write(&replacement, changed).unwrap();
    std::fs::File::options().write(true).open(&replacement).unwrap().set_modified(modified).unwrap();
    std::fs::rename(replacement, parent_log).unwrap();
    let (updated, reads) = cache.load(Some(home.path()), |_, _| None);
    assert_eq!(reads, 1);
    assert_eq!(tokens(&updated, "child-a"), 15);
    assert_eq!(tokens(&updated, "child-b"), 10);

    std::fs::remove_file(events::log_path(home.path(), "unchanged").unwrap()).unwrap();
    std::fs::remove_file(events::log_path(home.path(), "parent").unwrap()).unwrap();
    event_replay::append(home.path(), &history("new", 1, delta("new"))).unwrap();
    let (updated, reads) = cache.load(Some(home.path()), |_, _| None);
    assert_eq!(reads, 1);
    assert!(!cache.threads.contains_key("unchanged"));
    assert!(!cache.threads.contains_key("parent"));
    assert!(cache.threads.contains_key("new"));
    assert_eq!(tokens(&updated, "child-b"), 10);
}

#[test]
fn local_usage_cache_keeps_completed_opencode_usage_and_model_for_report_inputs() {
    use hisyocode_core::agent::{AgentEvent, ThreadId, TurnOutcome};
    let home = tempfile::tempdir().unwrap();
    event_replay::save_meta(home.path(), &ThreadMeta {
        thread_id: "opencode-local".into(), agent: "opencode".into(), title: Some("OpenCode".into()),
        side_session: false, account_profile: None, cwd: None, location: Some(Location::Native),
        native_session_id: Some("native-opencode-id".into()), model: None, parent: None,
    }).unwrap();
    for (seq, event) in [
        (1, AgentEvent::Started { native_session_id: "native-opencode-id".into(), model: "openai/gpt-4.1".into() }),
        (2, AgentEvent::TurnStarted { turn_id: "turn-1".into() }),
        (3, AgentEvent::Usage { usage: TokenUsage { input: 987, ..TokenUsage::default() } }),
        (4, AgentEvent::TurnCompleted { turn_id: "turn-1".into(), outcome: TurnOutcome::Completed }),
    ] {
        event_replay::append(home.path(), &ThreadEvent {
            thread_id: ThreadId("opencode-local".into()), seq, at_ms: seq * 100, event,
        }).unwrap();
    }

    let mut cache = LocalUsageCache::default();
    let (local, reads) = cache.load(Some(home.path()), |_, _| None);
    assert_eq!(reads, 1);
    let source = &local.threads[0];
    let (usage, model) = cache.opencode_usage().remove(&source.key).unwrap();
    assert_eq!(usage.input, 987);
    assert_eq!(model.model.as_deref(), Some("openai/gpt-4.1"));
    assert_eq!(cache.load(Some(home.path()), |_, _| None).1, 0);
}

#[test]
fn newly_added_child_forces_a_warm_parent_to_rebuild_its_prefix() {
    use hisyocode_core::agent::{AgentEvent, DeltaStream, ThreadEvent, ThreadId};
    let home = tempfile::tempdir().unwrap();
    let parent = "h-warm-parent";
    let child = "h-warm-child";
    let record = |id: &str, seq, event| ThreadEvent { thread_id: ThreadId(id.into()), seq, at_ms: seq * 100, event };
    let delta = AgentEvent::Delta {
        turn_id: "parent-turn".into(), item_id: "cmd".into(), stream: DeltaStream::CommandOutput,
        text: "copied".into(),
    };
    let usage = AgentEvent::Usage { usage: TokenUsage { input: 10, ..TokenUsage::default() } };
    event_replay::save_meta(home.path(), &ThreadMeta {
        thread_id: parent.into(), agent: "codex".into(), title: Some("parent".into()),
        side_session: false, account_profile: None, cwd: None, location: None,
        native_session_id: None, model: None, parent: None,
    }).unwrap();
    for (seq, event) in [(1, delta.clone()), (2, usage.clone())] {
        event_replay::append(home.path(), &record(parent, seq, event)).unwrap();
    }
    let mut root = RootView::new();
    root.load_phone_test_home(home.path().to_owned());
    let warm_reader = root.refresh.usage_reader();
    let mut cache = LocalUsageCache::default();
    let (warm, reads) = cache.load(Some(home.path()), &warm_reader);
    assert_eq!(reads, 0);
    assert_eq!(warm.threads[0].usage.tokens().input, 10);

    event_replay::append(home.path(), &record(parent, 3, usage.clone())).unwrap();
    let mut parent_meta = event_replay::load_meta(home.path(), parent).unwrap();
    parent_meta.title = Some("renamed parent".into());
    event_replay::save_meta(home.path(), &parent_meta).unwrap();
    let (cold, cold_reads) = LocalUsageCache::default().load(Some(home.path()), |_, _| None);
    let (incremental, reads) = cache.load(Some(home.path()), &warm_reader);
    assert_eq!(cold_reads, 1);
    assert_eq!(reads, 0);
    assert!(incremental == cold);

    event_replay::save_meta(home.path(), &ThreadMeta {
        thread_id: child.into(), agent: "codex".into(), title: Some("child".into()),
        side_session: false, account_profile: None, cwd: None, location: None,
        native_session_id: None, model: None, parent: Some(parent.into()),
    }).unwrap();
    for (seq, event) in [(1, delta), (2, usage.clone()), (3, usage)] {
        event_replay::append(home.path(), &record(child, seq, event)).unwrap();
    }
    let (cold, cold_reads) = LocalUsageCache::default().load(Some(home.path()), |_, _| None);
    let (updated, reads) = cache.load(Some(home.path()), &warm_reader);
    assert_eq!(reads, 2);
    assert_eq!(cold_reads, 2);
    assert!(updated == cold);
    assert_eq!(updated.threads.iter().find(|thread| thread.title == "child").unwrap().usage.tokens().input, 0);
}

#[test]
fn usage_report_is_reused_until_the_day_or_report_inputs_change() {
    let inputs = |day, at_ms| ReportInputs {
        workspaces: Workspaces::default(),
        opencode: BTreeMap::new(),
        remote: Vec::new(),
        prefs: model_prefs::ModelPrefs::default(),
        rates: None,
        day: Some(day),
        at_ms,
        next_record: None,
    };
    let mut previous = inputs(20_000, 10);
    previous.next_record = Some(20);
    assert!(previous.matches(&inputs(20_000, 19)));
    assert!(!previous.matches(&inputs(20_000, 20)));
    assert!(!previous.matches(&inputs(20_000, 9)));
    assert!(!previous.matches(&inputs(20_001, 11)));
    let mut changed = inputs(20_000, 19);
    changed.rates = Some(Arc::new(serde_json::from_value(serde_json::json!({})).unwrap()));
    assert!(!previous.matches(&changed));
}

#[gpui::test]
fn usage_tab_selection_is_saved_and_restored(cx: &mut gpui::TestAppContext) {
    let home = super::super::tests::temp_home("usage-tab-prefs");
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.term_base = Some(home.clone());
        root.fill.prefs = hisyocode_core::ui_prefs::load(&home);
        root.start_state_writer(home.clone());
        root.usage_page.open = true;
        root.usage_page.busy = true;
        root
    });
    cx.simulate_resize(size(px(900.), px(640.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let button = cx.debug_bounds("usage-tab:内訳").unwrap().center();
    cx.simulate_click(button, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |root, _| root.usage_page.tab), Tab::Breakdown);
    let deadline = Instant::now() + Duration::from_secs(2);
    while hisyocode_core::ui_prefs::load(&home).usage_tab != hisyocode_core::ui_prefs::UsageTab::Breakdown {
        assert!(Instant::now() < deadline, "使用量タブの設定が保存されない");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(hisyocode_core::ui_prefs::load(&home).usage_tab, hisyocode_core::ui_prefs::UsageTab::Breakdown);

    view.update(cx, |root, _| root.usage_page.open = false);
    let mut reopened = RootView::new();
    reopened.fill.prefs = hisyocode_core::ui_prefs::load(&home);
    reopened.usage_page = UsagePage::with_tab(match reopened.fill.prefs.usage_tab {
        hisyocode_core::ui_prefs::UsageTab::Trend => Tab::Trend,
        hisyocode_core::ui_prefs::UsageTab::Breakdown => Tab::Breakdown,
        hisyocode_core::ui_prefs::UsageTab::Limits => Tab::Limits,
    });
    assert_eq!(reopened.usage_page.tab, Tab::Breakdown);
}

#[gpui::test]
fn limits_tab_renders_saved_data_without_filler(cx: &mut gpui::TestAppContext) {
    let home = super::super::tests::temp_home("usage-limit");
    let mut limits = LimitCache::default();
    let cached = known_limit(1_000, 32.);
    limits.merge(None, &Location::Native, "codex", None, &cached);
    limits.save(&home).unwrap();

    let clock = cx.executor().now();
    let (tx, rx) = mpsc::channel();
    let (view, cx) = cx.add_window_view(|_, cx| {
        let mut root = RootView::new();
        root.usage_page.open = true;
        root.usage_page.tab = Tab::Limits;
        root.usage_page.busy = true;
        root.refresh_limit_cache(home.clone(), cx);
        root
    });
    cx.simulate_resize(size(px(520.), px(540.)));
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        let page = &mut root.usage_page;
        assert!(page.data.is_none());
        assert_eq!(page.limits.local[0].state, cached);
        let now_ms = 1_800_000_000_000;
        let fresh = known_limit(now_ms - 30_000, 22.);
        page.limits.merge(None, &Location::Native, "agy", None, &fresh);
        page.limit_probes = vec![
            LimitProbe::new(Location::Native, ProviderId("codex".into()), None),
            LimitProbe::new(Location::Native, ProviderId("agy".into()), None),
        ];
        let mut rx = Some(rx);
        start_stale_limit_probes(
            &mut page.limit_probes,
            &page.limits.local,
            clock,
            now_ms,
            LIMIT_VISIBLE_INTERVAL,
            |_, provider, _| {
                assert_eq!(provider.as_str(), "codex");
                rx.take().unwrap()
            },
        );
        assert!(page.limit_probes[0].result.is_some());
        assert!(page.limit_probes[1].result.is_none());
        page.limits.merge(None, &Location::Native, "claude", None, &UsageState::Unknown);
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());

    let card = cx.debug_bounds("usage-limit-card:codex").unwrap();
    let page = cx.debug_bounds("usage-page").unwrap();
    assert!(card.left() >= page.left() && card.right() <= page.right());
    assert_eq!(cx.debug_bounds("usage-limits").unwrap().bottom(), card.bottom());
    assert!(cx.debug_bounds("limit-spinner").is_some());
    assert!(cx.debug_bounds("usage-limit-card:agy").is_some());
    assert!(cx.debug_bounds("limit-reset").is_none());
    assert!(cx.debug_bounds("usage-limit-card:claude").is_none());
    assert!(cx.debug_bounds("limit-error").is_none());
    assert_eq!(hisyocode_core::session::relative_time(0, 0), "たった今");
    assert_eq!(hisyocode_core::session::relative_time(0, 60_001), "1 分前");
    assert_eq!(hisyocode_core::session::relative_time(0, 4 * 60 * 60_000), "4 時間前");

    tx.send(Err("rate_probe_failed")).unwrap();
    view.update(cx, |root, cx| {
        let page = &mut root.usage_page;
        assert_eq!(page.limit_probes[0].finish(clock), None);
        assert!(page.limit_probes[0].result.is_none());
        assert_eq!(page.limits.local[0].state, cached);
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(cx.debug_bounds("limit-error").is_some());
    std::fs::remove_dir_all(home).unwrap();
}

#[gpui::test]
fn usage_trend_renders_stat_cards_and_metric_choices_without_id_collision(
    cx: &mut gpui::TestAppContext,
) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.usage_page.open = true;
        root.usage_page.tab = Tab::Trend;
        root.usage_page.busy = true;
        root.usage_page.data = Some(PageData {
            reports: [
                Some(UsageReport {
                    days: (20_000..20_007)
                        .map(|index| Day { index, ..Day::default() })
                        .collect(),
                    ..UsageReport::default()
                }),
                None,
            ],
            summary: ModelSummary::default(),
            local: Arc::default(),
            inputs: None,
        });
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(|window, cx| window.draw(cx).clear());
    for metric in [Metric::Total, Metric::Input, Metric::Cached, Metric::Output, Metric::Cost] {
        view.update(cx, |root, cx| {
            root.usage_page.metric = metric;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
    }
    assert!(cx.debug_bounds("usage-chart-plot").is_some());
}
