use super::*;

#[gpui::test]
fn virtual_transcript_keeps_its_position_and_can_follow_the_last_message(cx: &mut gpui::TestAppContext) {
    let markdown = "# Heading\n\nBody\n\n```sh\necho value\n```";
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut row = session("long-follow", "会話", TurnStatus::Running);
        row.turns[0].items.extend((0..79).map(|index| TurnItem::AssistantMessage {
            text: format!("発言 {index}"),
        }));
        row.turns[0].items.push(TurnItem::AssistantMessage { text: markdown.into() });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(960.), px(720.)));
    draw(cx);
    let offset = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        (root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count())
    });
    assert_eq!(offset(cx), (81, 81));
    view.read_with(cx, |root, _| {
        let row = root.list.selected_session().unwrap();
        let key = ThreadKey::of(row);
        let cache = root.markdown_cache.borrow();
        assert_eq!(cache.display_text(&key, (row.turns[0].index, 79), markdown),
            Some("Heading\nBody\necho value\n"));
        assert!(cache.display_text(&key, (row.turns[0].index, 0), "発言 0").is_none(),
            "opening the transcript at the end should leave the first row unprepared");
    });
    let code = cx.debug_bounds("transcript-code-text").unwrap();
    let start = gpui::point(code.left() + px(14.), code.top() + px(12.));
    let end = gpui::point(code.left(), code.top() - px(180.));
    cx.simulate_mouse_move(start, None, gpui::Modifiers::default());
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(end, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_keystrokes("ctrl-c");
    cx.update(|_, cx| {
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some("Heading\nBody\n"));
    });
    let composer = cx.debug_bounds("composer").unwrap();
    let progress = cx.debug_bounds("turn-progress").unwrap();
    let position = cx.debug_bounds("detail").unwrap().center();
    cx.simulate_event(gpui::ScrollWheelEvent {
        position, delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(240.))),
        ..Default::default()
    });
    draw(cx);
    let (scrolled, _) = offset(cx);
    assert!(scrolled < 80);
    let append = |cx: &mut gpui::VisualTestContext| view.update(cx, |root, cx| {
        root.list.selected_session_mut().unwrap().turns[0].items.push(TurnItem::AssistantMessage {
            text: "最新の発言".to_owned(),
        });
        cx.notify();
    });
    append(cx);
    draw(cx);
    assert_eq!(offset(cx), (scrolled, 82));
    assert_eq!(cx.debug_bounds("composer"), Some(composer));
    assert_eq!(cx.debug_bounds("turn-progress"), Some(progress));
    let latest = cx.debug_bounds("transcript-latest").unwrap().center();
    cx.simulate_click(latest, gpui::Modifiers::default());
    draw(cx);
    assert_eq!(offset(cx), (82, 82));
    append(cx);
    draw(cx);
    assert_eq!(offset(cx), (83, 83));
}

#[gpui::test]
fn transcript_scroll_reaches_the_end_after_long_markdown(cx: &mut gpui::TestAppContext) {
    let mut row = session("long-markdown", "会話", TurnStatus::Completed);
    row.turns[0].items.push(TurnItem::AssistantMessage {
        text: format!("{}\n\n", "集計結果をもう一度確認します。".repeat(28)).repeat(24),
    });
    row.turns.push(Turn {
        index: 1,
        items: vec![
            TurnItem::UserMessage { text: "続きも見せてください".into() },
            TurnItem::Reasoning { text: "確認中".into() },
        ],
        ..row.turns[0].clone()
    });
    check_transcript_scroll_end(cx, row, size(px(1600.), px(900.)));
}

