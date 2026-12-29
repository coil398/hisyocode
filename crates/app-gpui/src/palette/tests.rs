use super::*;

#[test]
fn deepseek_settings_commands_prompt_for_values() {
    assert_eq!(argument_prompt("deepseek.setBaseUrl").unwrap().0, "deepseek.setBaseUrl");
    assert_eq!(argument_prompt("deepseek.setModels").unwrap().0, "deepseek.setModels");
    assert_eq!(argument_prompt("deepseek.setApiKey").unwrap().0, "deepseek.setApiKey");
}
use hisyocode_core::session::{
    AgentKind, ModelSelection, Session, SessionId, TokenUsage, Turn, TurnItem, TurnStatus,
};

fn session(id: &str, title: &str, text: &str) -> Session {
    Session {
        id: SessionId(id.to_string()),
        agent: AgentKind::Codex,
        title: Some(title.to_string()),
        title_from_provider: false,
        cwd: None,
        location: None,
        git: None,
        parent: None,
        model: ModelSelection {
            model: None,
            effort: None,
            service_tier: None,
            provider: None,
        },
        turns: vec![Turn {
            index: 0,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items: vec![TurnItem::UserMessage {
                text: text.to_string(),
            }],
            usage: None,
            user_message_sends: Default::default(), user_message_texts: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        }],
        pending_approvals: Vec::new(),
        usage: TokenUsage {
            input: 0,
            cached_input: 0,
            cache_write: 0,
            output: 0,
            reasoning: 0,
        },
        context: None,
        goal: None,
        context_updated_at: None,
        compacting_since: None,
        started_at: None,
        updated_at: Some(1),
    }
}

#[test]
fn language_translates_palette_commands_and_keeps_thread_titles() {
    for (_, label) in commands() {
        assert!(ui_label(UiLanguage::En, label).is_ascii(), "{label}");
    }
    assert_eq!(ui_label(UiLanguage::En, "MCP サーバーを追加"), "Add MCP server");
    assert_eq!(ui_label(UiLanguage::En, "定期実行を管理"), "Manage schedules");
    assert_eq!(hisyocode_core::i18n::schedule_weekday(UiLanguage::En, hisyocode_core::automation::schedule::Weekday::Sun), "Sun");
    let sessions = [session("conversation", "設定", "message")];
    let items = collect_with_unread_state("設定", &sessions, 0, None, &BTreeSet::new(), UiLanguage::En, |_| None);
    assert!(items.iter().any(|item| item.id == "settings.open" && item.label == "Settings"));
    assert!(items.iter().any(|item| item.thread_key.is_some() && item.label == "設定"));
}

#[test]
fn unread_search_offers_unread_sidebar_filter() {
    let row = session("unread", "未読の会話", "message");
    let other = session("read-other", "既読の会話", "message");
    let key = ThreadKey::of(&row);
    // This set is the in-memory state; no read-state file is written for the test.
    let unread = BTreeSet::from([key.clone()]);
    let items = collect_with_unread_state("未読", &[row, other], 0, None, &unread, UiLanguage::Ja, |_| None);
    assert!(items.iter().any(|item| item.command.as_deref() == Some("sidebar.unreadOnly")));
    assert!(items.iter().any(|item| item.thread_key.as_ref() == Some(&key)));
    assert!(!items.iter().any(|item| item.thread_key.as_ref().is_some_and(|thread| thread.0.contains("read-other"))));
}

#[test]
fn status_search_uses_only_the_current_language_and_keeps_title_matches() {
    let failed_title = session("title-failed", "失敗した作業の記録", "body");
    let failed_key = ThreadKey::of(&failed_title);
    let ja = collect_with_unread_state("失敗", &[failed_title], 0, None, &BTreeSet::new(), UiLanguage::Ja, |_| None);
    assert!(ja.iter().any(|item| item.thread_key.as_ref() == Some(&failed_key)));

    let mut running = session("running", "alpha", "body");
    running.turns[0].status = TurnStatus::Running;
    let mut attention = session("attention", "bravo", "body");
    attention.turns[0].status = TurnStatus::WaitingApproval;
    let completed = session("completed", "charlie", "body");
    let sessions = [running, attention, completed];
    for (query, expected) in [("running", "running"), ("needs attention", "attention"), ("completed", "completed")] {
        let items = collect_with_unread_state(query, &sessions, 0, None, &BTreeSet::new(), UiLanguage::En, |_| None);
        let ids = items.iter().filter_map(|item| item.thread_key.as_ref()).map(|key| key.0.as_str()).collect::<Vec<_>>();
        assert_eq!(ids.len(), 1);
        assert!(ids[0].ends_with(expected), "{query}: {ids:?}");
    }
    let unread = ThreadKey::of(&sessions[2]);
    let items = collect_with_unread_state("unread", &sessions, 0, None, &BTreeSet::from([unread.clone()]), UiLanguage::En, |_| None);
    assert!(items.iter().any(|item| item.thread_key.as_ref() == Some(&unread)));
}

