use super::*;

#[test]
fn owned_watcher_publishes_a_title_preview_before_replaying_its_body() {
    let home = tempfile::tempdir().unwrap();
    let id = "h-owned-live-preview";
    let native = "native-session-preview";
    event_replay::persist(home.path(), &owned_event(id, 1, AgentEvent::Started {
        native_session_id: native.into(), model: "model".into(),
    }), Some(&MetaHint {
        agent: "codex".into(), title: Some("保存済みの表示名".into()), ..Default::default()
    })).unwrap();
    event_replay::append(home.path(), &owned_event(id, 2, AgentEvent::TurnStarted { turn_id: "turn".into() })).unwrap();

    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let preview = watcher.results.previews.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(preview.id.0, id);
    assert_eq!(preview.title.as_deref(), Some("保存済みの表示名"));
    assert_eq!(preview.agent, AgentKind::Codex);
    assert!(preview.turns.is_empty(), "a title preview must not replay the conversation body");
    assert_eq!(event_replay::load_meta(home.path(), id).unwrap().native_session_id.as_deref(), Some(native));
}

#[gpui::test]
fn owned_title_previews_open_detail_before_the_initial_list_is_ready(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let id = "h-owned-title-preview";
    seed_owned_thread(home.path(), id);
    event_replay::append(home.path(), &owned_event(id, 2, AgentEvent::Item {
        turn_id: "turn".into(), item_id: "body".into(), phase: ItemPhase::Completed,
        kind: ItemKind::UserMessage, text: "プレビューから開いた本文".into(), exit_code: None, outcome: None,
    })).unwrap();

    let watcher_home = tempfile::tempdir().unwrap();
    let mut watcher = OwnedWatcher::start(watcher_home.path().to_owned(), None).unwrap();
    let latest = Arc::new(Mutex::new(None));
    let (wake_tx, wake) = mpsc::sync_channel(1);
    let (preview_tx, previews) = mpsc::channel();
    watcher.results = OwnedResults { latest: latest.clone(), wake, previews };
    let first_meta = event_replay::load_meta(home.path(), id).unwrap();
    assert_eq!(first_meta.agent, "claude");
    assert_eq!(first_meta.title.as_deref(), Some(id));
    let first = event_replay::session_from_events(id, Some(&first_meta), &[]);
    let mut second_meta = first_meta.clone();
    second_meta.thread_id = "h-owned-title-preview-2".into();
    second_meta.title = Some("2つ目の保存済みタイトル".into());
    let second = event_replay::session_from_events(&second_meta.thread_id, Some(&second_meta), &[]);
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(Vec::new());
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root
    });

    view.update(cx, |root, cx| {
        root.init_window_regions(cx);
        root.open_deep_link(&deep_link::thread_url(&ThreadKey::of(&first))).unwrap();
        assert!(root.pending_deep_link.is_some());
    });
    preview_tx.send(second.clone()).unwrap();
    view.update(cx, |root, cx| root.poll_owned_list(cx));
    view.read_with(cx, |root, _| {
        assert!(root.pending_deep_link.is_some(), "another title must not consume the link");
        assert!(root.refresh.owned_previews.contains_key(&ThreadKey::of(&second)));
    });
    let log = hisyocode_core::events::log_path(home.path(), id).unwrap();
    let owner = std::fs::OpenOptions::new().read(true).write(true).create(true).open(log.with_extension("lease")).unwrap();
    owner.lock().unwrap();
    preview_tx.send(first.clone()).unwrap();
    view.update(cx, |root, cx| root.poll_owned_list(cx));
    view.read_with(cx, |root, _| {
        let key = ThreadKey::of(&first);
        assert!(root.pending_deep_link.is_none(), "the title must open the link without a refresh tick");
        assert_eq!(root.selected_key(), Some(key.clone()));
        assert_eq!(first.title.as_deref(), Some(id));
        assert_eq!(root.refresh.revision, 0, "the complete list must still be pending");
        assert!(root.refresh.owned_previews.contains_key(&key));
        let sidebar = root.compute_sidebar_index();
        assert!(sidebar.layout.0.iter().flat_map(|(_, _, keys)| keys).any(|sidebar_key| sidebar_key == &key),
            "the preview must be present under its actual sidebar key");
    });
    view.update(cx, |root, _| {
        let selected = root.selected_key();
        assert!(root.external_writer_active_for(&ThreadKey::of(&first)));
        root.run_thread_menu_action(&ThreadKey::of(&second), "thread.pin").unwrap();
        assert!(!root.external_writer_active_for(&ThreadKey::of(&second)));
        assert_eq!(root.selected_key(), selected, "acting on the second preview must not change selection");
        assert!(root.sidebar.store.threads[&ThreadKey::of(&second)].pin.is_some());
    });

    // Selection must start loading without a window draw or periodic refresh.
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.list.selected_session().unwrap().id.0, id);
        assert_eq!(root.list.selected_session().unwrap().title.as_deref(), Some(id));
        assert_eq!(root.list.selected_detail().unwrap().turns[0].items.iter().find_map(|item|
            match item { TurnItem::UserMessage { text, .. } => Some(text.as_str()), _ => None }),
            Some("プレビューから開いた本文"));
        assert!(root.refresh.owned_watcher.as_ref().unwrap().histories.lock().unwrap().entries.is_empty(),
            "the detail must come from the normal refresh path while the watcher cache is empty");
    });

    drop(owner);
    *latest.lock().unwrap() = Some(OwnedUpdate {
        list: SessionList::new(vec![first.clone(), second.clone()]), changed: BTreeSet::new(),
    });
    wake_tx.send(()).unwrap();
    view.update(cx, |root, cx| root.poll_owned_list(cx));
    view.read_with(cx, |root, _| {
        assert_eq!(root.refresh.revision, 1);
        assert!(root.refresh.owned_previews.is_empty());
        assert!(!root.external_writer_active_for(&ThreadKey::of(&first)));
        assert_eq!(root.list.sessions.iter().filter(|session| session.id.0 == id).count(), 1);
        assert_eq!(root.list.sessions.iter().find(|session| session.id.0 == id).unwrap().title.as_deref(), Some(id));
        assert_eq!(root.list.sessions.iter().find(|session| session.id.0 == second.id.0).unwrap().title.as_deref(), Some("2つ目の保存済みタイトル"));
        assert_eq!(root.selected_key(), Some(ThreadKey::of(&first)));
        assert!(root.list.selected_detail().is_some());
    });
}

fn owned_event(id: &str, seq: u64, event: AgentEvent) -> ThreadEvent {
    ThreadEvent { thread_id: ThreadId(id.into()), seq, at_ms: seq, event }
}

fn seed_owned_thread(home: &Path, id: &str) {
    event_replay::persist(home, &owned_event(id, 1, AgentEvent::TurnStarted {
        turn_id: "turn".into(),
    }), Some(&MetaHint {
        agent: "claude".into(), title: Some(id.into()), ..Default::default()
    })).unwrap();
}