#[gpui::test]
#[ignore = "requires the owner's event snapshot in HISYOCODE_REPLAY_HOME"]
fn transcript_scroll_reaches_the_end_in_real_replay(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::{event_replay, events};

    let home = std::path::PathBuf::from(std::env::var_os("HISYOCODE_REPLAY_HOME").unwrap());
    let id = "h-22f4cab700000001";
    let mut row = session_list::load_thread(&home, id, None).unwrap();
    let meta = event_replay::load_meta(&home, id);
    let records = events::load(&home, id).unwrap();
    // Keep the running turn from the snapshot, as the app does with a live supervisor.
    row.turns = event_replay::session_from_events(id, meta.as_ref(), &records).turns;
    let latest = row.turns.last().unwrap();
    assert!(latest.status.is_active());
    assert!(latest.items.iter().any(|item| {
        matches!(item, TurnItem::UserMessage { text } if text == "やっぱりこの先が見えない")
    }));
    check_virtual_transcript_scroll_end(cx, row, size(px(3440.), px(1369.)));
}

fn check_transcript_scroll_end(
    cx: &mut gpui::TestAppContext,
    row: Session,
    window_size: gpui::Size<gpui::Pixels>,
) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(window_size);
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.detail_list_key.is_none()));

    let detail = cx.debug_bounds("detail").unwrap();
    let check_end = |cx: &mut gpui::VisualTestContext| {
        let rows = cx.debug_bounds("transcript-rows").unwrap();
        let work = cx.debug_bounds("work-log").unwrap();
        assert!(rows.bottom() <= detail.bottom(),
            "transcript ends at {:?}, viewport ends at {:?}", rows.bottom(), detail.bottom());
        assert!(work.top() >= detail.top() && work.bottom() <= detail.bottom());
        view.read_with(cx, |root, _| {
            let max = root.detail_scroll.max_offset().height;
            assert!(max > px(0.));
            assert_eq!(root.detail_scroll.offset().y, -max);
        });
    };
    check_end(cx);
    assert!(cx.debug_bounds("transcript-latest").is_none());

    let wheel = |cx: &mut gpui::VisualTestContext, delta| {
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: gpui::point(detail.left() + px(20.), detail.center().y),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
            ..Default::default()
        });
        draw(cx);
    };
    wheel(cx, 240.);
    assert!(cx.debug_bounds("transcript-rows").unwrap().bottom() > detail.bottom());
    assert!(cx.debug_bounds("transcript-latest").is_some());
    wheel(cx, -240.);
    check_end(cx);

    wheel(cx, 240.);
    let latest = cx.debug_bounds("transcript-latest").unwrap().center();
    cx.simulate_click(latest, gpui::Modifiers::default());
    draw(cx);
    check_end(cx);
}

#[gpui::test]
fn virtual_transcript_reaches_the_end_after_long_markdown_on_wide_window(cx: &mut gpui::TestAppContext) {
    let mut row = session("wide-virtual", "会話", TurnStatus::Completed);
    row.turns[0].items.extend((0..40).map(|index| TurnItem::AssistantMessage {
        text: format!("発言 {index}"),
    }));
    row.turns[0].items.push(TurnItem::AssistantMessage {
        text: format!("{}\n\n", "集計結果をもう一度確認します。".repeat(20)).repeat(6),
    });
    row.turns.push(Turn {
        index: 1,
        items: vec![
            TurnItem::UserMessage { text: "続きも見せてください".into() },
            TurnItem::Reasoning { text: "確認中".into() },
        ],
        ..row.turns[0].clone()
    });
    let (view, cx) = check_virtual_transcript_scroll_end(cx, row, size(px(3440.), px(900.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);

    let before_expand = view.read_with(cx, |root, _| root.detail_list.item_count());
    let work = cx.debug_bounds("work-log").unwrap();
    cx.simulate_click(work.center(), gpui::Modifiers::default());
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.detail_list.item_count() > before_expand));
}

