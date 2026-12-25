use super::*;

pub(super) fn choice(
    cx: &mut Context<RootView>,
    strip: Option<&crate::ui::TabStrip>,
    group: &'static str,
    label: &'static str,
    selected: bool,
    theme: Theme,
    change: impl Fn(&mut RootView) + 'static,
) -> gpui::Stateful<Div> {
    let id = SharedString::from(format!("{group}:{label}"));
    strip.map_or_else(
        || crate::ui::compact_button(id.clone(), label, crate::ui::ButtonVariant::Ghost, selected, true, theme),
        |strip| strip.item(id.clone(), label, selected, true),
    )
        .debug_selector(move || id.to_string())
        .flex_shrink_0()
        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
            root.usage_page.hovered = None;
            let page = &root.usage_page;
            let (previous_tab, range, metric, breakdown) = (page.tab, page.long_range, page.metric, page.breakdown);
            change(root);
            if previous_tab != root.usage_page.tab {
                root.fill.prefs.usage_tab = match root.usage_page.tab {
                    Tab::Trend => hisyocode_core::ui_prefs::UsageTab::Trend,
                    Tab::Breakdown => hisyocode_core::ui_prefs::UsageTab::Breakdown,
                    Tab::Limits => hisyocode_core::ui_prefs::UsageTab::Limits,
                };
                root.last_error = root.save_ui_preferences().err();
            }
            let page = &mut root.usage_page;
            if (previous_tab, range, metric, breakdown) != (page.tab, page.long_range, page.metric, page.breakdown) {
                page.next_refresh = None;
                root.refresh_usage(cx);
            }
            if root.usage_page.tab == Tab::Limits {
                root.refresh_limits(window.is_window_active() || !root.desktop_services, cx);
            }
            cx.notify();
        }))
}

pub(super) fn card(theme: Theme) -> Div {
    div()
        .rounded(theme::R_MD)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
}

pub(in crate::root) fn amount(totals: &Totals, exact: bool) -> String {
    let Some(cost) = totals.cost else { return "—".into() };
    let approximate = totals.estimated || totals.unpriced;
    if exact {
        let precision = format!("{cost:.10}");
        format!("{}${}", if approximate { "約 " } else { "" }, precision.trim_end_matches('0').trim_end_matches('.'))
    } else {
        format!("{}{}", if approximate { "約 " } else { "" }, format_usage_usd(cost))
    }
}

pub(super) fn cost_note(totals: &Totals) -> Option<String> {
    totals.tier_note().or(totals.estimated.then_some("概算")).map(Into::into)
}

fn exact_cost(totals: &Totals) -> String {
    amount(totals, true)
}

pub(super) fn exact(totals: &Totals, show_cost: bool) -> String {
    let mut text = format!(
        "入力 {} · キャッシュ {}（読み込み {} / 書き込み {}） · 出力 {}",
        format_exact_tokens(totals.tokens.input),
        format_exact_tokens(totals.cached()),
        format_exact_tokens(totals.tokens.cached_input),
        format_exact_tokens(totals.tokens.cache_write),
        format_exact_tokens(totals.tokens.output),
    );
    if show_cost {
        text.push_str(&format!("\nコスト {}", exact_cost(totals)));
    }
    text
}

impl Metric {
    pub(super) fn value(self, totals: &Totals) -> f64 {
        match self {
            Self::Total => totals.token_count() as f64,
            Self::Input => totals.tokens.input as f64,
            Self::Cached => totals.cached() as f64,
            Self::Output => totals.tokens.output as f64,
            Self::Cost => totals.cost.unwrap_or_default().max(0.),
        }
    }

    pub(super) fn axis(self, value: f64, peak: f64) -> String {
        if self == Self::Cost {
            let digits = if peak > 0. && peak < 0.04 { 4 } else { 2 };
            format!("${value:.digits$}")
        } else {
            format_usage_tokens(value.round() as u64)
        }
    }
}

pub(super) fn track_hover(
    cx: &Context<RootView>,
    target: UsageHover,
) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
    let root = cx.entity().downgrade();
    move |&hovered, _, cx| {
        let _ = root.update(cx, |root, cx| {
            let current = &mut root.usage_page.hovered;
            if hovered {
                *current = Some(target);
                cx.notify();
            } else if *current == Some(target) {
                *current = None;
                cx.notify();
            }
        });
    }
}