fn codex_detail_fixture(home: &Path, rows_after_image: usize) -> (RootView, String) {
    use hisyocode_core::session::conversation_image::ConversationImage;
    use base64::Engine as _;
    use std::io::Write;
    use hisyocode_core::agent::TurnOutcome;

    let id = "h-owned-codex-images";
    let native = "01990000-0000-7000-8000-000000000003";
    event_replay::persist(home, &owned_event(id, 1, AgentEvent::Started {
        native_session_id: native.into(), model: "model".into(),
    }), Some(&MetaHint { agent: "codex".into(), ..Default::default() })).unwrap();
    let old_image = home.join("chart.png");
    image::RgbImage::from_pixel(7, 5, image::Rgb([0, 0, 255])).save(&old_image).unwrap();
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(19, 11, image::Rgb([255, 0, 0]))
        .write_to(&mut png, image::ImageFormat::Png).unwrap();
    let embedded = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
    for (seq, event) in [
        AgentEvent::TurnStarted { turn_id: "turn".into() },
        AgentEvent::Item {
            turn_id: "turn".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage, text: "本文は先に見えます".into(), exit_code: None, outcome: None,
        },
        AgentEvent::OutputImages {
            turn_id: "turn".into(), item_id: "view-one".into(), tool: true,
            images: vec![ConversationImage::reference(&old_image.to_string_lossy(), "")],
        },
    ].into_iter().enumerate() {
        event_replay::append(home, &owned_event(id, seq as u64 + 2, event)).unwrap();
    }
    for index in 0..rows_after_image {
        event_replay::append(home, &owned_event(id, index as u64 + 5, AgentEvent::Item {
            turn_id: "turn".into(), item_id: format!("after-image-{index}"), phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage, text: format!("下に続く本文 {index}"),
            exit_code: None, outcome: None,
        })).unwrap();
    }
    event_replay::append(home, &owned_event(id, rows_after_image as u64 + 5, AgentEvent::TurnCompleted {
        turn_id: "turn".into(), outcome: TurnOutcome::Completed,
    })).unwrap();
    let native_dir = home.join(".codex/sessions");
    std::fs::create_dir_all(&native_dir).unwrap();
    let mut native_log = std::fs::File::create(native_dir.join(format!("rollout-test-{native}.jsonl"))).unwrap();
    writeln!(native_log, r#"{{"type":"response_item","payload":{{"type":"custom_tool_call","name":"exec","call_id":"call"}}}}"#).unwrap();
    let file_url = reqwest::Url::from_file_path(&old_image).unwrap().to_string();
    writeln!(native_log, "{}", serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"ImageView","id":"view-one","path":file_url}}})).unwrap();
    writeln!(native_log, "{}", serde_json::json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call","output":[{"type":"input_image","image_url":format!("data:image/png;base64,{embedded}")}]}})).unwrap();

    let watcher = OwnedWatcher::start(home.to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let mut root = RootView::with_sessions(list.sessions);
    root.desktop_services = true;
    root.refresh.revision = 1;
    root.refresh.home = Some(home.to_owned());
    root.refresh.owned_watcher = Some(watcher);
    (root, embedded)
}

#[gpui::test]
fn owned_codex_detail_shows_text_before_the_background_image_scan(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::session::conversation_image::ImageSource;
    use session_list::TranscriptRow;

    let home = tempfile::tempdir().unwrap();
    let (root, expected_image) = codex_detail_fixture(home.path(), 40);
    let on_disk = std::fs::read(home.path().join("chart.png")).unwrap();
    use base64::Engine as _;
    let embedded_bytes = base64::engine::general_purpose::STANDARD.decode(&expected_image).unwrap();
    assert_ne!(on_disk, embedded_bytes, "the stale local image must differ from the native image");
    let executor = cx.executor();
    let (view, cx) = cx.add_window_view(|_, _| root);
    super::owned_history::select_thread(&view, cx, 440.);
    view.update(cx, |root, cx| root.refresh_detail(cx));
    while !view.read_with(cx, |root, _| root.list.selected_detail().is_some()) {
        assert!(executor.tick(), "Codex detail did not apply before image restoration");
    }
    assert!(!view.read_with(cx, |root, _| root.refresh.detail_busy), "initial detail apply stayed busy");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let (work_row, pending_stamp, top) = view.read_with(cx, |root, _| {
        assert!(root.detail_list_key.is_some(), "fixture must use the virtualized transcript list");
        let detail = root.list.selected_detail().unwrap();
        let text_item = detail.turns[0].items.iter().position(|item|
            matches!(item, TurnItem::UserMessage { text, .. } if text == "本文は先に見えます")).unwrap();
        assert!(root.markdown_cache.borrow().row_versions(&ThreadKey::of(detail), (detail.turns[0].index, text_item)).0.is_some(),
            "the first body row was not prepared for drawing");
        assert!(detail.turns[0].items.iter().any(|item| matches!(item, TurnItem::OutputImages { tool: true, images, .. } if images.is_empty())));
        let work_row = root.detail_rows.iter().position(|row| matches!(row,
            TranscriptRow::WorkImages { slots, .. } if matches!(slots.as_slice(), [crate::transcript::image::ThumbnailSlot::Pending]))).unwrap();
        let stamp = root.detail_row_stamps[work_row];
        let top = gpui::ListOffset { item_ix: 20, offset_in_item: px(7.) };
        (work_row, stamp, top)
    });
    view.update(cx, |root, _| root.detail_list.scroll_to(gpui::ListOffset {
        item_ix: work_row + 1, offset_in_item: px(0.),
    }));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let pending_height = view.read_with(cx, |root, _| root.detail_list.bounds_for_item(work_row + 1)
        .expect("pending work image row was not measured").size.height);
    view.update(cx, |root, _| root.detail_list.scroll_to(top));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let scroll_before = view.read_with(cx, |root, _| root.detail_list.logical_scroll_top());
    assert!(view.read_with(cx, |root, _| root.detail_list.bounds_for_item(work_row + 1).is_none()),
        "work image row should be outside the viewport before restoration");
    view.read_with(cx, |root, _| {
        assert_eq!(root.detail_row_stamps[work_row], pending_stamp);
    });
    executor.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| {
        let detail = root.list.selected_detail().unwrap();
        assert!(detail.turns[0].items.iter().any(|item| matches!(item, TurnItem::OutputImages { tool: true, images, .. }
            if images.len() == 1 && images[0].source == ImageSource::Base64(expected_image.clone().into()))));
        let ready_row = root.detail_rows.iter().position(|row| matches!(row, TranscriptRow::WorkImages { slots, .. }
            if matches!(slots.as_slice(), [crate::transcript::image::ThumbnailSlot::Embedded(Some((19, 11)))]))).unwrap();
        assert_eq!(ready_row, work_row);
        assert_ne!(root.detail_row_stamps[ready_row], pending_stamp, "restored work image did not change its row stamp");
        let restored_row = root.detail_rows[ready_row].clone();
        let mut stale_row = restored_row.clone();
        if let TranscriptRow::WorkImages { slots, .. } = &mut stale_row {
            slots[0] = crate::transcript::image::ThumbnailSlot::Reference;
        }
        let embedded_stamp = root.detail_row_stamps(&[restored_row], None)[0];
        let stale_reference_stamp = root.detail_row_stamps(&[stale_row], None)[0];
        assert_ne!(embedded_stamp, stale_reference_stamp, "offscreen Reference-to-Embedded transition must change its row stamp");
        let scroll_after = root.detail_list.logical_scroll_top();
        assert_eq!(scroll_after.item_ix, scroll_before.item_ix, "image restoration moved the reading position");
        assert_eq!(scroll_after.offset_in_item, scroll_before.offset_in_item, "image restoration shifted the reading position");
    });
    view.update(cx, |root, _| root.detail_list.scroll_to(gpui::ListOffset {
        item_ix: work_row + 1, offset_in_item: px(0.),
    }));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let restored_height = view.read_with(cx, |root, _| root.detail_list.bounds_for_item(work_row + 1)
        .expect("restored work image row was not measured").size.height);
    assert_ne!(pending_height, restored_height, "restored image did not update its reserved row height");
}