fn check_virtual_transcript_scroll_end<'a>(
    cx: &'a mut gpui::TestAppContext,
    row: Session,
    window_size: gpui::Size<gpui::Pixels>,
) -> (gpui::Entity<RootView>, &'a mut gpui::VisualTestContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(window_size);
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.detail_list_key.is_some()), "actual transcript uses a virtual list");
    assert!(cx.debug_bounds("transcript-latest").is_none());
    let detail = cx.debug_bounds("detail").unwrap();
    check_virtual_transcript_end(&view, cx, detail);

    let wheel = |cx: &mut gpui::VisualTestContext, delta| {
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: gpui::point(detail.left() + px(20.), detail.center().y),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
            ..Default::default()
        });
        draw(cx);
    };
    wheel(cx, 240.);
    assert!(cx.debug_bounds("transcript-latest").is_some());
    assert!(view.read_with(cx, |root, _| {
        root.detail_list.logical_scroll_top().item_ix < root.detail_list.item_count()
            && root.detail_list.scroll_px_offset_for_scrollbar().y
                > -root.detail_list.max_offset_for_scrollbar().height
    }), "manual scrolling leaves the end of the transcript");
    wheel(cx, -240.);
    check_virtual_transcript_end(&view, cx, detail);

    wheel(cx, 240.);
    let latest = cx.debug_bounds("transcript-latest").unwrap().center();
    cx.simulate_click(latest, gpui::Modifiers::default());
    draw(cx);
    check_virtual_transcript_end(&view, cx, detail);
    (view, cx)
}

fn check_virtual_transcript_end(
    view: &gpui::Entity<RootView>,
    cx: &mut gpui::VisualTestContext,
    detail: gpui::Bounds<gpui::Pixels>,
) {
    let work = cx.debug_bounds("work-log").unwrap();
    assert!(work.top() >= detail.top() && work.bottom() <= detail.bottom(),
        "work-log bounds={work:?}, viewport={detail:?}");
    view.read_with(cx, |root, _| {
        assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
    });
}