const HOVER_TIP_GAP: Pixels = px(6.);

fn hover_tip_origin(
    anchor: Bounds<Pixels>,
    area: Bounds<Pixels>,
    panel: Size<Pixels>,
    beside: bool,
    mouse: Point<Pixels>,
) -> Point<Pixels> {
    let gap = HOVER_TIP_GAP;
    let (x, y) = if beside {
        let right = anchor.right() + gap;
        let x = if right + panel.width <= area.right() {
            right
        } else {
            anchor.left() - gap - panel.width
        };
        (x, anchor.top())
    } else {
        let below = anchor.bottom() + gap;
        let y = if below + panel.height <= area.bottom() {
            below
        } else {
            anchor.top() - gap - panel.height
        };
        (mouse.x, y)
    };
    point(
        x.min(area.right() - panel.width).max(area.left()),
        y.min(area.bottom() - panel.height).max(area.top()),
    )
}

fn defer_hover_tip<T: IntoElement>(
    content: impl Fn(Pixels) -> T,
    anchor: Bounds<Pixels>,
    plot: Option<Bounds<Pixels>>,
    window: &mut Window,
    cx: &mut App,
) {
    let mouse = window.mouse_position();
    let visible = window.content_mask().bounds;
    if !theme::hover_tooltips_visible(cx) || !anchor.intersect(&visible).contains(&mouse) {
        return;
    }
    let mut area = plot.map_or(visible, |plot| plot.intersect(&visible));
    if area.is_empty() {
        return;
    }
    let max_width = if plot.is_some() {
        window.viewport_size().width
    } else {
        area.size.width.min(px(360.))
    };
    let width = if plot.is_some() {
        AvailableSpace::MaxContent
    } else {
        AvailableSpace::Definite(max_width)
    };
    let space = size(width, AvailableSpace::MaxContent);
    let line_height = theme::text_units(16.).to_pixels(window.rem_size());
    let build_panel = |scale| {
        let row_height = line_height * scale;
        theme::tooltip_panel()
            .max_w(max_width)
            .text_size(theme::TEXT_XS * scale)
            .line_height(row_height)
            .debug_selector(|| "usage-hover-tip".into())
            .child(content(row_height))
    };
    let mut panel = build_panel(1.).into_any_element();
    let mut measured = panel.layout_as_root(space, window, cx);
    if measured.height > area.size.height {
        // Dense days can contain several providers. Fit all values into the visible plot.
        let padding = 2. * theme::SP_1_5 + px(2.);
        let scale = (area.size.height - padding).max(px(1.)) / (measured.height - padding);
        panel = build_panel(scale)
            .max_h(area.size.height)
            .overflow_hidden()
            .into_any_element();
        measured = panel.layout_as_root(space, window, cx);
    }
    let side_space = (area.right() - anchor.right()).max(anchor.left() - area.left());
    if plot.is_some() && measured.width + HOVER_TIP_GAP > side_space {
        area.origin.x = px(0.);
        area.size.width = max_width;
    }
    let origin = hover_tip_origin(anchor, area, measured, plot.is_some(), mouse);
    window.defer_draw(panel, origin, crate::theme::Z_INLINE);
}