#[gpui::test]
fn owned_codex_image_restore_keeps_short_transcript_read_position(cx: &mut gpui::TestAppContext) {
    use session_list::TranscriptRow;

    let home = tempfile::tempdir().unwrap();
    let (root, expected_image) = codex_detail_fixture(home.path(), 20);
    let executor = cx.executor();
    let (view, cx) = cx.add_window_view(|_, _| root);
    super::owned_history::select_thread(&view, cx, 440.);
    view.update(cx, |root, cx| root.refresh_detail(cx));
    while !view.read_with(cx, |root, _| root.list.selected_detail().is_some()) {
        assert!(executor.tick(), "Codex detail did not apply before image restoration");
    }
    view.read_with(cx, |root, _| {
        let detail = root.list.selected_detail().unwrap();
        assert!(detail.turns[0].items.iter().any(|item|
            matches!(item, TurnItem::UserMessage { text, .. } if text == "本文は先に見えます")));
        assert!(detail.turns[0].items.iter().any(|item|
            matches!(item, TurnItem::OutputImages { tool: true, images, .. } if images.is_empty())));
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let image_top = view.read_with(cx, |root, _| {
        assert!(root.detail_list_key.is_none(), "short transcript should use the non-virtualized view");
        assert!(root.detail_scroll.max_offset().height > px(0.), "transcript should extend below the viewport");
        let rows = &root.presented_transcript.as_ref().unwrap().1;
        let image_row = rows.iter().position(|row| matches!(row, TranscriptRow::WorkImages { .. })).unwrap();
        assert!(matches!(&rows[image_row], TranscriptRow::WorkImages { slots, .. }
            if matches!(slots.as_slice(), [crate::transcript::image::ThumbnailSlot::Pending])));
        assert!(image_row < 10, "the chosen reading position must be below the image row");
        assert!(root.detail_row_tops.len() > 10, "the drawn rows did not include the reading position");
        root.detail_row_tops[10]
    });
    view.update(cx, |root, _| root.detail_scroll.set_offset(gpui::point(px(0.), -image_top - px(7.))));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let (left_following_tail, scroll_offset) = view.read_with(cx, |root, _| {
        (root.detail_scroll.offset().y + root.detail_scroll.max_offset().height > px(1.), root.detail_scroll.offset().y)
    });
    assert!(left_following_tail, "reading position should be away from the transcript tail");
    assert_eq!(scroll_offset, -image_top - px(7.), "the requested in-row reading position was not reached");

    executor.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| {
        assert!(root.detail_list_key.is_some(), "restored short transcript should use the virtual list state");
        let detail = root.list.selected_detail().unwrap();
        assert!(detail.turns[0].items.iter().any(|item|
            matches!(item, TurnItem::OutputImages { tool: true, images, .. }
                if images.len() == 1 && matches!(&images[0].source,
                    hisyocode_core::session::conversation_image::ImageSource::Base64(data) if data.as_ref() == expected_image.as_str()))));
        assert!(!root.refresh.detail_busy, "restored detail is still busy");
        let top = root.detail_list.logical_scroll_top();
        assert_eq!(top.item_ix, 11, "row index must account for the list header");
        assert_eq!(top.offset_in_item, px(7.), "reading position moved while the offscreen image loaded");
    });
}

#[gpui::test]
fn thread_updates_do_not_reload_the_data_settings(cx: &mut gpui::TestAppContext) {
    let view = cx.new(|_| RootView::with_sessions(Vec::new()));
    view.update(cx, |root, _| {
        root.settings.open = true;
        root.settings.select_page(crate::settings::Page::Data);
        let before = root.settings_request();
        root.refresh.revision += 1;
        assert!(root.settings_request() == before);
    });
}

#[gpui::test]
fn storage_is_measured_when_opened_and_after_a_cleanup(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(Vec::new());
        root.refresh.home = Some(home.path().to_owned());
        root.settings.open = true;
        root.settings.select_page(crate::settings::Page::Data);
        root
    });
    let read = |cx: &mut gpui::TestAppContext| {
        view.update(cx, |root, cx| root.refresh_frame(cx));
        cx.run_until_parked();
        view.read_with(cx, |root, _| root.refresh.frame.settings.measured.as_ref().unwrap().storage[0].1.clone())
    };
    let first = read(cx);
    view.update(cx, |root, _| {
        root.refresh.revision += 1;
        root.usage_page.data_revision += 1;
    });
    assert!(Arc::ptr_eq(&first, &read(cx)));
    view.update(cx, |root, _| root.settings.data_generation += 1);
    assert!(!Arc::ptr_eq(&first, &read(cx)));
}

#[gpui::test]
fn a_failed_account_read_keeps_the_settings_choices(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let profiles = home.path().join(".hisyocode/codex-profiles");
    std::fs::create_dir_all(profiles.join("work")).unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(Vec::new());
        root.refresh.home = Some(home.path().to_owned());
        root.settings.open = true;
        root.settings.select_page(crate::settings::Page::Providers);
        root
    });
    let read = |cx: &mut gpui::TestAppContext| {
        view.update(cx, |root, cx| root.refresh_frame(cx));
        cx.run_until_parked();
        view.read_with(cx, |root, _| root.refresh.frame.accounts.get("codex").cloned())
    };
    assert_eq!(read(cx), Some(vec!["work".to_owned()]));
    std::fs::remove_dir_all(&profiles).unwrap();
    std::fs::write(&profiles, "").unwrap();
    assert_eq!(read(cx), Some(vec!["work".to_owned()]));
    std::fs::remove_file(&profiles).unwrap();
    assert_eq!(read(cx), Some(Vec::new()));
}

#[gpui::test]
fn model_picker_loads_preferences_while_the_settings_frame_is_busy(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let view = cx.new(|_| {
        let mut root = RootView::new();
        root.refresh.home = Some(home.path().to_owned());
        root.refresh.frame_busy = true;
        root.open_model_picker();
        root
    });
    view.update(cx, |root, cx| root.sync_settings_data(cx));
    cx.run_until_parked();
    view.update(cx, |root, _| {
        assert!(root.refresh.frame_busy);
        assert_eq!(
            root.refresh.frame.model_prefs.as_ref().map(|(generation, _)| *generation),
            Some(root.settings.data_generation),
        );
    });
}

#[gpui::test]
fn returning_to_owned_thread_while_another_detail_loads_restores_its_body(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let a_id = "h-return-a";
    let b_id = "h-return-b";
    for id in [a_id, b_id] {
        seed_owned_thread(home.path(), id);
        event_replay::append(home.path(), &owned_event(id, 2, AgentEvent::Item {
            turn_id: "turn".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage, text: id.into(), exit_code: None, outcome: None,
        })).unwrap();
    }
    event_replay::append(home.path(), &owned_event(b_id, 3, AgentEvent::Attachment {
        path: "input.png".into(),
    })).unwrap();
    let mut root = RootView::new();
    root.load_phone_test_home(home.path().to_owned());
    let key = |id| ThreadKey::of(root.list.sessions.iter().find(|session| session.id.0 == id).unwrap());
    let (a, b) = (key(a_id), key(b_id));
    root.desktop_services = true;
    root.select_key(&a);
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| root.refresh_detail(cx));
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert!(root.list.selected_detail().is_some());
        root.select_key(&b);
        root.refresh_detail(cx);
        assert!(root.refresh.detail_busy);
        assert!(root.list.selected_session().unwrap().turns[0].items.iter()
            .any(|item| matches!(item, TurnItem::Attachment { .. })));
        let _ = root.render_detail(px(800.), cx);
        assert!(root.presented_transcript.is_none(), "sidebar summary rendered as history");
        root.select_key(&a);
        root.refresh_detail(cx);
        assert!(root.refresh.detail_busy);
        let detail = root.list.selected_detail().unwrap();
        assert_eq!(detail.turns[0].items, [TurnItem::UserMessage { text: a_id.into() }]);
        assert!(root.owned_transcript_plan(detail).is_some());
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let detail = root.list.selected_detail().unwrap();
        assert_eq!(detail.id.0, a_id);
        assert_eq!(detail.turns[0].items, [TurnItem::UserMessage { text: a_id.into() }]);
        let cache = root.refresh.owned_watcher.as_ref().unwrap().histories.lock().unwrap();
        assert_eq!(cache.selected.as_deref(), Some(a_id));
    });
    view.update(cx, |root, cx| {
        root.select_key(&b);
        root.refresh_detail(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert_eq!(root.list.selected_detail().unwrap().id.0, b_id);
        root.select_key(&a);
        root.refresh_detail(cx);
        assert!(root.refresh.detail_busy);
        assert_eq!(root.list.selected_detail().unwrap().turns[0].items,
            [TurnItem::UserMessage { text: a_id.into() }]);
    });
    cx.run_until_parked();
}