#[gpui::test]
fn virtual_transcript_japanese_reply_has_no_viewport_sized_gap(cx: &mut gpui::TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| {
        let mut row = session("gap-regression", "会話", TurnStatus::Completed);
        row.agent = AgentKind::Claude;
        row.turns[0].items.extend((0..40).map(|i| TurnItem::AssistantMessage { text: format!("履歴 {i}") }));
        row.turns[0].items.push(TurnItem::AssistantMessage {
            text: format!("確認できたことをまとめます。\n\n{}\n\n次の作業に進みます。",
                "日本語の長い段落を画面の幅に合わせて折り返します。".repeat(8)),
        });
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    for width in [860., 1052., 1220.] {
        cx.simulate_resize(size(px(width), px(980.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let message = cx.debug_bounds("assistant-message").expect("reply rendered");
        assert!(message.size.height >= px(64.) && message.size.height < px(380.),
            "unexpected reply height {:?} for width {width}", message.size.height);
    }
}

#[gpui::test]
fn virtual_transcript_reaches_the_header_after_resize(cx: &mut gpui::TestAppContext) {
    let mut row = session("resize-virtual", "会話", TurnStatus::Running);
    row.turns[0].items.extend((0..160).map(|index| TurnItem::AssistantMessage {
        text: format!("発言 {index} {}", "折り返す長さの文章です。".repeat(1 + index % 32)),
    }));
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    check_virtual_transcript_resize_and_append(cx, root, 640.);
}

#[gpui::test]
#[ignore = "requires the event snapshot file in HISYOCODE_RESIZE_REPLAY"]
fn virtual_transcript_reaches_the_header_after_resize_in_real_replay(cx: &mut gpui::TestAppContext) {
    let path = std::env::var_os("HISYOCODE_RESIZE_REPLAY").unwrap();
    let snapshot = std::fs::read_to_string(path).unwrap();
    let records: Vec<hisyocode_core::agent::ThreadEvent> = snapshot.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let id = &records.first().unwrap().thread_id.0;
    let row = hisyocode_core::event_replay::session_from_events(id, None, &records);
    // The saved turns are completed and collapsed. Open the largest work log
    // so the replay exercises the virtual list with actual tool and message rows.
    let rows = session_list::transcript_rows(&row, TranscriptDetail::Replies, None, None);
    let (_, work_log) = rows.iter().filter_map(|item| match item {
        session_list::TranscriptRow::WorkLog { key, range, open: false, .. } => {
            Some((range.len(), *key))
        }
        _ => None,
    }).max_by_key(|(len, _)| *len).unwrap();
    let mut root = RootView::with_sessions(vec![row]);
    root.list.select(0);
    root.toggle_work_log(work_log, false);
    check_virtual_transcript_resize_and_append(cx, root, 8192.);
}

fn check_virtual_transcript_resize_and_append(cx: &mut gpui::TestAppContext, root: RootView, wheel_step: f32) {
    let (view, cx) = cx.add_window_view(|_, _| root);
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(1600.), px(720.)));
    let started = std::time::Instant::now();
    draw(cx);
    let initial_layout = started.elapsed();
    let top = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
        let top = root.detail_list.logical_scroll_top();
        (top.item_ix, top.offset_in_item)
    });
    let count = view.read_with(cx, |root, _| root.detail_list.item_count());
    assert!(count > 33, "expected a virtual transcript, got {count} list slots");
    assert_eq!(top(cx), (count, px(0.)));
    // The list width changes here while the transcript column stays capped.
    cx.simulate_resize(size(px(1280.), px(720.)));
    draw(cx);
    assert_eq!(top(cx), (count, px(0.)));
    assert!(cx.debug_bounds("transcript-latest").is_none());

    let wheel = |cx: &mut gpui::VisualTestContext, delta| {
        let detail = cx.debug_bounds("detail").unwrap();
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: gpui::point(detail.left() + px(20.), detail.center().y),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(delta))),
            ..Default::default()
        });
        draw(cx);
    };
    wheel(cx, 240.);
    let before_resize = top(cx);
    assert!(before_resize.0 < count);
    cx.simulate_resize(size(px(960.), px(720.)));
    let started = std::time::Instant::now();
    draw(cx);
    let resize_layout = started.elapsed();
    assert_eq!(top(cx), before_resize);
    assert!(cx.debug_bounds("transcript-latest").is_some());

    for _ in 0..32 {
        wheel(cx, wheel_step);
        if top(cx) == (0, px(0.)) {
            break;
        }
    }
    assert_eq!(top(cx), (0, px(0.)), "the wheel must reach the header after resizing");
    view.read_with(cx, |root, _| {
        assert!(root.detail_list.bounds_for_item(0).unwrap().size.height > px(0.));
    });

    view.update(cx, |root, cx| {
        let turn = root.list.selected_session_mut().unwrap().turns.last_mut().unwrap();
        turn.items.extend((0..40).map(|index| TurnItem::AssistantMessage {
            text: format!("追記 {index} {}", "新しく届いた文章です。".repeat(1 + index % 24)),
        }));
        turn.items.push(TurnItem::AssistantMessage { text: "```sh\necho new-end\n```".into() });
        cx.notify();
    });
    let started = std::time::Instant::now();
    draw(cx);
    let append_layout = started.elapsed();
    assert_eq!(top(cx), (0, px(0.)));
    let new_count = count + 41;
    view.read_with(cx, |root, _| {
        assert_eq!(root.detail_list.item_count(), new_count);
        assert!(root.detail_list.bounds_for_item(new_count - 1).is_none(),
            "appending offscreen should not lay out the tail while reading the header");
    });
    for _ in 0..42 {
        wheel(cx, -wheel_step);
        if top(cx) == (new_count, px(0.)) {
            break;
        }
    }
    assert_eq!(top(cx), (new_count, px(0.)));
    cx.run_until_parked();
    draw(cx);
    let code = cx.debug_bounds("transcript-code").unwrap();
    let detail = cx.debug_bounds("detail").unwrap();
    assert!(code.top() >= detail.top() && code.bottom() <= detail.bottom());

    let mut redraws = [std::time::Duration::ZERO; 7];
    for duration in &mut redraws {
        view.update(cx, |_, cx| cx.notify());
        let started = std::time::Instant::now();
        draw(cx);
        *duration = started.elapsed();
    }
    redraws.sort();
    let redraw = redraws[redraws.len() / 2];
    eprintln!("{count} rows: initial={initial_layout:?} resize={resize_layout:?} append 41={append_layout:?} redraw median={redraw:?}");
}