pub(super) fn trend(
    report: &UsageReport,
    metric: Metric,
    hovered: Option<UsageHover>,
    animation_revision: u64,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Div {
    let total = &report.total;
    let stats = [
        (
            "入力",
            format_usage_tokens(total.tokens.input),
            format_exact_tokens(total.tokens.input),
        ),
        (
            "キャッシュ",
            format_usage_tokens(total.cached()),
            format!(
                "読み込み {} / 書き込み {}",
                format_exact_tokens(total.tokens.cached_input), format_exact_tokens(total.tokens.cache_write)
            ),
        ),
        (
            "出力",
            format_usage_tokens(total.tokens.output),
            format_exact_tokens(total.tokens.output),
        ),
        ("コスト", amount(total, false), exact_cost(total)),
    ];
    let mut cards = div().flex().gap_2();
    for (index, (label, value, tip)) in stats.into_iter().enumerate() {
        let target = UsageHover::Stat(label);
        if hovered == Some(target) {
            let tip: SharedString = tip.into();
            cards = cards.on_children_prepainted(move |bounds, window, cx| {
                defer_hover_tip(|_| tip.clone(), bounds[index], None, window, cx);
            });
        }
        cards = cards.child(
            card(theme)
                .id(("usage-stat", index))
                .flex_1()
                .min_w_0()
                .p_3()
                .on_hover(track_hover(cx, target))
                .child(
                    div()
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(label),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_baseline()
                        .gap_1()
                        .child(
                            theme::single_line(value)
                                .text_size(theme::TEXT_LG)
                                .font_family(theme::font_mono())
                                .text_right()
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .when_some(
                            (label == "コスト").then(|| cost_note(total)).flatten(),
                            |line, note| {
                                line.child(
                                    div()
                                        .text_size(theme::TEXT_MICRO)
                                        .text_color(rgb(theme.fg[1]))
                                        .child(note),
                                )
                            },
                        )
                ),
        );
    }
    let segments = crate::ui::segment_control("usage-metric", theme);
    let controls: Vec<_> = [
        (Metric::Total, "合計"),
        (Metric::Input, "入力"),
        (Metric::Cached, "キャッシュ"),
        (Metric::Output, "出力"),
        (Metric::Cost, "コスト"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (item, label))| {
        segments.item(("usage-metric", index as u64), label, metric == item, true)
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.usage_page.hovered = None;
                if root.usage_page.metric != item {
                    root.usage_page.metric = item;
                    root.usage_page.chart_animation_revision = root.usage_page.chart_animation_revision.wrapping_add(1);
                }
                cx.notify();
            }))
    })
    .collect();
    div().flex().flex_col().gap_4().child(cards).child(
        card(theme)
            .flex()
            .flex_col()
            .gap_4()
            .p_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("日別の使用量"),
                    )
                    .child(segments.row(controls)),
            )
            .child(chart(report, metric, hovered, animation_revision, theme, cx))
            .child(
                div()
                    .flex()
                    .gap_3()
                    .flex_wrap()
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .children(report.providers.keys().map(|provider| {
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .children(crate::ui::provider_logo(provider, px(14.)))
                            .child(provider_label(provider).to_owned())
                    })),
            ),
    )
}