#[gpui::test]
fn failed_owned_detail_does_not_retry_until_selection_or_revision_changes(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    for id in ["h-failed", "h-other"] {
        seed_owned_thread(home.path(), id);
    }
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let initial = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let mut root = RootView::with_sessions(initial.sessions);
    root.list.select(root.list.sessions.iter().position(|session| session.id.0 == "h-failed").unwrap());
    root.desktop_services = true;
    root.refresh.home = Some(home.path().to_owned());
    root.refresh.owned_watcher = Some(watcher);
    let failed_key = root.selected_key().unwrap();
    let log = hisyocode_core::events::log_path(home.path(), "h-failed").unwrap();
    std::fs::remove_file(log).unwrap();

    let view = cx.new(|_| root);
    view.update(cx, |root, cx| root.refresh_detail(cx));
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert!(!root.refresh.detail_busy);
        assert_eq!(root.refresh.detail_failed, Some((failed_key.clone(), root.refresh.detail_source_revision)));
    });

    for _ in 0..4 {
        view.update(cx, |root, cx| root.refresh_detail(cx));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert!(!root.refresh.detail_busy);
            assert!(root.refresh.detail_failed.is_some());
        });
    }

    view.update(cx, |root, cx| {
        let other = root.list.sessions.iter().position(|session| session.id.0 == "h-other").unwrap();
        root.list.select(other);
        root.refresh_detail(cx);
        assert!(root.refresh.detail_busy);
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.list.selected_detail().unwrap().id.0, "h-other");
        assert!(root.refresh.detail_failed.is_none());
    });
}

#[gpui::test]
fn selected_reply_arrives_while_another_history_holds_up_the_list(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let (selected, other) = ("h-open", "h-busy");
    for id in [selected, other] {
        seed_owned_thread(home.path(), id);
    }
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let initial = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let busy = watcher.histories.lock().unwrap().shared_replay(other).unwrap();
    let notify = watcher._watcher.change_notifier();
    let mut root = RootView::with_sessions(initial.sessions);
    root.list.select(root.list.sessions.iter().position(|session| session.id.0 == selected).unwrap());
    root.desktop_services = true;
    root.refresh.revision = 1;
    root.refresh.home = Some(home.path().to_owned());
    root.refresh.owned_watcher = Some(watcher);
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| root.refresh_detail(cx));
    cx.run_until_parked();

    let held = busy.lock().unwrap();
    for id in [other, selected] {
        event_replay::append(home.path(), &owned_event(id, 2, AgentEvent::Item {
            turn_id: "turn".into(), item_id: "reply".into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: id.into(), exit_code: None, outcome: None,
        })).unwrap();
        notify(hisyocode_core::watch::OwnedChanges { ids: BTreeSet::from([id.to_owned()]), full: false });
    }
    view.update(cx, |root, cx| {
        root.poll_owned_list(cx);
        root.refresh_detail(cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let detail = root.list.selected_detail().unwrap();
        assert_eq!(detail.turns[0].items, [TurnItem::AssistantMessage { text: selected.into() }]);
        assert_eq!(root.refresh.revision, 1);
    });
    drop(held);
    view.read_with(cx, |root, _| {
        let results = &root.refresh.owned_watcher.as_ref().unwrap().results;
        let list = results.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(list.sessions.iter().find(|session| session.id.0 == other).unwrap().updated_at, Some(2));
    });
}

#[gpui::test]
fn changed_background_thread_invalidates_its_cached_usage(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let a_id = "h-usage-a";
    let b_id = "h-usage-b";
    seed_owned_thread(home.path(), a_id);
    seed_owned_thread(home.path(), b_id);
    event_replay::append(home.path(), &owned_event(a_id, 2, AgentEvent::Usage {
        usage: hisyocode_core::session::TokenUsage { input: 10, ..Default::default() },
    })).unwrap();
    let watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let initial = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let mut root = RootView::with_sessions(initial.sessions);
    let index = |root: &RootView, id: &str| root.list.sessions.iter().position(|session| session.id.0 == id).unwrap();
    root.list.select(index(&root, a_id));
    root.desktop_services = true;
    root.show_panel_tab(PanelTab::Diff);
    root.refresh.revision = 1;
    root.refresh.home = Some(home.path().to_owned());
    root.refresh.owned_watcher = Some(watcher);
    let a_key = root.selected_key().unwrap();
    let view = cx.new(|_| root);

    view.update(cx, |root, cx| root.refresh_detail(cx));
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.refresh.usage_for(&a_key).unwrap().total.tokens.input, 10);
    });
    view.update(cx, |root, _| {
        root.list.select(index(root, b_id));
        // A delayed file notification may arrive before the first read of B.
        let notify = root.refresh.owned_watcher.as_ref().unwrap()._watcher.change_notifier();
        notify(hisyocode_core::watch::OwnedChanges { ids: BTreeSet::from([b_id.into()]), full: false });
    });
    let revision = view.read_with(cx, |root, _| root.refresh.detail_source_revision);

    event_replay::append(home.path(), &owned_event(a_id, 3, AgentEvent::Usage {
        usage: hisyocode_core::session::TokenUsage { input: 25, ..Default::default() },
    })).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let ready = view.read_with(cx, |root, _| {
            root.refresh.owned_watcher.as_ref().unwrap().results.latest.lock().unwrap()
                .as_ref().is_some_and(|update| update.changed.contains(&a_key))
        });
        if ready { break; }
        assert!(Instant::now() < deadline, "owned watcher did not publish A's usage update");
        std::thread::sleep(Duration::from_millis(5));
    }
    view.update(cx, |root, cx| root.poll_owned_list(cx));
    view.read_with(cx, |root, _| {
        assert_eq!(root.refresh.detail_source_revision, revision);
        assert!(root.refresh.usage_loaded.is_none());
        assert!(root.refresh.replay_usage.is_none());
    });

    view.update(cx, |root, cx| {
        root.list.select(index(root, a_id));
        root.refresh_detail(cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.refresh.usage_for(&a_key).unwrap().total.tokens.input, 25);
    });
}

#[test]
fn phone_loads_and_extends_the_shared_history() {
    let home = tempfile::tempdir().unwrap();
    let id = "h-phone-unloaded";
    seed_owned_thread(home.path(), id);
    event_replay::append(home.path(), &owned_event(id, 2, AgentEvent::TurnStarted {
        turn_id: "next".into(),
    })).unwrap();

    let mut root = RootView::new();
    root.load_phone_test_home(home.path().to_owned());
    let watcher = root.refresh.owned_watcher.as_ref().unwrap();
    let shared = watcher.histories.lock().unwrap().shared_replay(id).unwrap();
    shared.lock().unwrap().history = None;

    let read = root.phone_history().unwrap();
    let (session, count) = read(id, None, 25).unwrap();
    assert_eq!(count, 2);
    assert_eq!(session.turns.len(), count);

    // The page comes from the history that the watcher and the open conversation share.
    assert!(shared.lock().unwrap().history.as_ref().unwrap().is_loaded());
    event_replay::append(home.path(), &owned_event(id, 3, AgentEvent::TurnStarted {
        turn_id: "last".into(),
    })).unwrap();
    assert_eq!(read(id, None, 25).unwrap().1, 3);
}

fn agy_detail_fixture(home: &Path) -> RootView {
    use hisyocode_core::agent::TurnOutcome;

    let id = "h-agy";
    let native = "11111111-1111-4111-8111-111111111111";
    let hint = MetaHint {
        agent: "agy".into(), native_session_id: Some(native.into()), ..Default::default()
    };
    for turn in 0..hisyocode_core::event_replay::RECENT_TURNS + 2 {
        let turn_id = format!("turn-{turn}");
        let events = [
            AgentEvent::TurnStarted { turn_id: turn_id.clone() },
            AgentEvent::Item {
                turn_id: turn_id.clone(), item_id: "message".into(), phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage, text: format!("agy-message-{turn}"),
                exit_code: None, outcome: None,
            },
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed },
        ];
        for (index, event) in events.into_iter().enumerate() {
            let event = owned_event(id, (turn * 3 + index + 1) as u64, event);
            if event.seq == 1 {
                event_replay::persist(home, &event, Some(&hint)).unwrap();
            } else {
                event_replay::append(home, &event).unwrap();
            }
        }
    }
    let logs = home.join(".gemini/antigravity-cli/brain").join(native).join(".system_generated/logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("transcript.jsonl"), concat!(
        r#"{"type":"PLANNER_RESPONSE","created_at":"2026-01-01T00:00:00Z","input_tokens":123}"#, "\n",
    )).unwrap();

    let watcher = OwnedWatcher::start(home.to_owned(), None).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let mut root = RootView::with_sessions(list.sessions);
    root.list.select(0);
    root.desktop_services = true;
    root.refresh.home = Some(home.to_owned());
    root.refresh.owned_watcher = Some(watcher);
    root
}