#[gpui::test]
fn pending_palette_query_blocks_enter_and_discards_old_rows(cx: &mut gpui::TestAppContext) {
    use std::time::Duration;
    let clock = cx.executor();
    let view = cx.new(|_| {
        RootView::with_sessions(vec![session("a", "first title", ""), session("b", "second title", "")])
    });
    let old_generation = view.update(cx, |root, cx| {
        root.dispatch("palette.searchThreads").unwrap();
        root.palette.edit_query("first title".into());
        root.refresh_palette_history(cx);
        root.palette.generation
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        root.palette.edit_query("second title".into());
        root.refresh_palette_history(cx);
        root.handle_key("enter").unwrap();
        assert!(root.palette.open);
        assert!(root.palette.selected_item().is_none());
    });
    cx.run_until_parked();
    clock.advance_clock(Duration::from_millis(40));
    cx.run_until_parked();
    view.update(cx, |root, _| {
        let old = collect("first title", &root.list.sessions, 0, None);
        assert!(!root.palette.apply(old_generation, old));
        assert_eq!(root.palette.selected_item().unwrap().label, "second title");
        root.handle_key("enter").unwrap();
        assert_eq!(root.list.selected_session().unwrap().id.0, "b");
    });
}

#[test]
fn filters_commands_and_threads() {
    let sessions = vec![
        session("a", "fix typo", "please typo"),
        session("b", "review", "look at the change"),
    ];
    let mut palette = Palette::new();
    palette.begin(false);
    assert!(palette.apply(palette.generation, collect("", &sessions, 10, None)));
    assert!(palette.items.iter().any(|item| item.id == "thread.pin"));
    palette.edit_query("ピン留め".into());
    assert!(palette.apply(palette.generation, collect(&palette.query, &sessions, 10, None)));
    assert_eq!(palette.items.len(), 2);
    assert_eq!(palette.items[0].id, "thread.pin");
    assert_eq!(palette.items[1].id, "project.pin");
    palette.edit_query("typo".into());
    assert!(!palette.search_complete);
    assert!(palette.apply(palette.generation, collect(&palette.query, &sessions, 10, None)));
    assert!(palette.search_complete);
    assert!(palette.items.iter().any(|item| item.label == "fix typo"));
    palette.move_down();
    palette.move_down();
    assert!(palette.selected_item().is_some());
    palette.close();
    assert!(!palette.open);
}
#[test]
fn recents_are_capped_and_commands_match_labels_and_ids() {
    let sessions: Vec<_> = (0..7).map(|n| {
        let mut row = session(&n.to_string(), "タイトル", "");
        row.updated_at = Some(n);
        row
    }).collect();
    let items = collect("", &sessions, 10, None);
    let ids: Vec<_> = items.iter().take(7).map(|item| item.id.as_str()).collect();
    assert_eq!(ids, [
        "thread:codex/6", "thread:codex/5", "thread:codex/4", "thread:codex/3", "thread:codex/2",
        "thread.new", "settings.open",
    ]);
    assert_eq!(collect("新スレ", &[], 0, None)[0].id, "thread.new");
    assert_eq!(collect("setop", &[], 0, None)[0].id, "settings.open");
}

#[test]
fn thread_results_sort_and_filter_by_rolled_up_status() {
    let complete = session("done", "関連 完了", "");
    let mut parent = session("parent", "関連 親", "");
    parent.turns[0].status = TurnStatus::Running;
    let mut child = session("child", "質問", "");
    child.parent = Some(parent.id.clone());
    child.pending_approvals.push(hisyocode_core::session::ApprovalRequest {
        call_id: "question".into(),
        kind: hisyocode_core::session::ApprovalKind::UserInput,
        detail: "確認してください".into(),
        requested_at: None,
    });
    let mut running = session("run", "関連 実行", "");
    running.turns[0].status = TurnStatus::Running;
    let sessions = [complete, running, parent, child];
    let statuses = |query| collect(query, &sessions, 10, None).into_iter()
        .filter_map(|item| item.status.map(RowStatus::text)).collect::<Vec<_>>();
    assert_eq!(statuses("関連"), ["要対応 · 質問 1", "実行中", "完了"]);
    assert_eq!(statuses("要対応"), ["要対応 · 質問 1", "要対応 · 質問 1"]);
    assert_eq!(statuses("完了"), ["完了"]);
}