#[gpui::test]
fn virtual_transcript_remeasures_deferred_markdown_and_streaming_growth(cx: &mut gpui::TestAppContext) {
    let mut row = session("deferred-virtual", "長い応答", TurnStatus::Running);
    row.turns[0].items.extend((0..40).map(|index| TurnItem::AssistantMessage {
        text: if index == 20 {
            "途中の長い確認文。\n".repeat(12)
        } else {
            format!("発言 {index}")
        },
    }));
    let deferred_markdown = format!(
        "{}\n\n```sh\necho deferred-end\n```",
        format!("{}\n\n", "長い回答の本文です。折り返しと高さ計測を確認します。".repeat(8)).repeat(26),
    );
    assert!(deferred_markdown.len() > 12 * 1024);

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.simulate_resize(size(px(1600.), px(900.)));
    draw(cx);
    view.update(cx, |root, cx| {
        root.list.selected_session_mut().unwrap().turns[0].items.push(TurnItem::AssistantMessage {
            text: deferred_markdown,
        });
        cx.notify();
    });
    draw(cx);
    assert!(view.read_with(cx, |root, _| root.detail_list_key.is_some()));
    let initial_max = view.read_with(cx, |root, _| root.detail_list.max_offset_for_scrollbar().height);

    cx.run_until_parked();
    draw(cx);
    let parsed_max = view.read_with(cx, |root, _| root.detail_list.max_offset_for_scrollbar().height);
    assert!(parsed_max > initial_max + px(200.), "parsed={parsed_max:?} initial={initial_max:?}");

    let detail = cx.debug_bounds("detail").unwrap();
    let code = cx.debug_bounds("transcript-code").unwrap();
    assert!(code.top() >= detail.top() && code.bottom() <= detail.bottom(),
        "code={code:?} detail={detail:?}");
    assert!(cx.debug_bounds("transcript-latest").is_none());

    cx.simulate_event(gpui::ScrollWheelEvent {
        position: gpui::point(detail.left() + px(20.), detail.center().y),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(240.))),
        ..Default::default()
    });
    draw(cx);
    assert!(cx.debug_bounds("transcript-latest").is_some());

    view.update(cx, |root, cx| {
        let items = &mut root.list.selected_session_mut().unwrap().turns[0].items;
        if let TurnItem::AssistantMessage { text } = &mut items[40] {
            text.push_str(&format!(
                "\n\n{}\n\n| 列 |\n| --- |\n| 追記末尾 |",
                "追記の段落です。高さ増加を確認します。\n".repeat(40),
            ));
        }
        cx.notify();
    });
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    assert!(cx.debug_bounds("transcript-latest").is_some());
    let grown_max = view.read_with(cx, |root, _| root.detail_list.max_offset_for_scrollbar().height);
    assert!(grown_max > parsed_max + px(200.), "grown={grown_max:?} parsed={parsed_max:?}");
    assert!(cx.debug_bounds("transcript-table").is_none_or(|table| table.bottom() > detail.bottom()));

    let latest = cx.debug_bounds("transcript-latest").unwrap().center();
    cx.simulate_click(latest, gpui::Modifiers::default());
    draw(cx);
    let table = cx.debug_bounds("transcript-table").unwrap();
    assert!(table.top() >= detail.top() && table.bottom() <= detail.bottom(),
        "table={table:?} detail={detail:?}");
    view.read_with(cx, |root, _| {
        assert_eq!(root.detail_list.logical_scroll_top().item_ix, root.detail_list.item_count());
    });

    // 途中の行を読んでいる最中に内容が更新されても、行内の読みかけ位置を先頭へ戻さない。
    view.update(cx, |root, cx| {
        root.detail_list.scroll_to(gpui::ListOffset { item_ix: 21, offset_in_item: px(25.) });
        cx.notify();
    });
    draw(cx);
    view.update(cx, |root, cx| {
        if let TurnItem::AssistantMessage { text } = &mut root.list.selected_session_mut().unwrap().turns[0].items[20] {
            text.push_str("\n更新行を追加");
        }
        cx.notify();
    });
    draw(cx);
    view.read_with(cx, |root, _| {
        let top = root.detail_list.logical_scroll_top();
        assert_eq!(top.item_ix, 21);
        assert_eq!(top.offset_in_item, px(25.));
    });
}