pub(super) fn chart(
    report: &UsageReport,
    metric: Metric,
    hovered: Option<UsageHover>,
    animation_revision: u64,
    theme: Theme,
    cx: &Context<RootView>,
) -> Div {
    let height = 205.;
    let peak = report
        .days
        .iter()
        .map(|day| {
            day.providers
                .values()
                .map(|totals| metric.value(totals))
                .sum::<f64>()
        })
        .fold(0., f64::max);
    let axis = nice_tick(peak / 4.) * 4.;
    let grid = div().absolute().inset_0().children((0..=4).map(|step| {
        div()
            .absolute()
            .top(relative(step as f32 / 4.))
            .w_full()
            .h(px(1.))
            .bg(rgb(theme.line))
    }));
    let axis_labels = div()
        .relative()
        .h(px(height))
        .w(px(51.))
        .flex_shrink_0()
        .text_size(theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .children((0..=4).map(|step| {
            div()
                .absolute()
                .top(px(height * step as f32 / 4. - 7.))
                .right_2()
                .child(metric.axis(axis * f64::from(4 - step) / 4., axis))
        }));
    let count = report.days.len();
    let dates = div()
        .flex()
        .h(px(18.))
        .pt_1()
        .text_size(theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .children(report.days.iter().enumerate().map(|(i, day)| {
            div().relative().flex_1().min_w_0().when(
                i == 0
                    || i == count - 1
                    || (i % (if count > 7 { 7 } else { 2 }) == 0 && i + 2 < count),
                |label| {
                    label.child(
                        div()
                            .absolute()
                            .whitespace_nowrap()
                            .when(i == count - 1, |label| label.right_0())
                            .child(day_label(day.index)),
                    )
                },
            )
        }));
    let animate = !theme::reduce_motion(cx);
    let mut plot = div()
        .debug_selector(|| "usage-chart-plot".into())
        .relative()
        .flex()
        .h(px(height))
        .child(grid);
    for (index, day) in report.days.iter().enumerate() {
        let target = UsageHover::Day(day.index);
        if hovered == Some(target) && !day.providers.is_empty() {
            let day = Day {
                index: day.index,
                total: day.total.clone(),
                providers: day.providers.clone(),
            };
            plot = plot.on_children_prepainted(move |bounds, window, cx| {
                defer_hover_tip(
                    |row_height| day_tip(&day, row_height, theme),
                    bounds[index + 1],
                    Some(bounds[0]),
                    window,
                    cx,
                );
            });
        }
        plot = plot.child(day_bar(day, metric, axis, animation_revision, animate, theme).on_hover(track_hover(cx, target)));
    }
    div().flex().gap_1().child(axis_labels).child(
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(plot)
            .child(dates),
    )
}

pub(super) fn nice_tick(value: f64) -> f64 {
    if !value.is_finite() || value <= 0. { return 1. }
    let magnitude = 10_f64.powf(value.log10().floor());
    let fraction = value / magnitude;
    magnitude * if fraction <= 1. { 1. } else if fraction <= 2. { 2. } else if fraction <= 5. { 5. } else { 10. }
}

fn day_tip(day: &Day, row_height: Pixels, theme: Theme) -> Div {
    // Day indices count from the local date 1970-01-01, a Thursday.
    let weekdays = ["木", "金", "土", "日", "月", "火", "水"];
    let date = format!(
        "{} ({})",
        day_label(day.index),
        weekdays[day.index.rem_euclid(7) as usize],
    );
    let header = div().font_weight(FontWeight::SEMIBOLD).child(date);
    let tip = div().flex().flex_col().gap(row_height / 4.).child(header);

    let show_cost = day.total.cost.is_some() || day.providers.keys().any(|provider| !usage_history::is_agy(provider));
    let rows: Vec<_> = day
        .providers
        .iter()
        .map(|(provider, totals)| (Some(provider.as_str()), totals))
        .chain((day.providers.len() > 1).then_some((None, &day.total)))
        .collect();
    let providers = div()
        .flex()
        .flex_col()
        .min_w_0()
        .child(div().h(row_height))
        .children(rows.iter().map(|(provider, _)| {
            let name = div().h(row_height).flex().items_center().gap_1().min_w_0();
            match provider {
                Some(provider) => name
                    .debug_selector(|| format!("usage-tip-provider-{provider}"))
                    .children(crate::ui::provider_logo(provider, row_height * 0.75))
                    .child(theme::single_line(provider_label(provider).to_owned())),
                None => name
                    .debug_selector(|| "usage-tip-total".into())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("合計"),
            }
        }));
    type TokenCount = fn(&Totals) -> u64;
    let token_columns: [(&str, TokenCount); 4] = [
        ("入力", |totals| totals.tokens.input),
        ("キャッシュ読込", |totals| totals.tokens.cached_input),
        ("キャッシュ書込", |totals| totals.tokens.cache_write),
        ("出力", |totals| totals.tokens.output),
    ];
    let table = div()
        .flex()
        .gap_2()
        .child(providers)
        .children(
            token_columns
                .into_iter()
                .filter(|(_, value)| value(&day.total) != 0)
                .map(|(label, value)| {
                    day_tip_column(
                        day.index,
                        label,
                        &rows,
                        |_, totals| format_usage_tokens(value(totals)),
                        theme,
                    )
                }),
        )
        .when(
            show_cost && (day.total.unpriced || day.total.cost.is_some_and(|cost| cost != 0.)),
            |table| {
                table.child(day_tip_column(
                    day.index,
                    "費用",
                    &rows,
                    |provider, totals| {
                        if totals.cost.is_some() || !provider.is_some_and(usage_history::is_agy) {
                            let value = amount(totals, false);
                            totals.tier_note().map_or(value.clone(), |note| format!("{value}（{note}）"))
                        } else {
                            String::new()
                        }
                    },
                    theme,
                ))
            },
        );
    tip.child(table)
}

fn day_tip_column(
    day: i64,
    label: &str,
    rows: &[(Option<&str>, &Totals)],
    value: impl Fn(Option<&str>, &Totals) -> String,
    theme: Theme,
) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .whitespace_nowrap()
        .text_right()
        .child(
            div()
                .debug_selector(|| format!("usage-tip-column-{day}-{label}"))
                .text_color(rgb(theme.fg[1]))
                .child(label.to_owned()),
        )
        .children(rows.iter().map(|(provider, totals)| {
            div().font_family(theme::font_mono())
                .when(provider.is_none(), |cell| cell.font_weight(FontWeight::SEMIBOLD))
                .child(value(*provider, totals))
        }))
}

fn day_bar(day: &Day, metric: Metric, axis: f64, animation_revision: u64, animate: bool, theme: Theme) -> gpui::Stateful<Div> {
    div()
        .id(("usage-day", day.index as u64))
        .debug_selector(|| format!("usage-day-{}", day.index))
        .relative()
        .h_full()
        .flex_1()
        .min_w_0()
        .px(theme::SP_HALF)
        .flex()
        .flex_col()
        .items_center()
        .justify_end()
        .hover(|column| column.bg(rgb(theme.bg[2])))
        .children(day.providers.iter().filter_map(|(provider, totals)| {
            let value = metric.value(totals);
            (axis > 0. && value > 0.).then(|| {
                let bar = div()
                    .id(SharedString::from(format!("usage-bar:{}:{provider}:{animation_revision}:{}", day.index, metric as u8)))
                    .w_full()
                    .max_w(theme::SP_6)
                    .flex_shrink_0()
                    .bg(rgb(theme.fg[1]));
                let bar: gpui::AnyElement = if animate {
                    bar.with_animation(
                        SharedString::from(format!("usage-bar-height:{}:{provider}:{animation_revision}:{}", day.index, metric as u8)),
                        gpui::Animation::new(theme::MOTION_BASE).with_easing(theme::ease_out),
                        move |bar, progress| bar.h(relative((value / axis) as f32 * progress)),
                    ).into_any_element()
                } else {
                    bar.h(relative((value / axis) as f32)).into_any_element()
                };
                bar
            })
        }))
        .when(metric == Metric::Cost && day.total.unpriced, |column| {
            column.child(
                div()
                    .w_full()
                    .h(px(2.))
                    .bg(rgb(theme.fg[1]))
                    .flex_shrink_0(),
            )
        })
}

pub(super) struct Row<'a> {
    pub(super) name: &'a str,
    pub(super) detail: Option<&'a str>,
    pub(super) provider: Option<&'a str>,
    pub(super) thread: Option<&'a ThreadKey>,
    pub(super) totals: &'a Totals,
}