fn hold_agy_usage_cache(
    root: &RootView,
) -> (mpsc::Sender<()>, std::thread::JoinHandle<bool>) {
    let agy = root.usage_page.agy.clone();
    let (locked, ready) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = agy.lock().unwrap();
        locked.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(5)).is_ok()
    });
    ready.recv_timeout(Duration::from_secs(30)).unwrap();
    (release, holder)
}

#[gpui::test]
fn agy_detail_loads_while_usage_cache_is_locked(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let root = agy_detail_fixture(home.path());
    let key = root.selected_key().unwrap();
    let (release, holder) = hold_agy_usage_cache(&root);
    let view = cx.new(|_| root);
    let executor = cx.executor();
    // The GPUI test executor runs both tasks on one thread. Give detail its
    // turn before polling the usage task, which can block on this mutex.
    executor.deprioritize(*DETAIL_USAGE_TASK);
    view.update(cx, |root, cx| root.refresh_detail(cx));
    while !view.read_with(cx, |root, _| root.list.selected_detail().is_some()) {
        assert!(executor.tick(), "detail did not finish");
    }
    view.read_with(cx, |root, _| {
        let detail = root.list.selected_detail().unwrap();
        let last = hisyocode_core::event_replay::RECENT_TURNS + 1;
        assert_eq!(detail.turns.last().unwrap().items,
            [TurnItem::UserMessage { text: format!("agy-message-{last}") }]);
        assert!(root.refresh.usage_busy);
        assert!(root.refresh.usage_for(&key).is_none());
    });
    release.send(()).unwrap();
    assert!(holder.join().unwrap(), "usage lock timed out before detail finished");
    executor.run_until_parked();
    view.read_with(cx, |root, _| {
        assert_eq!(root.refresh.usage_for(&key).unwrap().total.tokens.input, 123);
    });
}

#[gpui::test]
fn agy_history_window_reload_keeps_usage_loaded(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let root = agy_detail_fixture(home.path());
    let key = root.selected_key().unwrap();
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| root.refresh_detail(cx));
    cx.run_until_parked();
    let (breakdown, checked) = view.read_with(cx, |root, _| {
        assert!(root.list.selected_detail().unwrap().turns[0].items.is_empty());
        (root.refresh.usage_for(&key).unwrap().clone(), root.refresh.agy_usage_checked)
    });

    let (release, holder) = view.read_with(cx, |root, _| hold_agy_usage_cache(root));
    view.update(cx, |root, cx| {
        root.request_history_window(0..1, cx);
        assert!(root.refresh.detail_busy);
        assert!(!root.refresh.usage_busy);
    });
    // Defer any wrongly scheduled usage task so a regression fails the
    // assertions without blocking this single-threaded test executor.
    let executor = cx.executor();
    executor.deprioritize(*DETAIL_USAGE_TASK);
    while view.read_with(cx, |root, _| root.refresh.detail_busy) {
        assert!(executor.tick(), "history window did not finish");
    }
    view.read_with(cx, |root, _| {
        let detail = root.list.selected_detail().unwrap();
        assert_eq!(detail.turns[0].items, [TurnItem::UserMessage { text: "agy-message-0".into() }]);
        assert!(!root.refresh.usage_busy);
        assert_eq!(root.refresh.agy_usage_checked, checked);
        assert!(Arc::ptr_eq(root.refresh.usage_for(&key).unwrap(), &breakdown));
    });
    release.send(()).unwrap();
    assert!(holder.join().unwrap(), "usage lock timed out before the history window finished");
}

#[test]
fn owned_watcher_keeps_unchecked_entries_and_applies_creates_and_deletes() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    for id in ["h-updated", "h-kept"] {
        seed_owned_thread(home, id);
    }
    let watcher = OwnedWatcher::start(home.to_owned(), None).unwrap();
    let receive = || watcher.results.recv_timeout(Duration::from_secs(30)).unwrap();
    let initial = receive();
    assert_eq!(initial.sessions.len(), 2);
    // macOS は監視を始める直前に作ったファイルの通知を遅れて届ける。
    while watcher.results.recv_timeout(Duration::from_secs(1)).is_ok() {}
    let kept = initial.sessions.iter().find(|session| session.id.0 == "h-kept").unwrap();

    // A stat of the unchanged thread would see a mismatch and replace the entry.
    let kept_log = watcher.histories.lock().unwrap().entries.get_mut("h-kept").unwrap().stamp.log.take();
    assert!(kept_log.is_some());
    event_replay::append(home, &owned_event("h-updated", 2, AgentEvent::Title {
        title: "Updated".into(),
    })).unwrap();
    let updated = receive();
    assert_eq!(updated.sessions.len(), 2);
    assert_eq!(updated.sessions.iter().find(|session| session.id.0 == "h-kept"), Some(kept));
    assert_eq!(updated.sessions.iter().find(|session| session.id.0 == "h-updated").unwrap()
        .title.as_deref(), Some("Updated"));
    {
        let mut cache = watcher.histories.lock().unwrap();
        let kept = cache.entries.get_mut("h-kept").unwrap();
        assert!(kept.stamp.log.is_none());
        kept.stamp.log = kept_log;
    }

    let meta = event_replay::meta_path(home, "h-updated").unwrap();
    assert!(meta.exists());
    std::fs::remove_file(hisyocode_core::events::log_path(home, "h-updated").unwrap()).unwrap();
    assert!(meta.exists());
    let mut deleted = receive();
    if deleted.sessions.len() == 2 {
        deleted = receive();
    }
    assert_eq!(deleted.sessions.as_slice(), std::slice::from_ref(kept));

    event_replay::append(home, &owned_event("h-added", 1, AgentEvent::Title {
        title: "Added".into(),
    })).unwrap();
    let added = receive();
    assert_eq!(added.sessions.len(), 2);
    assert_eq!(added.sessions.iter().find(|session| session.id.0 == "h-added").unwrap()
        .title.as_deref(), Some("Added"));
}

#[test]
fn resident_snapshot_changes_wake_owned_history_without_a_file_write() {
    use hisyocode_core::agent::{FakeAdapter, FakeScript, StartParams, Supervisor};
    let home = tempfile::tempdir().unwrap();
    let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("runtime")))]);
    let thread = owner.reserve_thread_id().unwrap();
    seed_owned_thread(home.path(), thread.as_str());
    let log = hisyocode_core::events::log_path(home.path(), thread.as_str()).unwrap();
    let initial_bytes = std::fs::read(&log).unwrap();
    let target = owner.handle();
    let resident = Supervisor::resident(move |call, _| {
        call.apply(&target).map_err(|error| hisyocode_core::agent::AgentError::Io {
            message: error.to_string(),
        })
    }).unwrap();
    let watcher = OwnedWatcher::start(home.path().into(), Some(resident.handle())).unwrap();
    watcher.results.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(watcher.histories.lock().unwrap().entries[thread.as_str()].stamp.execution.is_none());
    owner.start_reserved(&ProviderId("fake".into()), StartParams {
        project: None, side_session: false, account_profile: None,
        cwd: home.path().into(), additional_folders: Vec::new(), model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
        initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
        effort: None, service_tier: None, location: Default::default(),
    }, thread.clone()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while watcher.histories.lock().unwrap().entries[thread.as_str()].stamp.execution.is_none() {
        watcher.results.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
    }
    assert_eq!(std::fs::read(log).unwrap(), initial_bytes);
}

