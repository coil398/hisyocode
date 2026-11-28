use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{div, px, relative, rgb, ClickEvent, Context, Div, FontWeight, ScrollHandle};
use hisyocode_core::agent::{location::Location, RateWindow, UsageState};
use hisyocode_core::session::Session;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::usage::{format_tokens, format_usd};
use hisyocode_core::usage_history::{
    self, day_label, Day, Project, ThreadUsage, Totals, UsageReport, UsageThread,
};
use hisyocode_core::{dlog, event_replay, events, model_prefs, sys};

use super::{command_button, Focus, RootView};
use crate::live::provider_label;
use crate::session_list::{display_title, runtime_name};
use crate::theme::{self, Theme};

#[derive(Default)]
pub(super) struct UsagePage {
    pub open: bool,
    return_focus: Option<Focus>,
    long_range: bool,
    tab: Tab,
    metric: Metric,
    breakdown: Breakdown,
    scroll: ScrollHandle,
    data: Option<PageData>,
    busy: bool,
    next_refresh: Option<Instant>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Trend,
    Breakdown,
    Limits,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Metric {
    #[default]
    Total,
    Input,
    Cached,
    Output,
    Cost,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Breakdown {
    #[default]
    Provider,
    Model,
    Project,
    Thread,
}

struct PageData {
    reports: [Option<UsageReport>; 2],
    local: Arc<LocalUsage>,
    revision: u64,
}

#[derive(Default)]
struct LocalUsage {
    threads: Vec<Source>,
    skipped: usize,
}

struct Source {
    key: ThreadKey,
    title: String,
    provider: String,
    tier: Option<String>,
    cwd: Option<std::path::PathBuf>,
    location: Location,
    remote: Option<String>,
    usage: Arc<ThreadUsage>,
}

impl Source {
    fn from_session(session: &Session, key: ThreadKey, usage: Arc<ThreadUsage>) -> Self {
        Self {
            key,
            title: display_title(session).to_owned(),
            provider: runtime_name(&session.agent).to_owned(),
            tier: session.model.service_tier.clone(),
            cwd: session.cwd.clone(),
            location: session.location.clone().unwrap_or_default(),
            remote: None,
            usage,
        }
    }

    fn project(&self, workspaces: &hisyocode_core::workspaces::Workspaces) -> Project {
        if let Some(workspace) = workspaces.membership(
            &self.key,
            self.cwd.as_deref(),
            &self.location,
            self.remote.as_deref(),
        ) {
            return Project {
                key: format!("workspace:{}", workspace.id),
                name: workspace.name.clone(),
                detail: Some(workspace.folder.clone()),
            };
        }
        let path = self.cwd.as_ref().map(|path| path.to_string_lossy());
        // リモートの Windows パスも、表示中の OS に依存せず末尾を取る。
        let name = path
            .as_deref()
            .and_then(|path| {
                path.trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .next()
            })
            .filter(|name| !name.is_empty())
            .unwrap_or("不明");
        Project {
            key: format!("{:?}:{:?}:{path:?}", self.remote, self.location),
            name: name.to_owned(),
            detail: path.map(|path| path.into_owned()),
        }
    }

    fn thread<'a>(&'a self, project: &'a Project) -> UsageThread<'a> {
        UsageThread {
            key: &self.key,
            title: &self.title,
            provider: &self.provider,
            tier: self.tier.as_deref(),
            usage: &self.usage,
            project,
        }
    }
}

fn load_local(home: &Path) -> LocalUsage {
    let mut local = LocalUsage::default();
    for id in event_replay::list_thread_ids(home) {
        let records = match events::load(home, &id) {
            Ok(records) => records,
            Err(error) => {
                dlog::err("app.usage.history", &format!("thread={id} {error}"));
                local.skipped += 1;
                continue;
            }
        };
        let meta = event_replay::load_meta(home, &id);
        let inherited = meta
            .as_ref()
            .and_then(|meta| meta.parent.as_deref())
            .filter(|parent| *parent != id)
            .and_then(|parent| events::load(home, parent).ok())
            .map_or(0, |parent| {
                usage_history::inherited_prefix(&records, &parent)
            });
        let (mut session, usage) =
            usage_history::from_events(&id, meta.as_ref(), &records, inherited);
        session.id.0 = id;
        if session.title.is_none() {
            session.title = hisyocode_core::titles::suggest(&session);
        }
        local.threads.push(Source::from_session(
            &session,
            ThreadKey::of(&session),
            Arc::new(usage),
        ));
    }
    local
}

impl RootView {
    pub(super) fn open_usage(&mut self) {
        if !self.usage_page.open {
            self.usage_page.return_focus =
                Some(if self.settings.open || self.focus == Focus::Palette {
                    self.settings.return_focus
                } else {
                    self.focus
                });
            self.usage_page.next_refresh = None;
        }
        if self.settings.open {
            self.close_settings();
        }
        self.palette.close();
        self.composer_menu = None;
        self.project_git.picker = false;
        self.pending_confirm = None;
        self.find.close();
        self.usage_page.open = true;
        self.focus = Focus::List;
    }

    pub(super) fn close_usage(&mut self) {
        self.usage_page.open = false;
        self.focus = self.usage_page.return_focus.take().unwrap_or(Focus::List);
    }

    pub(super) fn refresh_usage(&mut self, cx: &mut Context<Self>) {
        let page = &mut self.usage_page;
        if !page.open || self.settings.open || page.busy {
            return;
        }
        let revision = self.refresh.revision;
        let cached_local = page
            .data
            .as_ref()
            .filter(|data| data.revision == revision)
            .map(|data| data.local.clone());
        if cached_local.is_some() && page.next_refresh.is_some_and(|at| Instant::now() < at) {
            return;
        }
        page.busy = true;
        let home = self.term_base.clone().filter(|_| self.desktop_services);
        let now = self.sidebar.now_ms;
        let workspaces = self.workspaces.clone();
        let remote: Vec<_> = self
            .remotes
            .iter()
            .flat_map(|remote| {
                remote.panel.threads.iter().filter_map(|thread| {
                    let session = remote.session(&thread.thread_id)?;
                    let usage = remote.usage_history(&thread.thread_id)?;
                    let mut source =
                        Source::from_session(session, remote.key(&thread.thread_id), usage);
                    source.provider.clone_from(&thread.provider.0);
                    source.remote = Some(remote.remote.id.clone());
                    Some(source)
                })
            })
            .collect();
        cx.spawn(async move |root, cx| {
            let data = cx
                .background_executor()
                .spawn(async move {
                    let started = Instant::now();
                    let local = cached_local.unwrap_or_else(|| {
                        Arc::new(home.as_deref().map(load_local).unwrap_or_default())
                    });
                    let prefs = home
                        .as_deref()
                        .map(model_prefs::load_from)
                        .unwrap_or_default();
                    let rates = crate::usage_pricing::rates();
                    let sources: Vec<_> = local
                        .threads
                        .iter()
                        .chain(&remote)
                        .map(|source| (source, source.project(&workspaces)))
                        .collect();
                    let reports = [7, 30].map(|days| {
                        UsageReport::collect(
                            sources
                                .iter()
                                .map(|(source, project)| source.thread(project)),
                            days,
                            now,
                            sys::local_utc_offset,
                            &prefs,
                            rates.as_deref(),
                        )
                        .inspect_err(|at_ms| {
                            dlog::kv("app.usage.local_time_error", &[("at_ms", &at_ms.to_string())]);
                        })
                        .ok()
                    });
                    dlog::kv(
                        "app.usage.aggregate",
                        &[
                            ("local", &local.threads.len().to_string()),
                            ("remote", &remote.len().to_string()),
                            ("skipped", &local.skipped.to_string()),
                            ("priced_table", if rates.is_some() { "yes" } else { "no" }),
                            ("ms", &started.elapsed().as_millis().to_string()),
                        ],
                    );
                    PageData {
                        reports,
                        local,
                        revision,
                    }
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                root.usage_page.busy = false;
                root.usage_page.data = Some(data);
                root.usage_page.next_refresh = Some(Instant::now() + Duration::from_secs(10));
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn usage_footer(
        &self,
        collapsed: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let settings = super::command_button_with_tooltip(
            cx,
            "settings.open",
            if collapsed { "⚙" } else { "設定" },
            if collapsed {
                "設定"
            } else {
                "設定を開く"
            },
            theme,
        );
        let usage = super::command_button_with_tooltip(
            cx,
            "usage.open",
            if collapsed { "▥" } else { "使用量" },
            "使用量を開く",
            theme,
        )
        .when(self.usage_page.open, |button| {
            button
                .bg(Theme::tint(theme.accent))
                .text_color(rgb(theme.accent))
        });
        div()
            .id("sidebar-footer")
            .debug_selector(|| "sidebar-footer".into())
            .flex()
            .flex_shrink_0()
            .w_full()
            .gap_1()
            .p_2()
            .items_center()
            .border_t_1()
            .border_color(rgb(theme.line))
            .when(collapsed, |row| row.flex_col())
            .child(settings)
            .child(usage)
    }

    pub(super) fn render_usage(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let page = &self.usage_page;
        let theme = Theme::current();
        let muted = rgb(theme.fg[1]);
        let report = page
            .data
            .as_ref()
            .and_then(|data| data.reports[usize::from(page.long_range)].as_ref());
        let tabs = div().flex().gap_1().children(
            [
                (Tab::Trend, "推移"),
                (Tab::Breakdown, "内訳"),
                (Tab::Limits, "リミット"),
            ]
            .into_iter()
            .map(|(tab, label)| {
                choice(cx, label, page.tab == tab, theme, move |page| {
                    page.tab = tab;
                    page.scroll.set_offset(gpui::point(px(0.), px(0.)));
                })
            })
            .collect::<Vec<_>>(),
        );
        let range = div().flex().gap_1().children(
            [(false, "7日"), (true, "30日")]
                .into_iter()
                .map(|(long, label)| {
                    choice(cx, label, page.long_range == long, theme, move |page| {
                        page.long_range = long
                    })
                })
                .collect::<Vec<_>>(),
        );
        let body = match (page.tab, report) {
            (Tab::Limits, _) => self.render_limits(theme).into_any_element(),
            (_, None) => div()
                .p_4()
                .text_color(muted)
                .child(if page.data.is_some() {
                    "ローカルの日付に変換できません"
                } else {
                    "使用量を読み込み中"
                })
                .into_any_element(),
            (Tab::Trend, Some(report)) => trend(report, page.metric, theme, cx).into_any_element(),
            (Tab::Breakdown, Some(report)) => {
                breakdown(report, page.breakdown, theme, cx).into_any_element()
            }
        };
        div()
            .id("usage-page")
            .debug_selector(|| "usage-page".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_6()
                    .h(theme::TOPBAR_H)
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("使用量"))
                    .child(command_button(cx, "usage.close", "閉じる", theme)),
            )
            .child(
                div()
                    .id("usage-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&page.scroll)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .mx_auto()
                            .w_full()
                            .max_w(px(1160.))
                            .p_6()
                            .gap_4()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(tabs)
                                    .when(page.tab != Tab::Limits, |row| row.child(range)),
                            )
                            .when(
                                page.tab != Tab::Limits
                                    && page
                                        .data
                                        .as_ref()
                                        .is_some_and(|data| data.local.skipped > 0),
                                |content| {
                                    content.child(
                                        div()
                                            .text_color(rgb(theme.warn))
                                            .child("読み込めない履歴があります"),
                                    )
                                },
                            )
                            .child(body),
                    ),
            )
    }
}

fn choice(
    cx: &mut Context<RootView>,
    label: &'static str,
    selected: bool,
    theme: Theme,
    change: impl Fn(&mut UsagePage) + 'static,
) -> gpui::Stateful<Div> {
    div()
        .id(label)
        .flex_shrink_0()
        .px_3()
        .py_1()
        .rounded(theme::R_SM)
        .cursor_pointer()
        .text_size(theme::TEXT_XS)
        .text_color(rgb(if selected { theme.accent } else { theme.fg[1] }))
        .bg(if selected {
            Theme::tint(theme.accent)
        } else {
            rgb(theme.bg[2]).into()
        })
        .hover(|button| button.text_color(rgb(theme.fg[0])))
        .child(label)
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            change(&mut root.usage_page);
            cx.notify();
        }))
}

fn card(theme: Theme) -> Div {
    div()
        .rounded(theme::R_MD)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
}

fn amount(totals: &Totals, exact: bool) -> String {
    let Some(cost) = totals.cost else {
        return if totals.unpriced { "不明" } else { "—" }.into();
    };
    if exact {
        let precision = format!("{cost:.10}");
        format!("${}", precision.trim_end_matches('0').trim_end_matches('.'))
    } else if cost > 0. && cost < 0.01 {
        "<$0.01".into()
    } else {
        format_usd(cost)
    }
}

fn cost_note(totals: &Totals) -> Option<&'static str> {
    match (totals.estimated, totals.unpriced && totals.cost.is_some()) {
        (true, true) => Some("概算 · 一部不明"),
        (true, false) => Some("概算"),
        (false, true) => Some("一部不明"),
        (false, false) => None,
    }
}

fn exact_cost(totals: &Totals) -> String {
    let value = amount(totals, true);
    cost_note(totals).map_or_else(|| value.clone(), |note| format!("{value}（{note}）"))
}

fn exact(totals: &Totals) -> String {
    format!(
        "入力 {} · キャッシュ {}（読み込み {} / 書き込み {}）· 出力 {}\nコスト {}",
        totals.tokens.input,
        totals.cached(),
        totals.tokens.cached_input,
        totals.tokens.cache_write,
        totals.tokens.output,
        exact_cost(totals),
    )
}

impl Metric {
    fn value(self, totals: &Totals) -> f64 {
        match self {
            Self::Total => totals.token_count() as f64,
            Self::Input => totals.tokens.input as f64,
            Self::Cached => totals.cached() as f64,
            Self::Output => totals.tokens.output as f64,
            Self::Cost => totals.cost.unwrap_or_default().max(0.),
        }
    }

