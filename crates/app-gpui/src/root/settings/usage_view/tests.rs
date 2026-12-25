use super::*;
use hisyocode_core::session::TokenUsage;

#[test]
fn unpriced_cost_uses_a_dash_and_estimates_say_about() {
    let missing = Totals { unpriced: true, ..Totals::default() };
    assert_eq!(amount(&missing, false), "—");

    let estimated = Totals { cost: Some(0.12), estimated: true, ..Totals::default() };
    assert_eq!(amount(&estimated, false), "約 $0.12");
}

#[test]
fn chart_axis_uses_round_tick_sizes() {
    assert_eq!(nice_tick(85.), 100.);
    assert_eq!(nice_tick(11.), 20.);
    assert_eq!(nice_tick(0.), 1.);
}

#[test]
fn usage_cost_note_shows_thread_tier() {
    let mut totals = Totals { cost: Some(2.5), estimated: true, ..Totals::default() };
    assert_eq!(cost_note(&totals).as_deref(), Some("概算"));
    totals.thread_tier_estimated = true;
    assert_eq!(cost_note(&totals).as_deref(), Some("スレッド区分で概算"));
}

#[gpui::test]
fn chart_hover_shows_provider_rows_and_flips_at_the_right_edge(cx: &mut gpui::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| {
        let claude = Totals {
            tokens: TokenUsage {
                input: 102,
                cached_input: 7_595_788,
                cache_write: 147_633,
                output: 23_141,
                ..TokenUsage::default()
            },
            cost: Some(2.7205506),
            estimated: true,
            ..Totals::default()
        };
        let codex = Totals {
            tokens: TokenUsage {
                input: 800,
                output: 96,
                ..TokenUsage::default()
            },
            unpriced: true,
            ..Totals::default()
        };
        let mut days: Vec<_> = (20_000..20_007)
            .map(|index| Day { index, ..Day::default() })
            .collect();
        days[0].total = claude.clone();
        days[0].providers.insert("claude".into(), claude);
        days[6].total = Totals {
            tokens: TokenUsage {
                input: 1_600,
                output: 192,
                ..TokenUsage::default()
            },
            ..codex.clone()
        };
        days[6].providers =
            BTreeMap::from([("claude".into(), codex.clone()), ("codex".into(), codex)]);
        let mut root = RootView::new();
        root.usage_page.open = true;
        root.usage_page.busy = true;
        root.usage_page.data = Some(PageData {
            reports: [
                Some(UsageReport {
                    days,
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
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    draw(cx);
    let plot = cx.debug_bounds("usage-chart-plot").unwrap();
    let first = cx.debug_bounds("usage-day-20000").unwrap();
    let last = cx.debug_bounds("usage-day-20006").unwrap();
    let move_to = |cx: &mut gpui::VisualTestContext, position| {
        cx.simulate_mouse_move(position, None, gpui::Modifiers::default());
        draw(cx);
    };
    let hovered = |cx: &mut gpui::VisualTestContext| {
        view.read_with(cx, |root, _| root.usage_page.hovered)
    };
    assert_eq!(hovered(cx), None);

    move_to(cx, first.center());
    assert_eq!(hovered(cx), Some(UsageHover::Day(20_000)));
    let tip = cx.debug_bounds("usage-hover-tip").unwrap();
    assert!(
        tip.left() > first.right(),
        "first={first:?}, tip={tip:?}, plot={plot:?}"
    );
    assert!(cx.debug_bounds("usage-tip-provider-claude").is_some());
    assert!(cx.debug_bounds("usage-tip-provider-codex").is_none());
    assert!(cx.debug_bounds("usage-tip-total").is_none());
    for selector in [
        "usage-tip-column-20000-入力",
        "usage-tip-column-20000-キャッシュ読込",
        "usage-tip-column-20000-キャッシュ書込",
        "usage-tip-column-20000-出力",
        "usage-tip-column-20000-費用",
    ] {
        let column = cx.debug_bounds(selector).unwrap();
        assert!(column.left() >= tip.left() && column.right() <= tip.right());
    }

    move_to(cx, last.center());
    assert_eq!(hovered(cx), Some(UsageHover::Day(20_006)));
    let tip = cx.debug_bounds("usage-hover-tip").unwrap();
    assert!(tip.right() < last.left());
    assert!(tip.left() >= plot.left() && tip.right() <= plot.right());
    assert!(tip.top() >= plot.top() && tip.bottom() <= plot.bottom());
    let claude = cx.debug_bounds("usage-tip-provider-claude").unwrap();
    let codex = cx.debug_bounds("usage-tip-provider-codex").unwrap();
    let total = cx.debug_bounds("usage-tip-total").unwrap();
    assert!(claude.bottom() <= codex.top() && codex.bottom() <= total.top());
    assert!(cx.debug_bounds("usage-tip-column-20006-キャッシュ読込").is_none());
    assert!(cx.debug_bounds("usage-tip-column-20006-キャッシュ書込").is_none());
    assert!(cx.debug_bounds("usage-tip-column-20006-費用").is_some());

    move_to(cx, point(last.center().x, plot.bottom() + px(4.)));
    assert_eq!(hovered(cx), None);

    cx.simulate_resize(size(px(720.), px(480.)));
    draw(cx);
    let first = cx.debug_bounds("usage-day-20000").unwrap();
    move_to(cx, point(first.center().x, first.top() + px(4.)));
    assert_eq!(hovered(cx), Some(UsageHover::Day(20_000)));
    let tip = cx.debug_bounds("usage-hover-tip").unwrap();
    assert!(tip.left() >= px(0.) && tip.right() <= px(720.));
    assert!(tip.top() >= px(0.) && tip.bottom() <= px(480.));
    assert!(cx.debug_bounds("usage-tip-column-20000-費用").unwrap().right() <= tip.right());
}