#[test]
fn initial_interrupted_claude_skips_history_state_when_resident_snapshot_is_empty() {
    use hisyocode_core::agent::{supervisor_rpc::SupervisorCall, FakeAdapter, FakeScript, Supervisor};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let home = tempfile::tempdir().unwrap();
    let id = "h-interrupted-claude";
    event_replay::persist(home.path(), &owned_event(id, 1, AgentEvent::TurnStarted {
        turn_id: "interrupted".into(),
    }), Some(&MetaHint { agent: "claude".into(), ..Default::default() })).unwrap();

    let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("runtime")))]);
    let target = owner.handle();
    let history_state_calls = Arc::new(AtomicUsize::new(0));
    let observed_calls = history_state_calls.clone();
    let resident = Supervisor::resident(move |call, _| {
        if matches!(call, SupervisorCall::HistoryState { .. }) {
            observed_calls.fetch_add(1, Ordering::SeqCst);
        }
        call.apply(&target).map_err(|error| hisyocode_core::agent::AgentError::Io {
            message: error.to_string(),
        })
    }).unwrap();

    let watcher = OwnedWatcher::start(home.path().into(), Some(resident.handle())).unwrap();
    let list = watcher.results.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.sessions[0].turns[0].status, TurnStatus::Interrupted);
    assert_eq!(history_state_calls.load(Ordering::SeqCst), 0);
}

