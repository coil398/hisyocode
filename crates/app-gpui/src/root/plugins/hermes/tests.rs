use super::*;
use gpui::size;
use hisyocode_core::hermes::{Config, SessionRow, Status};
use hisyocode_core::ui_prefs::PanelTab;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct HermesTempHome {
    path: PathBuf,
}

impl HermesTempHome {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hisyocode-{tag}-{}-{n}",
            std::process::id(),
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for HermesTempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn hermes_row(id: &str, title: &str, source: &str, activity: u64) -> SessionRow {
    SessionRow {
        id: id.into(),
        title: title.into(),
        source: source.into(),
        model: Some("gpt-5".into()),
        waiting: false,
        running: false,
        activity,
        tool_activity: None,
    }
}

fn hermes_composer() -> RootView {
    let mut root = RootView::with_sessions(Vec::new());
    root.focus = Focus::List;
    root.hermes.status = Some(Status::Connected("test".into()));
    root.hermes.caps.submit = true;
    root.hermes.caps.interrupt = true;
    root.hermes.selected = Some("active".into());
    root.hermes.rows = vec![hermes_row("active", "Hermes", "gui", 1)];
    root
}

#[gpui::test]
fn hermes_slash_popup_uses_gateway_commands_and_accepts_tab_and_enter(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = hermes_composer();
        root.focus_composer();
        root.hermes.commands = [
            SlashCommand { name: "model".into(), description: "モデル".into() },
            SlashCommand { name: "review-skill".into(), description: "レビュー".into() },
        ].into();
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_input("/");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    for selector in ["slash-completions-popup", "slash-command-/model", "slash-command-/review-skill"] {
        assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
    }
    assert!(cx.debug_bounds("slash-command-/hooks").is_none());
    assert!(cx.debug_bounds("slash-item-2").is_none());

    cx.simulate_keystrokes("tab");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "/model "));
    view.update(cx, |root, cx| {
        root.composer.set_draft("");
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_input("/rev");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("slash-command-/review-skill").is_some());
    cx.simulate_keystrokes("enter");
    view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "/review-skill "));
}

#[gpui::test]
fn hermes_question_answer_does_not_show_slash_commands(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = hermes_composer();
        root.focus_composer();
        root.hermes.commands = [SlashCommand { name: "model".into(), description: "モデル".into() }].into();
        root.hermes.status = Some(Status::Connected("test".into()));
        let generation = root.hermes.next_generation();
        root.hermes.selection_generation = generation;
        let prompt = hermes::Prompt::read("clarify", &serde_json::json!({
            "prompt_id":"question","question":"どの形式ですか？"
        }), None).unwrap();
        assert!(root.hermes.apply_detail(HermesTranscript::prepare(DetailDisplay {
            generation,
            session: hisyocode_core::event_replay::session_from_events("active", None, &[]),
            has_older: false,
            prompt_count: 1,
            prompt: Some((&prompt).into()),
        })));
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_input("/");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(view.read_with(cx, |root, _| root.composer_answers_question()));
    assert!(cx.debug_bounds("slash-completions-popup").is_none());
}