#[gpui::test]
fn joined_reply_keeps_its_text_when_a_new_fragment_arrives(cx: &mut gpui::TestAppContext) {
    let paragraph = "空の思考を挟んで続く返答です。**強調**も入れて、短い素の文とは別に扱います。";
    let mut row = session("joined-flicker", "続く返答", TurnStatus::Running);
    row.turns[0].items = vec![TurnItem::AssistantMessage { text: paragraph.into() }];
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    draw(cx);
    cx.run_until_parked();
    draw(cx);
    let mut height = cx.debug_bounds("assistant-message").unwrap().size.height;
    for fragment in 0..3 {
        view.update(cx, |root, cx| {
            root.list.selected_session_mut().unwrap().turns[0].items.extend([
                TurnItem::Reasoning { text: String::new() },
                TurnItem::AssistantMessage { text: format!("\n\n{fragment} 番目の続きです。{paragraph}") },
            ]);
            cx.notify();
        });
        // Draw before the background parse can run.
        draw(cx);
        assert!(cx.debug_bounds("transcript-prose-line").is_some(), "fragment {fragment} blanked the reply");
        assert!(cx.debug_bounds("assistant-message").unwrap().size.height >= height);
        cx.run_until_parked();
        draw(cx);
        let grown = cx.debug_bounds("assistant-message").unwrap().size.height;
        assert!(grown > height);
        height = grown;
    }
}

#[gpui::test]
fn confirmed_prompt_keeps_the_pending_bubble(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("sent.png");
    image::RgbImage::new(20, 10).save(&png).unwrap();
    let text = "送った発言は、受け取りが確認できても同じ吹き出しのまま表示し続けます。\n二行目もそのまま残ります。";
    for (agent, images) in [(AgentKind::Codex, vec![]), (AgentKind::Claude, vec![]), (AgentKind::Codex, vec![png])] {
        let mut row = session("confirmed-flicker", "送信", TurnStatus::Running);
        row.agent = agent;
        row.turns[0].items = vec![TurnItem::AssistantMessage { text: "前の返答".into() }];
        let key = ThreadKey::of(&row);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        draw(cx);
        let started = view.update(cx, |root, cx| {
            root.show_pending_prompt(&key, text, &images, false).unwrap();
            cx.notify();
            cx.background_executor().now()
        });
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        let height = cx.debug_bounds("user-message-bubble").unwrap().size.height;
        let thumb = cx.debug_bounds("transcript-attachment-thumb").map(|bounds| bounds.size);
        assert_eq!(thumb.is_some(), !images.is_empty());
        cx.executor().advance_clock(crate::theme::MOTION_FAST);
        view.update(cx, |root, cx| {
            let items = &mut root.list.selected_session_mut().unwrap().turns[0].items;
            items.push(TurnItem::UserMessage { text: text.into() });
            items.extend(images.iter().map(|path| TurnItem::Attachment { path: path.clone() }));
            cx.notify();
        });
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.pending_prompts.contains_key(&key));
            assert!(root.transcript_entrances.values().all(|&at| at <= started), "the bubble faded in again");
        });
        assert!(cx.debug_bounds("transcript-prose-line").is_some(), "the confirmed bubble is empty");
        assert!(cx.debug_bounds("user-message-bubble").unwrap().size.height >= height);
        assert_eq!(cx.debug_bounds("transcript-attachment-thumb").map(|bounds| bounds.size), thumb);
    }
}

