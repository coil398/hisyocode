use super::*;
use gpui::{size, Modifiers, TestAppContext};
use hisyocode_core::session::{TurnItem, TurnStatus};

#[test]
fn svg_allows_common_text_and_namespace_attrs_while_rejecting_style() {
    let source = r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xml:space="preserve" viewBox="0 0 120 40">
            <text x="10" y="20" font-family="'Segoe UI', sans-serif" font-size="14" font-weight="bold" font-style="italic" dominant-baseline="middle" letter-spacing="0.5">開始</text>
        </svg>"#;
    let (safe, _) = safe_svg(source).expect("common text SVG should render");
    assert!(safe.contains(r#"font-weight="bold""#));
    assert!(safe.contains(r#"font-style="italic""#));
    assert!(safe.contains(r#"dominant-baseline="middle""#));
    assert!(safe.contains(r#"letter-spacing="0.5""#));
    assert!(!safe.contains("font-family"));
    assert!(!safe.contains("xmlns:xlink"));
    assert!(!safe.contains("xml:space"));

    let styled = r#"<svg viewBox="0 0 20 20"><text style="fill:red">x</text></svg>"#;
    assert!(safe_svg(styled).is_none());
    let linked = r#"<svg xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 20 20"><a xlink:href="https://example.com"><text x="1" y="10">x</text></a></svg>"#;
    assert!(safe_svg(linked).is_none());
}

#[test]
fn html_only_exposes_native_text_and_bounded_button_selections() {
    let source = r#"<head><meta http-equiv="refresh" content="0;url=file:///private"></head>
            <h1>Report</h1><script>fetch('https://outside.test')</script>
            <style>@import 'https://outside.test';</style><iframe src="file:///private"></iframe>
            <a href="javascript:alert(1)">Plain link label</a>
            <form action="file:///private"><input name="secret" value="ignored">
            <button onclick="alert(1)" name="sort" value="latest">Latest</button>
            <button name="disabled" value="ignored" disabled>Disabled</button></form>"#;
    let Some(Model::Html { rows, actions }) = html(source, true) else {
        panic!("HTML rows")
    };
    assert_eq!(actions.len(), 1);
    assert_eq!((&*actions[0].name, &*actions[0].value), ("sort", "latest"));
    let headings = rows
        .iter()
        .filter_map(|row| match row {
            HtmlRow::Text {
                text,
                heading: true,
            } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(headings, ["Report"]);
    assert!(rows.iter().all(|row| match row {
        HtmlRow::Text { text, .. } =>
            !text.contains([':', '/', '<']) && !text.contains("ignored"),
        HtmlRow::Action(_, _) => true,
    }));
    assert!(
        matches!(html(source, false), Some(Model::Html { actions, .. }) if actions.is_empty())
    );
    assert!(html("<script>while(true){}</script>", true).is_none());
    let many = "<button name='x' value='y'>Go</button>".repeat(MAX_ROWS);
    assert!(
        matches!(html(&many, true), Some(Model::Html { rows, actions })
        if rows.len() == MAX_ROWS && actions.len() == MAX_ACTIONS)
    );
}

#[test]
fn svg_rebuilds_only_shapes_at_a_bounded_resolution() {
    let source = r##"<svg viewBox="0 0 32 640" width="99999999" onload="run()">
            <image href="file:///etc/passwd"/><use href="https://outside.test"/>
            <foreignObject><iframe src="https://outside.test"></iframe></foreignObject>
            <rect width="10" height="10" fill="blue"/>
            <text x="4" y="10">A &lt; B &amp; C</text><circle r="10" stroke="#112233"/>
            </svg>"##;
    let (safe, height) = safe_svg(source).unwrap();
    assert_eq!(height, 320.);
    assert!(safe.contains("A &lt; B &amp; C") && safe.contains("stroke=\"#112233\""));
    for removed in [
        "onload",
        "99999999",
        "href",
        "file:",
        "https:",
        "style",
        "foreignObject",
        "url(",
    ] {
        assert!(!safe.contains(removed), "{removed}: {safe}");
    }
    assert!(safe_svg("<svg><image href='file:///private'/></svg>").is_none());
}

#[test]
fn chart_supports_bars_and_rejects_negative_values() {
    let bars =
        chart(r#"{"type":"bar","data":{"labels":["A","B"],"datasets":[{"data":[3,8]}]}}"#)
            .unwrap();
    assert_eq!(bars, [("A".into(), 3.), ("B".into(), 8.)]);
    assert!(
        chart(r#"{"type":"bar","data":{"labels":["A"],"datasets":[{"data":[-3]}]}}"#).is_none()
    );
}

#[gpui::test]
fn preview_opens_in_transcript_and_requires_confirmation_before_draft(cx: &mut TestAppContext) {
    use super::super::tests::session;

    let previews = vec![Preview {
        kind: Kind::McpUi,
        source: "<h1>Report</h1><button name='sort' value='latest'>Latest</button>".into(),
        uri: None,
    }];
    let mut first = session("preview-origin", "Origin", TurnStatus::Completed);
    first.turns[0].items = vec![TurnItem::OutputPreviews { previews }];
    let first_key = ThreadKey::of(&first);
    let second = session("preview-other", "Other", TurnStatus::Completed);
    let second_key = ThreadKey::of(&second);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![first, second]);
        root.select_key(&first_key);
        root.fill.prefs.language = UiLanguage::En;
        root.composer.set_draft("Keep this");
        root
    });
    cx.simulate_resize(size(px(960.), px(760.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let target = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(target, Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }
    click(cx, "conversation-preview-toggle");
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click(cx, "conversation-preview-action");
    assert!(cx
        .debug_bounds("conversation-preview-confirmation")
        .is_some());
    let (address, version) = view.read_with(cx, |root, _| {
        assert_eq!(root.composer.draft, "Keep this");
        let panel = root.conversation_preview.as_ref().unwrap();
        assert_eq!(panel.pending, Some(0));
        (panel.address.clone(), panel.version)
    });
    view.update(cx, |root, cx| {
        root.select_key(&second_key);
        root.composer.set_draft("Different draft");
        root.add_conversation_preview_draft(&address, version, 0, cx);
        assert_eq!(root.composer.draft, "Different draft");
        root.select_key(&first_key);
        root.add_conversation_preview_draft(&address, version, 0, cx);
        assert_eq!(root.composer.draft, "Keep this");
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click(cx, "conversation-preview-toggle");
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click(cx, "conversation-preview-action");
    click(cx, "conversation-preview-add-draft");
    view.read_with(cx, |root, _| {
        let result = root
            .composer
            .draft
            .strip_prefix("Keep this\n\nSelection from MCP UI\n")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(result).unwrap(),
            json!({"name":"sort","uri":null,"value":"latest"})
        );
        assert_eq!(root.conversation_preview.as_ref().unwrap().added, Some(0));
    });
}

#[gpui::test]
fn closed_card_allows_the_conversation_to_scroll(cx: &mut TestAppContext) {
    use super::super::tests::session;
    let mut row = session("preview-scroll", "Scroll", TurnStatus::Completed);
    row.turns[0].items = vec![
        TurnItem::AssistantMessage {
            text: "Earlier content\n\n".repeat(45),
        },
        TurnItem::OutputPreviews {
            previews: vec![Preview {
                kind: Kind::Html,
                source: "<p>Contents</p>".into(),
                uri: None,
            }],
        },
    ];
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root
    });
    cx.simulate_resize(size(px(960.), px(760.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let card = cx.debug_bounds("conversation-preview-card").unwrap();
    let initial = view.read_with(cx, |root, _| root.detail_scroll.offset().y);
    assert!(initial < px(0.));
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: gpui::point(card.left() + px(12.), card.bottom() - px(8.)),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(80.))),
        ..Default::default()
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(view.read_with(cx, |root, _| root.detail_scroll.offset().y) > initial);
}

#[gpui::test]
fn open_card_stays_visible_while_received_text_waits_for_markdown(cx: &mut TestAppContext) {
    use super::super::tests::session;
    let original = "```html\n<p>Report</p>\n```";
    let mut row = session("preview-stream", "Stream", TurnStatus::Running);
    row.turns[0].items = vec![TurnItem::AssistantMessage {
        text: original.into(),
    }];
    let key = ThreadKey::of(&row);
    let row_key = (row.turns[0].index, 0);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![row]);
        root.select_key(&key);
        root
    });
    cx.simulate_resize(size(px(960.), px(760.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let toggle = cx
        .debug_bounds("conversation-preview-toggle")
        .unwrap()
        .center();
    cx.simulate_click(toggle, Modifiers::default());
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("conversation-preview-content").is_some());
    cx.update(|window, cx| {
        view.update(cx, |root, cx| {
            assert!(root
                .markdown_cache
                .borrow()
                .display_text(&key, row_key, original)
                .is_some());
            let TurnItem::AssistantMessage { text } =
                &mut root.list.selected_session_mut().unwrap().turns[0].items[0]
            else {
                panic!("expected assistant message");
            };
            text.push_str("\n\nAdditional text is arriving.");
            cx.notify();
        });
        crate::ui_diagnostics::draw_for_bounds(window, cx);
    });
    assert!(cx.debug_bounds("conversation-preview-card").is_some());
    assert!(cx.debug_bounds("conversation-preview-content").is_some());
}

#[gpui::test]
fn svg_preview_releases_images_and_discards_stale_background_results(cx: &mut TestAppContext) {
    use super::super::tests::session;
    let svg = Preview {
        kind: Kind::Svg,
        source: "<svg><rect width='30' height='30'/></svg>".into(),
        uri: None,
    };
    let other = Preview {
        kind: Kind::Html,
        source: "<p>Other</p>".into(),
        uri: None,
    };
    let mut first = session("preview-lifecycle", "SVG", TurnStatus::Completed);
    let first_key = ThreadKey::of(&first);
    let row = (first.turns[0].index, 0);
    first.turns[0].items = vec![TurnItem::OutputPreviews {
        previews: vec![svg.clone(), other.clone()],
    }];
    let second = session("preview-lifecycle-next", "Other", TurnStatus::Completed);
    let second_key = ThreadKey::of(&second);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![first, second]);
        root.select_key(&first_key);
        root
    });
    cx.simulate_resize(size(px(960.), px(760.)));
    let address = view.read_with(cx, |root, _| Address {
        thread: first_key.clone(),
        revision: root.selection_revision,
        row,
        index: 0,
    });
    let replacement = Address {
        index: 1,
        ..address.clone()
    };
    view.update(cx, |root, cx| {
        root.toggle_conversation_preview(&address, &svg, cx);
        assert!(matches!(
            root.conversation_preview.as_ref().unwrap().model,
            Model::Loading
        ));
        root.toggle_conversation_preview(&replacement, &other, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let panel = root.conversation_preview.as_ref().unwrap();
        assert!(panel.address == replacement && matches!(panel.model, Model::Html { .. }));
    });

    for action in 0..3 {
        view.update(cx, |root, cx| {
            root.toggle_conversation_preview(&address, &svg, cx)
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            crate::ui_diagnostics::draw_for_bounds(window, cx);
            view.update(cx, |root, cx| {
                let Some(Panel {
                    model: Model::Svg(image, _),
                    ..
                }) = root.conversation_preview.as_ref()
                else {
                    panic!("expected loaded SVG");
                };
                let image = image.clone();
                match action {
                    0 => root.toggle_conversation_preview(&address, &svg, cx),
                    1 => root.toggle_conversation_preview(&replacement, &other, cx),
                    _ => root.select_key(&second_key),
                }
                assert!(
                    matches!(root.conversation_preview_images_to_drop.as_slice(),
                    [queued] if Arc::ptr_eq(queued, &image))
                );
            });
            crate::ui_diagnostics::draw_for_bounds(window, cx);
        });
        view.read_with(cx, |root, _| {
            assert!(root.conversation_preview_images_to_drop.is_empty())
        });
        cx.run_until_parked();
    }
    view.read_with(cx, |root, _| assert!(root.conversation_preview.is_none()));
}

#[test]
fn mermaid_resolves_references_labels_and_each_edge_in_a_chain() {
    let edge = |from: &str, to: &str, label: Option<&str>| MermaidEdge {
        from: from.into(),
        to: to.into(),
        label: label.map(str::to_owned),
    };
    assert_eq!(
        mermaid("graph TD; A[開始] --> B[確認]; B --> C[完了]").unwrap(),
        [edge("開始", "確認", None), edge("確認", "完了", None)],
    );
    assert_eq!(
        mermaid("flowchart LR\nB -->|Yes| C[完了]\nB -- No --> D[戻る]\nB{確認}").unwrap(),
        [
            edge("確認", "完了", Some("Yes")),
            edge("確認", "戻る", Some("No"))
        ],
    );
    assert_eq!(
        mermaid("flowchart LR\nA[x] --> B[y] --> C[z]").unwrap(),
        [edge("x", "y", None), edge("y", "z", None)],
    );
    for source in [
        "sequenceDiagram\nA->>B: Start",
        "flowchart LR\nA[x] --> B[y]\nclassDef warn fill:red",
        "flowchart LR\nA --> B & C[End]",
        "flowchart LR\nA -->|broken B",
        "flowchart LR\nA --> B[y] trailing",
    ] {
        assert!(mermaid(source).is_none(), "{source}");
    }
}

#[test]
fn svg_retains_inherited_colors_and_text_offsets_or_falls_back() {
    let source = r#"<svg fill="none" stroke="rgb(255,0,0)" stroke-width="2">
            <rect width="30" height="20" fill="rgba(0,0,255,0.5)"/>
            <text fill="hsl(120,100%,50%)"><tspan dx="2" dy="3">Text</tspan></text></svg>"#;
    let (safe, _) = safe_svg(source).unwrap();
    for expected in [
        r#"fill="none""#,
        r#"stroke="rgb(255,0,0)""#,
        r#"stroke-width="2""#,
        r#"fill="rgba(0,0,255,0.5)""#,
        r#"fill="hsl(120,100%,50%)""#,
        r#"dx="2" dy="3""#,
    ] {
        assert!(safe.contains(expected), "{safe}");
    }
    for source in [
        "<svg style='fill:none'><rect width='2' height='2'/></svg>",
        "<svg><rect class='outline' width='2' height='2'/></svg>",
        "<svg><rect fill='url(#gradient)' width='2' height='2'/></svg>",
        "<svg><style>rect {fill: none}</style><rect width='2' height='2'/></svg>",
    ] {
        assert!(safe_svg(source).is_none(), "{source}");
    }
}

#[gpui::test]
fn svg_pixels_have_bgra_order_and_straight_alpha(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let Model::Svg(image, _) = Model::build(
            &Preview {
                kind: Kind::Svg,
                source: r#"<svg width="2" height="1"><rect width="1" height="1" fill="red"/>
                    <rect x="1" width="1" height="1" fill="blue" fill-opacity=".5"/></svg>"#
                    .into(),
                uri: None,
            },
            |image| image.to_image_data(cx.svg_renderer()),
        ) else {
            panic!("expected rasterized SVG");
        };
        let pixels = image.as_bytes(0).unwrap();
        assert_eq!(&pixels[..4], &[0, 0, 255, 255]);
        let end = 480 * 4;
        let [blue, green, red, alpha]: [u8; 4] = pixels[end - 4..end].try_into().unwrap();
        assert!((254..=255).contains(&blue));
        assert_eq!([green, red, alpha], [0, 0, 128]);
    });
}

#[test]
fn markup_with_too_many_openings_falls_back_before_parsing() {
    assert!(markup_within_limit(&"<".repeat(MAX_MARKUP_OPENINGS)));
    let source = format!(
        "<svg>{}<rect width='2' height='2'/></svg>",
        "<b><i><p></b>".repeat(2700)
    );
    assert!(source.len() <= hisyocode_core::session::conversation_preview::MAX_BYTES);
    let start = std::time::Instant::now();
    assert!(!markup_within_limit(&source));
    assert!(html(&source, true).is_none());
    assert!(safe_svg(&source).is_none());
    assert!(start.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn html_limits_fall_back_and_table_rows_keep_only_internal_separators() {
    let table = |count| {
        format!(
            "<table>{}</table>",
            "<tr><td>First</td><td>Second</td> \n</tr>".repeat(count)
        )
    };
    let Some(Model::Html { rows, .. }) = html(&table(MAX_ROWS), false) else {
        panic!("table at the row limit should render");
    };
    assert_eq!(rows.len(), MAX_ROWS);
    assert!(rows
        .iter()
        .all(|row| matches!(row, HtmlRow::Text { text, .. } if text == "First · Second")));
    assert!(html(&table(MAX_ROWS + 1), false).is_none());
    let deep = format!(
        "{}text{}",
        "<div>".repeat(MAX_DEPTH),
        "</div>".repeat(MAX_DEPTH)
    );
    assert!(html(&deep, false).is_none());
    let many_nodes = "<span>x</span>".repeat(MAX_NODES / 2 + 1);
    assert!(markup_within_limit(&many_nodes));
    assert!(html(&many_nodes, false).is_none());
}

#[test]
fn card_layout_hash_depends_on_headers_without_reading_bodies() {
    let hash = |previews: &[Preview]| {
        use std::hash::{DefaultHasher, Hasher};
        let mut hasher = DefaultHasher::new();
        hash_card_layout(previews, &mut hasher);
        hasher.finish()
    };
    let mut preview = Preview {
        kind: Kind::McpUi,
        source: "<p>Small</p>".into(),
        uri: Some("ui://test/one".into()),
    };
    let original = hash(std::slice::from_ref(&preview));
    preview.source = "<h1>Large</h1>".repeat(1000);
    assert_eq!(hash(std::slice::from_ref(&preview)), original);
    preview.uri = Some("ui://test/two".into());
    assert_ne!(hash(std::slice::from_ref(&preview)), original);
    let uri_hash = hash(std::slice::from_ref(&preview));
    preview.kind = Kind::Html;
    assert_ne!(hash(std::slice::from_ref(&preview)), uri_hash);
    assert_ne!(hash(&[preview.clone(), preview.clone()]), hash(&[preview]));
}