    fn axis(self, value: f64, peak: f64) -> String {
        if self == Self::Cost {
            let digits = if peak > 0. && peak < 0.04 { 4 } else { 2 };
            format!("${value:.digits$}")
        } else {
            format_tokens(value.round() as u64)
        }
    }
}

fn provider_color(provider: &str, theme: Theme) -> u32 {
    match provider {
        "codex" => theme.accent,
        "claude" => theme.warn,
        "opencode" => theme.success,
        "grok" => theme.info,
        "cursor" => theme.danger,
        "antigravity" | "agy" => theme.done,
        _ => theme.idle,
    }
}

fn trend(report: &UsageReport, metric: Metric, theme: Theme, cx: &mut Context<RootView>) -> Div {
    let total = &report.total;
    let stats = div().flex().gap_2().children(
        [
            (
                "入力",
                format_tokens(total.tokens.input),
                total.tokens.input.to_string(),
            ),
            (
                "キャッシュ",
                format_tokens(total.cached()),
                format!(
                    "読み込み {} / 書き込み {}",
                    total.tokens.cached_input, total.tokens.cache_write
                ),
            ),
            (
                "出力",
                format_tokens(total.tokens.output),
                total.tokens.output.to_string(),
            ),
            ("コスト", amount(total, false), exact_cost(total)),
        ]
        .into_iter()
        .map(|(label, value, tip)| {
            card(theme)
                .id(label)
                .flex_1()
                .min_w_0()
                .p_3()
                .tooltip(theme::tooltip(tip))
                .child(
                    div()
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(label),
                )
                .child(
                    theme::single_line(value)
                        .text_size(px(17.))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .when_some(
                    (label == "コスト").then(|| cost_note(total)).flatten(),
                    |stat, note| {
                        stat.child(
                            div()
                                .text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[1]))
                                .child(note),
                        )
                    },
                )
        }),
    );
    let controls: Vec<_> = [
        (Metric::Total, "合計"),
        (Metric::Input, "入力"),
        (Metric::Cached, "キャッシュ"),
        (Metric::Output, "出力"),
        (Metric::Cost, "コスト"),
    ]
    .into_iter()
    .map(|(item, label)| {
        choice(cx, label, metric == item, theme, move |page| {
            page.metric = item
        })
    })
    .collect();
    let period =
        report
            .days
            .first()
            .zip(report.days.last())
            .map_or_else(String::new, |(first, last)| {
                format!(
                    "{} – {}",
                    day_label(first.index),
                    day_label(last.index)
                )
            });
    div().flex().flex_col().gap_4().child(stats).child(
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
                    .child(div().flex().gap_1().flex_wrap().children(controls)),
            )
            .child(
                div()
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(period),
            )
            .child(chart(report, metric, theme))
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
                            .child(theme::dot(provider_color(provider, theme)))
                            .child(provider_label(provider).to_owned())
                    })),
            )
            .when(report.providers.is_empty(), |panel| {
                panel.child(
                    div()
                        .text_color(rgb(theme.fg[1]))
                        .child("この期間に記録された使用量はありません"),
                )
            }),
    )
}