#[gpui::test]
fn owned_updates_repaint_only_sidebar_until_the_selected_thread_changes(cx: &mut gpui::TestAppContext) {
    use crate::ui_diagnostics::measure_frame;
    use hisyocode_core::agent::{DeltaStream, TurnOutcome};

    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    seed_owned_thread(home, "h-selected");
    seed_owned_thread(home, "h-background");
    let watcher = OwnedWatcher::start(home.to_owned(), None).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.desktop_services = true;
        root.refresh.home = Some(home.to_owned());
        root.refresh.owned_watcher = Some(watcher);
        root
    });
    cx.simulate_resize(gpui::size(px(1600.), px(1000.)));
    let ready = |cx: &mut gpui::VisualTestContext| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !view.read_with(cx, |root, _| {
            root.refresh.owned_watcher.as_ref().unwrap().results.latest.lock().unwrap().is_some()
        }) {
            assert!(Instant::now() < deadline, "owned watcher did not publish the update");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    ready(cx);
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, app| window.draw(app).clear());
    let initial_spans = measure_frame(|| {
        view.update(cx, |root, cx| {
            root.poll_owned_list(cx);
            let selected = root.list.sessions.iter().position(|session| session.id.0 == "h-selected").unwrap();
            root.list.select(selected);
            root.show_panel_tab(PanelTab::Diff);
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
        draw(cx);
    });
    for name in ["render.sidebar", "render.transcript", "render.right_panel"] {
        assert!(initial_spans.iter().any(|&(span, _)| span == name), "{name}: {initial_spans:?}");
    }
    assert!(view.read_with(cx, |root, _| root.list.selected_detail().is_some()));
    let draw_update = |cx: &mut gpui::VisualTestContext| {
        ready(cx);
        measure_frame(|| {
            view.update(cx, |root, cx| root.poll_owned_list(cx));
            draw(cx);
            cx.run_until_parked();
            draw(cx);
        })
    };

    event_replay::append(home, &owned_event("h-background", 2, AgentEvent::Delta {
        turn_id: "turn".into(), item_id: "reasoning".into(),
        stream: DeltaStream::Reasoning, text: "Background update".into(),
    })).unwrap();
    let spans = draw_update(cx);
    assert!(spans.iter().any(|&(name, _)| name == "render.sidebar"), "{spans:?}");
    assert!(!spans.iter().any(|&(name, _)| name.starts_with("render.transcript")
        || name == "render.right_panel"), "{spans:?}");
    view.read_with(cx, |root, _| {
        assert_eq!(root.refresh.revision, 2);
        assert_eq!(root.sidebar_layout_cache.as_ref().unwrap().owned_revision.0, 2);
    });

    event_replay::append(home, &owned_event("h-selected", 2, AgentEvent::TurnCompleted {
        turn_id: "turn".into(), outcome: TurnOutcome::Completed,
    })).unwrap();
    let spans = draw_update(cx);
    assert!(spans.iter().any(|&(name, _)| name == "render.transcript"), "{spans:?}");
    view.read_with(cx, |root, _| {
        assert_eq!(root.list.selected_session().unwrap().turns.last().unwrap().status, TurnStatus::Completed);
    });
}

#[test]
fn apply_pr_link_refresh_adds_pr_without_existing_metadata() {
    let mut root = RootView::with_sessions(vec![session("new-pr", "会話", TurnStatus::Completed)]);
    let key = ThreadKey::of(&root.list.sessions[0]);
    let before = threads::MetaStore::default();
    let mut after = before.clone();
    let link = PrLink {
        kind: LinkKind::Pr, state: PrState::Open, number: 1,
        url: "https://example.org/pull/1".into(), title: None,
    };
    after.link(key.clone(), link.clone(), root.sidebar.now_ms);

    root.apply_pr_link_refresh(&before, after);
    assert_eq!(root.sidebar.store.threads[&key].links, [link]);
}

#[test]
fn apply_pr_link_refresh_keeps_anchor_pinned_during_refresh() {
    let mut root = RootView::with_sessions(vec![session("pinned-anchor", "会話", TurnStatus::Completed)]);
    let key = ThreadKey::of(&root.list.sessions[0]);
    let before = threads::MetaStore::default();
    let mut after = before.clone();
    let link = PrLink {
        kind: LinkKind::Pr, state: PrState::Open, number: 1,
        url: "https://example.org/pull/1".into(), title: None,
    };
    after.link(key.clone(), link.clone(), root.sidebar.now_ms);
    root.sidebar.pin(&root.list.sessions, &key).unwrap();
    let pin = root.sidebar.store.threads[&key].pin.unwrap();

    root.apply_pr_link_refresh(&before, after);
    let meta = &root.sidebar.store.threads[&key];
    assert_eq!(meta.pin, Some(pin));
    assert_eq!(meta.links, [link]);
}

#[test]
fn apply_pr_link_refresh_updates_issue_and_applies_unlink() {
    let mut root = RootView::with_sessions(vec![session("linked-issue", "会話", TurnStatus::Completed)]);
    let key = ThreadKey::of(&root.list.sessions[0]);
    let issue = PrLink {
        kind: LinkKind::Issue, state: PrState::Open, number: 1,
        url: "https://example.org/issues/1".into(), title: Some("変更前".into()),
    };
    let pr = PrLink {
        kind: LinkKind::Pr, state: PrState::Open, number: 2,
        url: "https://example.org/pull/2".into(), title: None,
    };
    root.sidebar.store.link(key.clone(), issue.clone(), root.sidebar.now_ms);
    root.sidebar.store.link(key.clone(), pr.clone(), root.sidebar.now_ms);
    let before = root.sidebar.store.clone();
    let mut after = before.clone();
    let refreshed = PrLink { state: PrState::Closed, title: Some("変更後".into()), ..issue };
    after.link(key.clone(), refreshed.clone(), root.sidebar.now_ms);
    after.unlink(key.clone(), &pr.url, root.sidebar.now_ms);

    root.apply_pr_link_refresh(&before, after);
    let meta = &root.sidebar.store.threads[&key];
    assert_eq!(meta.links, [refreshed]);
    assert_eq!(meta.unlinked, [pr.url]);
}

fn auto_settle_live_thread(session: &Session, status: hisyocode_core::agent::SessionStatus) -> hisyocode_core::agent::ThreadInfo {
    hisyocode_core::agent::ThreadInfo {
        thread_id: ThreadId(session.id.0.clone()), parent: None,
        delegated: false, account_profile: None, provider: ProviderId("codex".into()),
        native_session_id: None, status, pending_approvals_count: 0, started_at_ms: 0,
        location: Location::Native, supports_images: false, prompt_title: None,
        available_commands: None, sidebar: None, last_outcome: None,
    }
}

#[test]
fn auto_settle_waits_for_list_running_or_approval_with_stale_idle_live() {
    use hisyocode_core::agent::SessionStatus;
    for status in [TurnStatus::Running, TurnStatus::WaitingApproval] {
        let parent = session("busy-parent", "親", status);
        let key = ThreadKey::of(&parent);
        let idle = auto_settle_live_thread(&parent, SessionStatus::Idle);
        let mut root = RootView::with_sessions(vec![parent]);
        root.live.threads.push(idle);
        root.sidebar.store.link(key.clone(), PrLink {
            kind: LinkKind::Pr, state: PrState::Merged, number: 1,
            url: "https://example.org/pull/1".into(), title: None,
        }, root.sidebar.now_ms);
        assert_eq!(root.local_row_status(&root.list.sessions[0]), RowStatus::Completed);
        root.apply_closed_pr_action();
        root.auto_settle_threads(None);
        assert!(root.deferred_pr_actions.contains(&key));
        assert_eq!(root.sidebar.store.threads[&key].placement, threads::Placement::Active);
    }
}

#[test]
fn auto_settle_and_archive_wait_for_a_listed_busy_child_with_idle_live() {
    use hisyocode_core::agent::SessionStatus;
    for status in [TurnStatus::Running, TurnStatus::WaitingApproval] {
        let mut parent = session("parent", "親", TurnStatus::Completed);
        parent.updated_at = Some(1);
        let key = ThreadKey::of(&parent);
        let mut child = session("busy-child", "子", status);
        child.parent = Some(parent.id.clone());
        let mut idle = auto_settle_live_thread(&child, SessionStatus::Idle);
        idle.parent = Some(ThreadId(parent.id.0.clone()));
        idle.delegated = true;
        let mut root = RootView::with_sessions(vec![parent, child]);
        root.live.threads.push(idle);
        root.sidebar.now_ms = 7_200_000;
        root.sidebar.auto_archive = threads::AutoArchivePolicy { enabled: true, idle_hours: 1 };
        root.sidebar.store.link(key.clone(), PrLink {
            kind: LinkKind::Pr, state: PrState::Merged, number: 1,
            url: "https://example.org/pull/1".into(), title: None,
        }, root.sidebar.now_ms);
        assert_eq!(root.local_row_status(&root.list.sessions[1]), RowStatus::Completed);
        assert!(root.has_working_children(&key));
        root.auto_settle_threads(None);
        root.auto_archive_threads();
        assert_eq!(root.sidebar.store.threads[&key].placement, threads::Placement::Active);
    }
}

#[gpui::test]
fn closed_pr_auto_settle_and_archive_recheck_when_live_finishes(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::{agent::{FakeScript, SessionStatus, StartParams}, session::PermissionMode, ui_prefs::ClosedPrAction};
    let home = tempfile::tempdir().unwrap();
    for action in [ClosedPrAction::Settle, ClosedPrAction::Archive] {
        let live = LivePanel::fake(FakeScript::new("closed-parent"));
        let id = live.supervisor_handle().unwrap().start(&ProviderId("fake".into()), StartParams {
            project: None,
            cwd: home.path().to_owned(), location: Location::Native, additional_folders: Vec::new(),
            model: None, initial_prompt: None, resume_native_id: None, fork_from_native_id: None,
            permission_mode: PermissionMode::Supervised, side_session: false, effort: None,
            account_profile: None, service_tier: None,
        }).unwrap();
        let parent = session(&id.0, "親", TurnStatus::Completed);
        let key = ThreadKey::of(&parent);
        let running = auto_settle_live_thread(&parent, SessionStatus::Running);
        let view = cx.new(|cx| {
            let mut root = RootView::with_sessions(vec![parent]);
            root.live = live;
            root.fill.prefs.closed_pr_action = action;
            root.sidebar.store.link(key.clone(), PrLink {
                kind: LinkKind::Pr, state: PrState::Closed, number: 1,
                url: "https://example.org/pull/1".into(), title: None,
            }, root.sidebar.now_ms);
            root.live.threads.push(running);
            root.apply_closed_pr_action();
            assert!(root.deferred_pr_actions.contains(&key));
            assert_eq!(root.sidebar.store.threads[&key].placement, threads::Placement::Active);
            root.refresh_live(cx);
            root
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert!(!root.deferred_pr_actions.contains(&key));
            assert!(!root.refresh.live_busy);
            assert_eq!(root.live.thread_info(&id.0).unwrap().status, SessionStatus::Idle);
            let placement = root.sidebar.store.threads[&key].placement;
            assert!(match action {
                ClosedPrAction::Settle => matches!(placement, threads::Placement::Settled { .. }),
                ClosedPrAction::Archive => matches!(placement, threads::Placement::Archived { .. }),
                ClosedPrAction::Keep => unreachable!(),
            });
        });
    }
}

#[gpui::test]
fn merged_pr_auto_settle_waits_for_parent_after_child_finishes(cx: &mut gpui::TestAppContext) {
    check_merged_pr_auto_settle(cx, false);
}

#[gpui::test]
fn merged_pr_auto_settle_rechecks_when_live_catches_up(cx: &mut gpui::TestAppContext) {
    check_merged_pr_auto_settle(cx, true);
}

fn check_merged_pr_auto_settle(cx: &mut gpui::TestAppContext, live_lags: bool) {
    use hisyocode_core::agent::SessionStatus;

    let home = tempfile::tempdir().unwrap();
    let mut parent = session("merged-parent", "親", TurnStatus::Completed);
    let mut child = session("merged-child", "子", TurnStatus::Running);
    child.parent = Some(parent.id.clone());
    let parent_key = ThreadKey::of(&parent);
    let latest = Arc::new(Mutex::new(None));
    let (publish, wake) = mpsc::sync_channel(1);
    let mut watcher = OwnedWatcher::start(home.path().to_owned(), None).unwrap();
    let (_, previews) = mpsc::channel();
    watcher.results = OwnedResults { latest: latest.clone(), wake, previews };
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(Vec::new());
        root.refresh.owned_watcher = Some(watcher);
        root.sidebar.store.link(parent_key.clone(), PrLink {
            kind: LinkKind::Pr, state: PrState::Merged, number: 1,
            url: "https://example.org/pull/1".into(), title: None,
        }, root.sidebar.now_ms);
        root
    });

    *latest.lock().unwrap() = Some(OwnedUpdate { list: SessionList::new(vec![parent.clone(), child.clone()]), changed: BTreeSet::new() });
    publish.send(()).unwrap();
    view.update(cx, |root, cx| {
        root.poll_owned_list(cx);
        assert_eq!(root.sidebar.store.threads[&parent_key].placement, threads::Placement::Active);
        assert!(root.deferred_pr_actions.contains(&parent_key));
    });

    child.turns[0].status = TurnStatus::Completed;
    parent.turns[0].status = TurnStatus::Running;
    *latest.lock().unwrap() = Some(OwnedUpdate { list: SessionList::new(vec![parent.clone(), child.clone()]), changed: BTreeSet::new() });
    publish.send(()).unwrap();
    view.update(cx, |root, cx| {
        root.poll_owned_list(cx);
        assert_eq!(root.sidebar.store.threads[&parent_key].placement, threads::Placement::Active);
        assert!(root.deferred_pr_actions.contains(&parent_key));
    });

    if live_lags {
        view.update(cx, |root, _| {
            root.live.threads.push(auto_settle_live_thread(&parent, SessionStatus::Running));
        });
    }
    parent.turns[0].status = TurnStatus::Completed;
    *latest.lock().unwrap() = Some(OwnedUpdate { list: SessionList::new(vec![parent, child]), changed: BTreeSet::new() });
    publish.send(()).unwrap();
    view.update(cx, |root, cx| {
        root.poll_owned_list(cx);
        if live_lags {
            assert_eq!(root.sidebar.store.threads[&parent_key].placement, threads::Placement::Active);
            assert!(root.deferred_pr_actions.contains(&parent_key));
            root.refresh_live(cx);
        }
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert!(matches!(root.sidebar.store.threads[&parent_key].placement, threads::Placement::Settled { .. }));
        assert!(!root.deferred_pr_actions.contains(&parent_key));
        assert!(root.remotes.is_empty());
    });
}