#[gpui::test]
fn hermes_send_is_inset_and_tracks_idle_running_and_pending(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| hermes_composer());
    cx.simulate_resize(size(px(960.), px(720.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let composer = cx.debug_bounds("composer").unwrap();
    let send = cx.debug_bounds("hermes-send").unwrap();
    assert!(composer.right() - send.right() >= px(6.), "{composer:?} {send:?}");
    assert!(cx.debug_bounds("hermes-send-idle").is_some());
    cx.simulate_click(send.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_ne!(root.focus, Focus::Composer));

    view.update(cx, |root, cx| {
        root.hermes.rows[0].running = true;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("hermes-send-stop").is_some());
    let send = cx.debug_bounds("hermes-send").unwrap();
    cx.simulate_click(send.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_eq!(root.focus, Focus::Composer));

    view.update(cx, |root, cx| {
        root.focus = Focus::List;
        root.composer.set_draft("入力");
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("hermes-send-ready").is_some());
    let send = cx.debug_bounds("hermes-send").unwrap();
    cx.simulate_click(send.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_eq!(root.focus, Focus::Composer));

    view.update(cx, |root, cx| {
        root.focus = Focus::List;
        root.hermes.sending = true;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("hermes-send-ready").is_some());
    let send = cx.debug_bounds("hermes-send").unwrap();
    cx.simulate_click(send.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_eq!(root.focus, Focus::Composer));

    view.update(cx, |root, cx| {
        root.focus = Focus::List;
        root.composer.set_draft("");
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("hermes-send-stop").is_some());
    let send = cx.debug_bounds("hermes-send").unwrap();
    cx.simulate_click(send.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_eq!(root.focus, Focus::Composer));

    view.update(cx, |root, cx| {
        root.focus = Focus::List;
        root.hermes.rows[0].running = false;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let send = cx.debug_bounds("hermes-send-pending").unwrap();
    assert!(composer.right() - send.right() >= px(6.));
    cx.simulate_click(send.center(), gpui::Modifiers::default());
    view.read_with(cx, |root, _| assert_ne!(root.focus, Focus::Composer));
}

#[gpui::test]
fn hermes_voice_submission_is_restored_on_rejection_or_disconnect(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
    view.update(cx, |root, cx| {
        let session = "hermes-test".to_owned();
        let key = hermes_key(&session);
        let text = "Continue testing";
        root.hermes.rows = vec![hermes_row(&session, "Hermes", "desktop", 1)];
        root.select_hermes(session.clone(), Some(1)).unwrap();
        root.toggle_voice_conversation();
        root.composer.set_draft(text);

        let accepted = root.start_voice_delivery(root.voice_selection(), text.into());
        root.hermes.voice_submission = Some(accepted);
        root.hermes.sending = true;
        root.apply_hermes_updates(vec![
            Update::Error("An unrelated action failed".into()),
            Update::SubmitFailed { voice: Some(accepted + 1), reason: "Another submission failed".into() },
        ], cx);
        assert_eq!(root.hermes.voice_submission, Some(accepted));
        assert!(root.hermes.sending);

        root.apply_hermes_updates(vec![
            Update::Accepted { session: session.clone(), text: text.into(), voice: Some(accepted) },
        ], cx);
        assert!(!root.voice_delivery_exists(accepted));
        assert!(!root.hermes.sending);
        assert_eq!(root.composer.draft, text);

        for disconnect in [false, true] {
            let delivery = root.start_voice_delivery(root.voice_selection(), text.into());
            root.hermes.voice_submission = Some(delivery);
            root.hermes.sending = true;
            let reason = if disconnect { "Hermes との接続が切れました" } else { "Hermes が操作を受け付けませんでした" };
            let update = if disconnect {
                root.toggle_voice_conversation();
                Update::Status(Status::Failed(reason.into()))
            } else {
                Update::SubmitFailed { voice: Some(delivery), reason: reason.into() }
            };
            root.apply_hermes_updates(vec![update], cx);
            if disconnect {
                root.toggle_voice_conversation();
            }
            root.assert_voice_delivery_failed(delivery, &key, text, reason);
            assert_eq!(root.composer.draft, text);
            assert!(!root.hermes.sending);
        }
    });
}

#[gpui::test]
fn announce_and_window_title_follow_hermes_turns(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.hermes.rows = vec![hermes_row("hermes-test", "Hermes の作業", "desktop", 1)];
        root.hermes.has_listing = true;
        root.select_hermes("hermes-test".into(), Some(1)).unwrap();
        root.fill.prefs.screen_reader_announce = true;
        root.sync_announce();
        root
    });
    use hisyocode_core::desktop::announce::{TurnNotice, TurnNoticeKind};
    for (at, (running, waiting, notice, status)) in [
        (true, false, None, "作業中"),
        (true, true, Some(TurnNoticeKind::NeedsInput), "確認が必要"),
        (false, false, Some(TurnNoticeKind::Completed), "完了"),
        (true, false, None, "作業中"),
        (false, false, Some(TurnNoticeKind::Failed), "失敗"),
    ].into_iter().enumerate() {
        view.update(cx, |root, _| {
            root.hermes.rows[0].running = running;
            root.hermes.rows[0].waiting = waiting;
            if notice == Some(TurnNoticeKind::Failed) {
                root.hermes.failed_turns.insert("hermes-test".into(), 2);
            }
            assert!(root.sync_turn_announcements(notice.map(|notice| (
                hermes_key("hermes-test"), (at as u64, 0), TurnNotice::new(notice, None),
            )).into_iter().collect()));
            assert!(!root.sync_announce());
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert_eq!(cx.window_title().unwrap(), format!("hisyocode — {status} · Hermes の作業"));
    }
    view.read_with(cx, |root, _| {
        assert_eq!(root.fill.screen_reader.sent, [
            "Hermes の作業、作業を始めました", "Hermes の作業、確認が必要です",
            "Hermes の作業、終わりました", "Hermes の作業、作業を始めました", "Hermes の作業、失敗しました",
        ]);
    });
}

#[gpui::test]
fn announce_hermes_establishes_a_new_baseline_after_configure(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.fill.prefs.screen_reader_announce = true;
        root
    });
    view.update(cx, |root, cx| {
        let running = |id| SessionRow {
            running: true,
            ..hermes_row(id, id, "desktop", 1)
        };
        root.apply_hermes_updates(vec![Update::Sessions(vec![])], cx);
        root.apply_hermes_updates(vec![Update::Sessions(vec![running("first")])], cx);
        assert_eq!(root.fill.screen_reader.sent, ["first、作業を始めました"]);
        root.fill.screen_reader.sent.clear();

        // Feed the listing through the same update handler without a gateway process.
        root.configure_hermes(Config { enabled: false, ..root.hermes.config.clone() });
        root.sync_announce();
        root.apply_hermes_updates(vec![Update::Sessions(vec![running("existing")])], cx);
        assert!(root.fill.screen_reader.sent.is_empty());
        root.apply_hermes_updates(vec![Update::Sessions(vec![running("existing"), running("new")])], cx);
        assert_eq!(root.fill.screen_reader.sent, ["new、作業を始めました"]);
    });
}

#[test]
fn hermes_creation_preserves_selection_changes_while_waiting() {
    let mut root = RootView::new();
    root.select_hermes("original".into(), Some(1)).unwrap();
    root.hermes.create_selection = Some((root.displayed_key(), root.selection_revision));
    root.select_hermes("other".into(), Some(2)).unwrap();
    root.select_hermes("original".into(), Some(3)).unwrap();
    root.finish_hermes_create("first".into(), 4);
    assert_eq!(root.hermes.selected.as_deref(), Some("original"));
    assert!(root.hermes.create_selection.is_none());

    root.hermes.create_selection = Some((root.displayed_key(), root.selection_revision));
    root.finish_hermes_create("second".into(), 5);
    assert_eq!(root.hermes.selected.as_deref(), Some("second"));
}

#[test]
fn hermes_detail_rejects_old_generations_and_other_targets() {
    let mut panel = HermesPanel::new();
    let first = panel.next_generation();
    panel.selected = Some("a".into());
    panel.selection_generation = first;
    let detail = |id, generation| {
        HermesTranscript::prepare(DetailDisplay {
            generation,
            session: hisyocode_core::event_replay::session_from_events(id, None, &[]),
            has_older: generation == first,
            prompt_count: 0,
            prompt: None,
        })
    };
    assert!(panel.apply_detail(detail("a", first)));

    panel.selected = Some("b".into());
    panel.selection_generation = panel.next_generation();
    panel.clear_detail();
    assert!(!panel.apply_detail(detail("a", first)));

    panel.selected = Some("a".into());
    panel.selection_generation = panel.next_generation();
    panel.loading_transcript = true;
    assert!(!panel.apply_detail(detail("a", first)));
    assert!(!panel.apply_detail(detail("b", panel.selection_generation)));
    assert!(panel.loading_transcript);
    assert!(panel.transcript().is_none());

    assert!(panel.apply_detail(detail("a", panel.selection_generation)));
    assert!(!panel.loading_transcript);
    assert!(!panel.detail.as_ref().unwrap().has_older);
    panel.rows = vec![hermes_row("a", "新しい題名", "gui", 3_000)];
    panel.apply_transcript_metadata();
    let transcript = panel.transcript().unwrap();
    assert_eq!(transcript.title.as_deref(), Some("新しい題名"));
    assert_eq!(transcript.model.model.as_deref(), Some("gpt-5"));
    assert_eq!(transcript.updated_at, Some(3_000));

    panel.selected = None;
    panel.clear_detail();
    assert!(!panel.apply_detail(detail("a", panel.selection_generation)));
}

#[gpui::test]
fn hermes_commands_follow_the_current_selection_and_generation(cx: &mut gpui::TestAppContext) {
    let view = cx.new(|_| RootView::new());
    view.update(cx, |root, cx| {
        let catalog = |selection, name| Update::Commands {
            selection,
            commands: vec![SlashCommand { name: String::from(name), description: String::new() }],
        };
        let scoped = |id: &str, generation, name| catalog(Some((id.to_owned(), generation)), name);
        root.apply_hermes_updates(vec![catalog(None, "global")], cx);
        assert_eq!(root.hermes.commands[0].name, "global");

        root.select_hermes("a".into(), Some(1)).unwrap();
        root.apply_hermes_updates(vec![scoped("a", 1, "help")], cx);
        assert_eq!(root.hermes.commands[0].name, "help");
        root.select_hermes("b".into(), Some(2)).unwrap();
        assert!(root.hermes.commands.is_empty());
        root.apply_hermes_updates(vec![scoped("a", 1, "old"), catalog(None, "global")], cx);
        assert!(root.hermes.commands.is_empty());

        root.select_hermes("a".into(), Some(3)).unwrap();
        root.apply_hermes_updates(vec![scoped("a", 3, "current"), scoped("a", 1, "old")], cx);
        assert_eq!(root.hermes.commands[0].name, "current");
        root.apply_hermes_updates(vec![Update::Commands {
            selection: Some(("a".into(), 3)), commands: Vec::new(),
        }], cx);
        assert!(root.hermes.commands.is_empty());
    });
}

#[test]
fn hermes_progress_survives_a_completed_slash_turn() {
    use hisyocode_core::session::{CommandContext, TurnItem, TurnStatus};
    let mut root = hermes_composer();
    let mut session = super::super::test_session("hermes-active", "Hermes", TurnStatus::Running);
    session.turns[0].started_at = Some(1_700_000_000_000);
    session.turns[0].items = vec![TurnItem::Command {
        command: "cargo check".into(),
        context: CommandContext { started_at: Some(1_700_000_000_001), cwd: None },
        exit_code: None,
        output: None,
        end: Default::default(),
    }];
    let mut slash_turn = session.turns[0].clone();
    slash_turn.index += 1;
    slash_turn.status = TurnStatus::Completed;
    slash_turn.started_at = Some(1_700_000_000_002);
    slash_turn.items = vec![TurnItem::UserMessage { text: "/model".into() }];
    session.turns.push(slash_turn);

    root.hermes.selected = Some(session.id.0.clone());
    let generation = root.hermes.next_generation();
    root.hermes.selection_generation = generation;
    assert!(root.hermes.apply_detail(HermesTranscript::prepare(DetailDisplay {
        generation, session, has_older: false, prompt_count: 0, prompt: None,
    })));

    assert!(root.hermes.progress().is_some());
    assert!(root.progress_turn().is_some());
}

#[gpui::test]
fn hermes_transcript_find_navigates_and_highlights(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::{AgentKind, TurnItem, TurnStatus};
    let mut root = RootView::with_sessions(Vec::new());
    let mut session = super::super::test_session("hermes-find", "Hermes", TurnStatus::Completed);
    session.agent = AgentKind::Other("Hermes".into());
    session.turns[0].items = (0..12).map(|index| match index {
        0 => TurnItem::Reasoning { text: "最初の検索対象".into() },
        10 => TurnItem::AssistantMessage { text: "次の検索対象".into() },
        _ => TurnItem::AssistantMessage { text: "別の発言\n\n".repeat(8) },
    }).collect();
    root.hermes.selected = Some(session.id.0.clone());
    root.hermes.caps.transcript = true;
    let generation = root.hermes.next_generation();
    root.hermes.selection_generation = generation;
    assert!(root.hermes.apply_detail(HermesTranscript::prepare(DetailDisplay {
        generation, session, has_older: false, prompt_count: 0, prompt: None,
    })));
    crate::root::assert_displayed_transcript_find(cx, root, (0, 0), (0, 10));
}

#[gpui::test]
fn hermes_sidebar_filtering_and_right_panel_controls(cx: &mut gpui::TestAppContext) {
    let home = HermesTempHome::new("hermes-panel-ui");
    let dir = home.path.clone();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(dir);
        root.hermes.config.enabled = true;
        root.hermes.status = Some(Status::Connected("v0.23.2".into()));
        root.hermes.caps.create = true;
        root.hermes.rows = vec![
            hermes_row("s-tg", "Telegram 会話", "telegram", 3_000),
            hermes_row("s-gui", "GUI 会話", "gui", 2_000),
        ];
        root
    });
    cx.simulate_resize(size(px(1200.), px(760.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    view.read_with(cx, |root, _| {
        assert_eq!(root.hermes.config.source_filter, "desktop");
    });
    assert!(cx.debug_bounds("hermes-group").is_some());
    assert!(cx.debug_bounds("hermes-new").is_some());
    assert!(cx.debug_bounds("hermes-open-panel").is_some());
    assert!(cx.debug_bounds("hermes-row-s-gui").is_some());
    assert!(cx.debug_bounds("hermes-row-s-tg").is_none());

    let open_btn = cx.debug_bounds("hermes-open-panel").unwrap().center();
    cx.simulate_click(open_btn, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    view.read_with(cx, |root, _| {
        assert_eq!(root.panel_tab(), Some(PanelTab::Hermes));
    });
    for selector in [
        "right-panel-tab-hermes",
        "hermes-right-panel",
        "hermes-source-desktop",
        "hermes-source-all",
        "hermes-source-telegram",
        "hermes-panel-row-s-gui",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
    }
    assert!(cx.debug_bounds("hermes-panel-row-s-tg").is_none());

    let all_btn = cx.debug_bounds("hermes-source-all").unwrap().center();
    cx.simulate_click(all_btn, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    view.read_with(cx, |root, _| {
        assert_eq!(root.hermes.config.source_filter, "all");
    });
    assert!(cx.debug_bounds("hermes-row-s-tg").is_some());
    assert!(cx.debug_bounds("hermes-more").is_some());
    assert!(cx.debug_bounds("hermes-panel-row-s-tg").is_some());
    assert!(cx.debug_bounds("hermes-panel-row-s-gui").is_some());

    let more_btn = cx.debug_bounds("hermes-more").unwrap().center();
    cx.simulate_click(more_btn, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("hermes-row-s-gui").is_some());

    let saved_all: Config = serde_json::from_str(
        &std::fs::read_to_string(home.path.join(".hisyocode/hermes.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved_all.source_filter, "all");

    let tg_btn = cx.debug_bounds("hermes-source-telegram").unwrap().center();
    cx.simulate_click(tg_btn, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    view.read_with(cx, |root, _| {
        assert_eq!(root.hermes.config.source_filter, "telegram");
    });
    assert!(cx.debug_bounds("hermes-panel-row-s-tg").is_some());

    let saved_tg: Config = serde_json::from_str(
        &std::fs::read_to_string(home.path.join(".hisyocode/hermes.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved_tg.source_filter, "telegram");
}

#[gpui::test]
fn hermes_consecutive_sends_queue_dispatch_on_accept_and_restore_on_failure(cx: &mut gpui::TestAppContext) {
    let (tx, rx) = std::sync::mpsc::channel();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = hermes_composer();
        root.hermes.test_actions = Some(tx);
        root
    });
    view.update(cx, |root, cx| {
        root.composer.set_draft("first");
        root.send_hermes(None).unwrap();
        assert!(root.composer.draft.is_empty());
        assert!(root.hermes.sending);
        assert!(matches!(rx.try_recv(), Ok(Action::Submit { text, voice: None, .. }) if text == "first"));

        root.composer.set_draft("second");
        root.send_hermes(None).unwrap();
        assert!(root.composer.draft.is_empty());
        assert_eq!(root.hermes.pending_sends.len(), 1);
        assert!(rx.try_recv().is_err());

        root.composer.set_draft("third draft");
        root.apply_hermes_updates(vec![
            Update::Accepted { session: "active".into(), text: "first".into(), voice: None },
        ], cx);
        assert_eq!(root.composer.draft, "third draft");
        assert!(root.hermes.sending);
        assert!(root.hermes.pending_sends.is_empty());
        assert!(matches!(rx.try_recv(), Ok(Action::Submit { text, voice: None, .. }) if text == "second"));

        root.composer.set_draft("");
        root.apply_hermes_updates(vec![
            Update::SubmitFailed { voice: None, reason: "gateway error".into() },
        ], cx);
        assert!(!root.hermes.sending);
        assert_eq!(root.last_error.as_deref(), Some("gateway error"));
        assert_eq!(root.composer.draft, "second");
    });
}