pub(super) fn breakdown(
    report: &UsageReport,
    group: Breakdown,
    hovered: Option<UsageHover>,
    lang: hisyocode_core::ui_prefs::UiLanguage,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Div {
    let mut rows: Vec<_> = match group {
        Breakdown::Provider => report
            .providers
            .iter()
            .map(|(id, totals)| Row {
                name: provider_label(id),
                detail: None,
                provider: Some(id),
                thread: None,
                totals,
            })
            .collect(),
        Breakdown::Model => report
            .models
            .iter()
            .map(|((id, model), totals)| Row {
                name: if model == hisyocode_core::usage::usage_history::UNKNOWN_MODEL { "その他" } else { model },
                detail: Some(provider_label(id)),
                provider: Some(id),
                thread: None,
                totals,
            })
            .collect(),
        Breakdown::Project => report
            .projects
            .iter()
            .map(|(project, totals)| Row {
                name: &project.name,
                detail: project.detail.as_deref(),
                provider: None,
                thread: None,
                totals,
            })
            .collect(),
        Breakdown::Thread => report
            .threads
            .iter()
            .map(|(key, (title, totals))| Row {
                name: title,
                detail: None,
                provider: None,
                thread: Some(key),
                totals,
            })
            .collect(),
    };
    rows.sort_by(|a, b| {
        b.totals
            .cost
            .partial_cmp(&a.totals.cost)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.totals.token_count().cmp(&a.totals.token_count()))
            .then_with(|| a.name.cmp(b.name))
    });
    if group == Breakdown::Thread {
        rows.retain(|row| row.totals.cost.is_some());
        rows.truncate(10);
    }
    let segments = crate::ui::segment_control("usage-breakdown", theme);
    let controls: Vec<_> = [
        (Breakdown::Provider, "プロバイダー"),
        (Breakdown::Model, "モデル"),
        (Breakdown::Project, "ワークスペース"),
        (Breakdown::Thread, "スレッド"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (item, label))| {
        segments.item(("usage-breakdown", index as u64), label, group == item, true)
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.usage_page.breakdown = item;
                cx.notify();
            }))
    })
    .collect();
    let title = match group {
        Breakdown::Provider => "プロバイダー",
        Breakdown::Model => "モデル",
        Breakdown::Project => "ワークスペース・フォルダ",
        Breakdown::Thread => "コスト上位 10 スレッド",
    };
    let header = table_row()
        .text_color(rgb(theme.fg[1]))
        .child(theme::single_line(hisyocode_core::i18n::ui_label(lang, title)).flex_1().min_w_0())
        .child(cell("入力", 58.))
        .child(cell("キャッシュ", 66.))
        .child(cell("出力", 58.))
        .child(cell("コスト", 116.));
    let mut table = card(theme).flex().flex_col().child(header);
    for (index, row) in rows.into_iter().enumerate() {
        let totals = row.totals;
        let show_cost = totals.cost.is_some() || !row.provider.is_some_and(usage_history::is_agy);
        let target = UsageHover::Row(index);
        if hovered == Some(target) {
            let tip: SharedString = match row.detail {
                Some(detail) => format!("{}\n{detail}\n{}", row.name, exact(totals, show_cost)),
                None => format!("{}\n{}", row.name, exact(totals, show_cost)),
            }
            .into();
            table = table.on_children_prepainted(move |bounds, window, cx| {
                defer_hover_tip(|_| tip.clone(), bounds[index + 1], None, window, cx);
            });
        }
        let mut line = table_row()
            .id(("usage-breakdown-row", index))
            .border_t_1()
            .border_color(rgb(theme.line))
            .on_hover(track_hover(cx, target))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().flex().items_center().gap_1().min_w_0()
                        .children(row.provider.filter(|_| group == Breakdown::Provider)
                            .and_then(|id| crate::ui::provider_logo(id, px(14.))))
                        .child(theme::single_line(row.name.to_owned())))
                    .when_some(row.detail, |name, detail| {
                        name.child(
                            div().flex().items_center().gap_1().min_w_0()
                                .text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[1]))
                                .children(row.provider.and_then(|id| crate::ui::provider_logo(id, px(12.))))
                                .child(theme::single_line(detail.to_owned())),
                        )
                    }),
            )
            .child(cell(format_usage_tokens(totals.tokens.input), 58.))
            .child(cell(format_usage_tokens(totals.cached()), 66.))
            .child(cell(format_usage_tokens(totals.tokens.output), 58.))
            .child(
                div()
                    .w(relative(116. / 430.))
                    .max_w(px(116.))
                    .flex_shrink_0()
                    .text_right()
                    .font_family(theme::font_mono())
                    .child(
                        div()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .child(if show_cost { amount(totals, false) } else { String::new() }),
                    )
                    .text_size(theme::TEXT_XS),
            );
        if let Some(key) = row.thread.cloned() {
            line = line
                .cursor_pointer()
                .hover(|row| row.bg(rgb(theme.bg[2])))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.select_key(&key);
                    cx.notify();
                }));
        }
        table = table.child(line);
    }
    div()
        .flex()
        .flex_col()
        .gap_4()
        .child(segments.row(controls))
        .child(table)
}

fn table_row() -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .text_size(theme::TEXT_XS)
}

pub(super) fn cell(text: impl Into<gpui::SharedString>, width: f32) -> Div {
    div()
        .whitespace_nowrap()
        .overflow_hidden()
        .child(text.into())
        .w(relative(width / 430.))
        .max_w(px(width))
        .flex_shrink_0()
        .text_right()
}