fn chart(report: &UsageReport, metric: Metric, theme: Theme) -> Div {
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
    let axis = if metric == Metric::Cost {
        peak
    } else {
        (peak / 4.).ceil() * 4.
    };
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
    div().flex().gap_1().child(axis_labels).child(
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div().relative().flex().h(px(height)).child(grid).children(
                    report
                        .days
                        .iter()
                        .map(|day| day_bar(day, metric, axis, theme)),
                ),
            )
            .child(dates),
    )
}

fn day_bar(day: &Day, metric: Metric, axis: f64, theme: Theme) -> gpui::Stateful<Div> {
    let mut tip = format!("{}\n{}", day_label(day.index), exact(&day.total));
    if day.providers.is_empty() {
        tip = format!("{} · 記録なし", day_label(day.index));
    }
    for (provider, totals) in &day.providers {
        tip.push_str(&format!(
            "\n\n{}\n{}",
            provider_label(provider),
            exact(totals)
        ));
    }
    div()
        .id(("usage-day", day.index as u64))
        .relative()
        .h_full()
        .flex_1()
        .min_w_0()
        .px(px(1.5))
        .flex()
        .flex_col()
        .justify_end()
        .hover(|column| column.bg(Theme::tint(theme.fg[1])))
        .tooltip(theme::tooltip(tip))
        .children(day.providers.iter().filter_map(|(provider, totals)| {
            let value = metric.value(totals);
            (axis > 0. && value > 0.).then(|| {
                div()
                    .w_full()
                    .flex_shrink_0()
                    .h(relative((value / axis) as f32))
                    .bg(rgb(provider_color(provider, theme)))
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

struct Row<'a> {
    name: &'a str,
    detail: Option<&'a str>,
    thread: Option<&'a ThreadKey>,
    totals: &'a Totals,
}

fn breakdown(
    report: &UsageReport,
    group: Breakdown,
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
                thread: None,
                totals,
            })
            .collect(),
        Breakdown::Model => report
            .models
            .iter()
            .map(|((id, model), totals)| Row {
                name: model,
                detail: Some(provider_label(id)),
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
    let controls: Vec<_> = [
        (Breakdown::Provider, "プロバイダー"),
        (Breakdown::Model, "モデル"),
        (Breakdown::Project, "ワークスペース"),
        (Breakdown::Thread, "スレッド"),
    ]
    .into_iter()
    .map(|(item, label)| {
        choice(cx, label, group == item, theme, move |page| {
            page.breakdown = item
        })
    })
    .collect();
    let empty = rows.is_empty();
    let title = match group {
        Breakdown::Provider => "プロバイダー",
        Breakdown::Model => "モデル",
        Breakdown::Project => "ワークスペース・プロジェクト",
        Breakdown::Thread => "コスト上位 10 スレッド",
    };
    let header = table_row()
        .text_color(rgb(theme.fg[1]))
        .child(theme::single_line(title).flex_1().min_w_0())
        .child(cell("入力", 58.))
        .child(cell("キャッシュ", 66.))
        .child(cell("出力", 58.))
        .child(cell("コスト", 116.));
    let mut table = card(theme).flex().flex_col().child(header);
    for (index, row) in rows.into_iter().enumerate() {
        let totals = row.totals;
        let mut tip = format!("{}\n{}", row.name, exact(totals));
        if let Some(detail) = row.detail {
            tip = format!("{}\n{detail}\n{}", row.name, exact(totals));
        }
        let mut line = table_row()
            .id(("usage-breakdown-row", index))
            .border_t_1()
            .border_color(rgb(theme.line))
            .tooltip(theme::tooltip(tip))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(theme::single_line(row.name.to_owned()))
                    .when_some(row.detail, |name, detail| {
                        name.child(
                            theme::single_line(detail.to_owned())
                                .text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[1])),
                        )
                    }),
            )
            .child(cell(format_tokens(totals.tokens.input), 58.))
            .child(cell(format_tokens(totals.cached()), 66.))
            .child(cell(format_tokens(totals.tokens.output), 58.))
            .child(
                div()
                    .w(relative(116. / 430.))
                    .max_w(px(116.))
                    .flex_shrink_0()
                    .text_right()
                    .child(
                        div()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .child(amount(totals, false)),
                    )
                    .when_some(cost_note(totals), |value, note| {
                        value.child(
                            div()
                                .text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[1]))
                                .child(note),
                        )
                    }),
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
        .child(div().flex().flex_wrap().gap_1().children(controls))
        .child(table.when(empty, |table| {
            table.child(div().p_4().text_color(rgb(theme.fg[1])).child(
                if group == Breakdown::Thread {
                    "この期間にコストを計算できるスレッドはありません"
                } else {
                    "この期間に記録された使用量はありません"
                },
            ))
        }))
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

fn cell(text: impl Into<gpui::SharedString>, width: f32) -> Div {
    div()
        .whitespace_nowrap()
        .overflow_hidden()
        .child(text.into())
        .w(relative(width / 430.))
        .max_w(px(width))
        .flex_shrink_0()
        .text_right()
}

impl RootView {
    fn render_limits(&self, theme: Theme) -> Div {
        let mut accounts = BTreeMap::new();
        let local = self
            .usage_page
            .data
            .as_ref()
            .into_iter()
            .flat_map(|data| data.local.threads.iter())
            .map(|source| (source.provider.as_str(), source.usage.limits.as_ref()));
        collect_limits(&mut accounts, None, "この PC", &self.live, local);
        for remote in &self.remotes {
            let histories: Vec<_> = remote
                .panel
                .threads
                .iter()
                .filter_map(|thread| {
                    Some((&thread.provider.0, remote.usage_history(&thread.thread_id)?))
                })
                .collect();
            collect_limits(
                &mut accounts,
                Some(&remote.remote.id),
                &remote.remote.name,
                &remote.panel,
                histories
                    .iter()
                    .map(|(provider, usage)| (provider.as_str(), usage.limits.as_ref())),
            );
        }
        let mut accounts: Vec<_> = accounts.into_values().collect();
        accounts.sort_by_key(|(_, _, state)| matches!(state, UsageState::Unknown));
        let empty = accounts.is_empty();
        div()
            .flex()
            .flex_wrap()
            .gap_3()
            .items_start()
            .children(accounts.into_iter().map(|(place, provider, state)| {
                limit_card(place, provider, &state, self.sidebar.now_ms, theme)
            }))
            .when(empty, |list| {
                list.child(card(theme).p_4().child("リミットは不明"))
            })
    }
}

fn collect_limits<'a>(
    accounts: &mut BTreeMap<(Option<String>, String), (String, String, UsageState)>,
    host: Option<&str>,
    place: &str,
    live: &'a crate::live::LivePanel,
    histories: impl Iterator<Item = (&'a str, Option<&'a UsageState>)>,
) {
    let providers = live
        .providers
        .iter()
        .map(|provider| (provider.id.as_str(), None));
    let current = live
        .usage
        .iter()
        .map(|(id, state)| (id.as_str(), Some(state)));
    for (provider, state) in providers.chain(histories).chain(current) {
        let row = accounts
            .entry((host.map(str::to_owned), provider.into()))
            .or_insert_with(|| (place.into(), provider.into(), UsageState::Unknown));
        if let Some(state) = state {
            usage_history::merge_limit(&mut row.2, state);
        }
    }
}

fn limit_card(place: String, provider: String, state: &UsageState, now: u64, theme: Theme) -> Div {
    let plan = match state {
        UsageState::Known { snapshot, .. } => snapshot.plan.as_deref(),
        UsageState::Unknown => None,
    };
    let caption = plan
        .filter(|plan| !plan.is_empty())
        .map_or(place.clone(), |plan| format!("{place} · {plan}"));
    let mut card = card(theme)
        .w(px(302.))
        .max_w_full()
        .flex()
        .flex_col()
        .gap_3()
        .p_4()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(theme::dot(provider_color(&provider, theme)))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(provider_label(&provider).to_owned()),
                )
                .child(
                    theme::single_line(caption)
                        .ml_auto()
                        .text_color(rgb(theme.fg[1]))
                        .text_size(theme::TEXT_XS),
                ),
        );
    if let UsageState::Known { snapshot, .. } = state {
        if !snapshot.windows.is_empty() {
            return card.children(
                snapshot
                    .windows
                    .iter()
                    .map(|window| limit_window(window, now, theme)),
            );
        }
    }
    card = card.child(div().text_color(rgb(theme.fg[1])).child("不明"));
    card
}

fn limit_window(window: &RateWindow, now: u64, theme: Theme) -> Div {
    let display = usage_history::limit_display(window, now);
    let label = match (window.window_minutes, window.label.as_str()) {
        (Some(300), "Session" | "5h") => "5時間",
        (Some(10_080), "Weekly" | "7d") => "週間",
        (Some(43_200), "Monthly") => "月間",
        (_, "7d-overage") => "週間（超過分を含む）",
        (_, other) => other,
    }
    .to_owned();
    let fill = if display.used_percent >= 90. {
        theme.danger
    } else if display.used_percent >= 80. {
        theme.warn
    } else {
        theme.accent
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_size(theme::TEXT_XS)
                .child(label)
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(format!("{} 使用", display.percent)),
                ),
        )
        .child(
            div()
                .h(px(6.))
                .rounded_full()
                .bg(rgb(theme.line))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(relative((display.used_percent / 100.).min(1.)))
                        .bg(rgb(fill)),
                ),
        )
        .child(
            div()
                .text_color(rgb(theme.fg[1]))
                .text_size(theme::TEXT_XS)
                .child(display.reset),
        )
}