#[gpui::test]
fn attached_image_stays_decoded_across_fades_and_scrolling(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("attached.png");
    image::RgbImage::new(640, 480).save(&png).unwrap();
    let mut row = session("attachment-flicker", "画像", TurnStatus::Completed);
    row.turns[0].items = vec![
        TurnItem::UserMessage { text: "この画像を見て".into() },
        TurnItem::Attachment { path: png.clone() },
    ];
    row.turns[0].items.extend((0..60).map(|index| TurnItem::AssistantMessage { text: format!("発言 {index}") }));
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
    let scroll = |cx: &mut gpui::VisualTestContext, item_ix| {
        view.update(cx, |root, cx| {
            root.detail_list.scroll_to(gpui::ListOffset { item_ix, offset_in_item: px(0.) });
            cx.notify();
        });
        draw(cx);
    };
    draw(cx);
    scroll(cx, 0);
    cx.run_until_parked();
    draw(cx);
    let ready = |cx: &mut gpui::VisualTestContext| cx.update(|_, cx| crate::transcript::image::attachment_ready(&png, cx));
    assert!(ready(cx), "the attachment never loaded");
    let decodes = cx.update(|_, cx| crate::transcript::image::test_decodes(cx));

    // The opening fade ends and its wrapper goes away.
    cx.executor().advance_clock(crate::theme::MOTION_BASE);
    draw(cx);
    assert!(ready(cx));
    scroll(cx, 61);
    scroll(cx, 0);
    assert!(cx.debug_bounds("transcript-attachment-thumb").is_some());
    assert!(ready(cx), "returning to the attachment loads it again");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| crate::transcript::image::test_decodes(cx)), decodes);
}