#[gpui::test]
fn phone_settings_and_transcript_detail_refresh_the_open_desktop(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::{providers::model_catalog::ModelCatalog, settings_catalog::Snapshot};
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.desktop_services = true;
        root.refresh.home = Some(home.path().to_owned());
        root
    });
    let snapshot = Snapshot { home: home.path(), project: None, providers: &[], models: &ModelCatalog::default() };
    snapshot.set("features.toggleWorking", json!(false)).unwrap();
    snapshot.set("plugin.chatgpt", json!(true)).unwrap();
    snapshot.set("default-permission", json!("AutoEdits")).unwrap();
    let detail = snapshot.mcp_set("transcript-detail", json!("tools")).unwrap();
    assert_eq!(detail.value, json!("tools"));
    assert_eq!(detail.choices.iter().map(|choice| choice.value.as_str()).collect::<Vec<_>>(),
        ["replies", "thinking", "tools"]);
    view.update(cx, |root, cx| root.sync_phone_settings(cx));
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        assert!(!root.fill.prefs.show_working);
        assert_eq!(root.fill.prefs.transcript_detail, TranscriptDetail::Tools);
        assert!(root.is_plugin_enabled("chatgpt"));
        assert_eq!(root.frame_data().default_permission, Some(hisyocode_core::session::PermissionMode::AutoEdits));
    });
}

#[gpui::test]
fn auto_compact_uses_each_project_and_reopens_at_the_same_position(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::agent::{FakeRule, FakeScript, StartParams, TurnOutcome};
    use hisyocode_core::session::{ContextWindow, PermissionMode, TurnItem};

    let home = tempfile::tempdir().unwrap();
    let on = home.path().join("on");
    let off = home.path().join("off");
    for (cwd, enabled) in [(&on, true), (&off, false)] {
        settings_layers::save_patch(&settings_layers::project_path(cwd), &settings_layers::LayerPatch {
            auto_compact: Some(enabled),
            ..Default::default()
        }).unwrap();
    }
    let mut script = FakeScript::new("native-auto-compact");
    script.after_start = vec![
        AgentEvent::TurnStarted { turn_id: "before".into() },
        AgentEvent::Item {
            turn_id: "before".into(), item_id: "answer".into(), phase: ItemPhase::Completed,
            kind: ItemKind::AgentMessage, text: "圧縮前の返事".into(), exit_code: None, outcome: None,
        },
        AgentEvent::ContextWindow { context: ContextWindow {
            used: 90_500, max: Some(100_000), auto_compact_threshold: None,
        }},
        AgentEvent::TurnCompleted { turn_id: "before".into(), outcome: TurnOutcome::Completed },
    ];
    script.rules.push(FakeRule {
        text: "次のターン".into(),
        events: vec![AgentEvent::TurnCompleted { turn_id: "send".into(), outcome: TurnOutcome::Completed }],
    });
    let mut root = RootView::new();
    root.refresh.home = Some(home.path().to_owned());
    root.live = LivePanel::fake(script);
    let supervisor = root.live.supervisor_handle().unwrap();
    event_replay::persist_supervised(home.path().to_owned(), &supervisor);
    let start = |cwd| supervisor.start(&ProviderId("fake".into()), StartParams {
        project: None,
        cwd, additional_folders: Vec::new(), model: None,
        permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
        fork_from_native_id: None, effort: None, location: Location::Native,
        side_session: false,
        account_profile: None, service_tier: None,
    }).unwrap();
    let enabled = start(on);
    let disabled = start(off);
    root.live.refresh();
    root.list = SessionList::new([&enabled, &disabled].into_iter().map(|thread| {
        session_list::load_thread(home.path(), &thread.0, None).unwrap()
    }).collect());
    let view = cx.new(|_| root);
    view.update(cx, |root, cx| {
        let on = ThreadKey::of(&root.list.sessions[0]);
        let off = ThreadKey::of(&root.list.sessions[1]);
        root.select_key(&on);
        root.refresh_frame(cx);
        root.select_key(&off);
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| assert!(root.auto_compacted.contains(&enabled.0)));

    for (index, selected_setting) in [(1, false), (0, true)] {
        view.update(cx, |root, cx| {
            let key = ThreadKey::of(&root.list.sessions[index]);
            root.select_key(&key);
            root.refresh_frame(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.refresh.frame.features.auto_compact, selected_setting);
            assert!(root.auto_compacted.contains(&enabled.0));
            assert!(!root.auto_compacted.contains(&disabled.0));
        });
    }
    let (tx, rx) = mpsc::channel();
    supervisor.subscribe(Arc::new(move |record| {
        if matches!(&record.event, AgentEvent::TurnCompleted { turn_id, .. } if turn_id == "send") {
            let _ = tx.send(());
        }
    }));
    supervisor.send(&enabled, "次のターン").unwrap();
    rx.recv_timeout(Duration::from_secs(30)).unwrap();

    let reopened = session_list::load_thread(home.path(), &enabled.0, None).unwrap();
    assert_eq!(reopened.turns.len(), 2);
    assert!(matches!(&reopened.turns[0].items[..],
        [TurnItem::AssistantMessage { text: before }, TurnItem::Notice { text }]
            if before == "圧縮前の返事" && text == "自動圧縮を開始（使用率 90.5%・設定 80%）"));
    let rows = session_list::transcript_rows(&reopened, TranscriptDetail::Replies, None, None);
    assert_eq!(rows, [
        session_list::TranscriptRow::Item(0, 0),
        session_list::TranscriptRow::Item(0, 1),
        session_list::TranscriptRow::Item(1, 0),
    ]);
    let off = session_list::load_thread(home.path(), &disabled.0, None).unwrap();
    assert!(matches!(&off.turns[0].items[..], [TurnItem::AssistantMessage { .. }]));
}

#[test]
fn owned_watcher_marks_and_clears_external_writer_after_session_key_replacement() {
    let home = tempfile::tempdir().unwrap();
    let id = "external-owner";
    let native_id = "01990000-0000-7000-8000-000000000009";
    event_replay::persist(home.path(), &owned_event(id, 1, AgentEvent::Started {
        native_session_id: native_id.into(), model: "model".into(),
    }), Some(&MetaHint { agent: "codex".into(), ..Default::default() })).unwrap();
    event_replay::append(home.path(), &owned_event(id, 2, AgentEvent::TurnStarted { turn_id: "turn".into() })).unwrap();
    event_replay::append(home.path(), &owned_event(id, 3, AgentEvent::Item {
        turn_id: "turn".into(), item_id: "prompt".into(), phase: ItemPhase::Completed,
        kind: ItemKind::UserMessage, text: "active session".into(), exit_code: None, outcome: None,
    })).unwrap();
    let log = hisyocode_core::events::log_path(home.path(), id).unwrap();
    let owner = std::fs::OpenOptions::new().read(true).write(true).create(true).open(log.with_extension("lease")).unwrap();
    owner.lock().unwrap();

    let observer = hisyocode_core::agent::Supervisor::new(vec![]);
    let watcher = OwnedWatcher::start(home.path().to_owned(), Some(observer)).unwrap();
    let active = watcher.results.recv_timeout(Duration::from_secs(5)).unwrap();
    let session = active.sessions.first().unwrap();
    assert_eq!(session.id.0, id);
    assert_ne!(session.id.0, native_id);
    assert_eq!(session.turns.last().unwrap().status, hisyocode_core::session::TurnStatus::Running);
    let key = ThreadKey::of(session);
    assert!(active.external_writers.contains(&key));

    owner.unlock().unwrap();
    let released = watcher.results.recv_timeout(Duration::from_secs(5)).unwrap();
    let session = released.sessions.first().unwrap();
    assert_eq!(session.id.0, id);
    assert_eq!(session.turns.last().unwrap().status, hisyocode_core::session::TurnStatus::Interrupted);
    assert!(!released.external_writers.contains(&key));
}