#[gpui::test]
fn typing_with_a_long_transcript_and_open_panel(cx: &mut gpui::TestAppContext) {
    let mut row = if let Some(path) = std::env::var_os("HISYOCODE_COMPOSER_REPLAY") {
        let events: Vec<hisyocode_core::agent::ThreadEvent> = std::fs::read_to_string(path)
            .unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        hisyocode_core::event_replay::session_from_events(&events[0].thread_id.0, None, &events)
    } else {
        let mut row = session("typing-replay", "入力の計測", TurnStatus::Running);
        row.turns[0].items.extend((0..600).map(|index| TurnItem::AssistantMessage {
            text: format!("## 手順 {index}\n\n本文の説明と **強調**\n\n```sh\nprintf '%s' value\n```"),
        }));
        row
    };
    // Keep the work rows visible, as in an active conversation.
    for turn in &mut row.turns {
        turn.status = TurnStatus::Running;
    }
    let (layer, cx) = cx.add_window_view(|_, cx| {
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Diff);
        root.focus = Focus::Composer;
        let root = cx.new(|_| root);
        TurnSpinnerWindow::new(root, cx)
    });
    let view = layer.read_with(cx, |layer, _| layer.root.clone());
    cx.simulate_resize(size(px(1600.), px(1000.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, app| window.draw(app).clear());
    cx.update(ui_diagnostics::draw_for_bounds);
    let close_panel = cx.debug_bounds("right-panel-close").unwrap().center();
    cx.run_until_parked();
    cx.simulate_keystrokes("a");
    draw(cx);
    let rows = view.read_with(cx, |root, _| root.detail_list.item_count());
    assert!(rows >= 250, "transcript rows: {rows}");
    let mut samples = BTreeMap::<_, Vec<_>>::new();
    for _ in 0..31 {
        let start = std::time::Instant::now();
        let input_spans = ui_diagnostics::measure_frame(|| cx.simulate_keystrokes("a"));
        samples.entry("input").or_default().push(start.elapsed());
        let start = std::time::Instant::now();
        let draw_spans = ui_diagnostics::measure_frame(|| draw(cx));
        samples.entry("frame.total").or_default().push(start.elapsed());
        assert!(draw_spans.iter().any(|&(name, _)| name == "render.composer"));
        for &(name, _) in input_spans.iter().chain(&draw_spans) {
            assert!(!(name.starts_with("render.transcript") || name.starts_with("render.sidebar")
                || name == "render.right_panel"),
                "background view re-rendered during typing: {name}");
        }
        for (name, duration) in draw_spans {
            samples.entry(name).or_default().push(duration);
        }
    }
    assert_eq!(view.read_with(cx, |root, _| root.composer.draft.len()), 32);
    eprintln!("composer typing rows={rows}");
    for (name, mut durations) in samples {
        durations.sort();
        let n = durations.len();
        eprintln!("{name:24} n={n:3} p50={:7.3}ms p95={:7.3}ms",
            durations[n / 2].as_secs_f64() * 1000.,
            durations[(n * 95).div_ceil(100) - 1].as_secs_f64() * 1000.);
    }
    let update_spans = ui_diagnostics::measure_frame(|| {
        view.update(cx, |root, cx| {
            root.list.selected_session_mut().unwrap().turns.last_mut().unwrap()
                .items.push(TurnItem::AssistantMessage { text: "新着の発言".into() });
            cx.notify();
        });
        draw(cx);
    });
    assert!(update_spans.iter().any(|&(name, _)| name == "render.transcript"));
    assert_eq!(view.read_with(cx, |root, _| root.detail_list.item_count()), rows + 1);
    draw(cx);
    cx.simulate_click(close_panel, gpui::Modifiers::default());
    assert!(view.read_with(cx, |root, _| root.panel_tab().is_none()));
}

#[gpui::test]
#[ignore = "requires the owner's event snapshot in HISYOCODE_REPLAY_HOME"]
fn real_replay_frame_budget(cx: &mut gpui::TestAppContext) {
    let home = std::path::PathBuf::from(std::env::var_os("HISYOCODE_REPLAY_HOME").unwrap());
    let rows = session_list::load_owned(&home, None).sessions;
    let index = rows.iter().position(|session| session.id.0 == "h-22f4cab700000001").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(rows);
        root.list.select(index);
        root.desktop_services = true;
        root
    });
    cx.simulate_resize(size(px(960.), px(720.)));
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    draw(cx);
    cx.run_until_parked();
    let mut measurements = Vec::new();
    for _ in 0..31 {
        view.update(cx, |_, cx| cx.notify());
        let start = std::time::Instant::now();
        draw(cx);
        measurements.push(start.elapsed());
    }
    measurements.sort();
    let p95 = measurements[29];
    let rows = view.read_with(cx, |root, _| root.detail_list.item_count());
    eprintln!("real replay rows={rows} frame p50={:?} p95={p95:?} max={:?}", measurements[15], measurements[30]);
    assert!(rows > 32, "long transcript should use a virtual list");
    assert!(p95 < std::time::Duration::from_micros(16_667), "60 Hz frame budget: {p95:?}");
}

#[test]
fn detail_follows_new_messages_only_while_at_the_bottom() {
    let follow = DetailFollow::default();
    let key = Some("a".to_string());
    // 開いた直後は下端へ。
    assert!(follow.step(key.clone(), 0.0, 0.0));
    // 次のレイアウトに入る前に、今の下端にいるかを判定する。
    assert!(follow.step(key.clone(), -300.0, 300.0));
    assert!(follow.step(key.clone(), -600.0, 600.0));
    // 利用者が上へ戻ったりツールを開いたりしたら動かさない。
    assert!(!follow.step(key.clone(), -590.0, 600.0));
    assert!(!follow.step(key.clone(), -100.0, 900.0));
    follow.keep_offset();
    assert!(!follow.step(key.clone(), -900.0, 900.0));
    // 下端へ戻れば再び追従する。
    assert!(follow.step(key.clone(), -900.0, 900.0));
    // 別の会話を選んだら、上にいても下端から始める。
    assert!(!follow.step(key.clone(), -100.0, 900.0));
    assert!(follow.step(Some("b".to_string()), -100.0, 900.0));
}
