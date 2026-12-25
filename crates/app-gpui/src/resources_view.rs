use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{div, point, px, rgb, size, Bounds, Context, Div, PathBuilder, SharedString};
use hisyocode_core::agent::Supervisor;
use hisyocode_core::resources::{AgentProcess, Domain, Owner, Process, Sample, Sampler, Strain, StrainWatch, Usage};

use super::RootView;
use crate::theme::{Theme, SP_2, SP_3, SP_4, TEXT_MICRO, TEXT_XS};
use crate::ui::{self, ButtonVariant, Icon};

const SAMPLE_EVERY: Duration = Duration::from_millis(2500);
const SAMPLE_FOOTER: Duration = Duration::from_secs(30);
const SAMPLE_BACKGROUND: Duration = Duration::from_secs(60);
const HISTORY: Duration = Duration::from_secs(5 * 60);
const MEMORY_COOLDOWN: Duration = Duration::from_secs(120);
const MEMORY_FLOOR: u64 = 256 * 1024 * 1024;

#[cfg(any(target_os = "macos", test))]
const HEAP_RELEASE_INTERVAL: Duration = Duration::from_secs(60);

#[cfg(any(target_os = "macos", test))]
fn heap_release_due(last_release: Option<Instant>, at: Instant) -> bool {
    last_release.is_none_or(|last| at.saturating_duration_since(last) >= HEAP_RELEASE_INTERVAL)
}

#[derive(Default)]
struct MemoryPressure {
    started: Option<Instant>,
    baseline: Option<u64>,
    last_trim: Option<Instant>,
}

impl MemoryPressure {
    fn threshold(&mut self, at: Instant, rss: u64) -> Option<u64> {
        let started = *self.started.get_or_insert(at);
        if at - started < Duration::from_secs(15) {
            return None;
        }
        let baseline = *self.baseline.get_or_insert(rss);
        let limit = baseline.saturating_mul(2).max(MEMORY_FLOOR);
        if rss < limit || self.last_trim.is_some_and(|last| at - last < MEMORY_COOLDOWN) {
            return None;
        }
        self.last_trim = Some(at);
        Some(limit)
    }
}

#[cfg(test)]
#[test]
fn trimming_uses_settled_memory_threshold_and_limits_repeats() {
    let mut pressure = MemoryPressure::default();
    let start = Instant::now();
    let mib = 1024 * 1024;
    let settled = start + Duration::from_secs(15);
    assert_eq!(pressure.threshold(start, 800 * mib), None);
    assert_eq!(pressure.threshold(settled, 150 * mib), None);
    assert_eq!(pressure.threshold(settled + Duration::from_secs(10), 299 * mib), None);
    let high = settled + Duration::from_secs(20);
    assert_eq!(pressure.threshold(high, 300 * mib), Some(300 * mib));
    assert_eq!(pressure.threshold(high + Duration::from_secs(10), 400 * mib), None);
    assert_eq!(pressure.threshold(high + MEMORY_COOLDOWN, 400 * mib), Some(300 * mib));
}

#[cfg(test)]
#[test]
fn heap_release_runs_after_sixty_seconds() {
    let start = Instant::now();
    assert!(!heap_release_due(
        Some(start),
        start + HEAP_RELEASE_INTERVAL - Duration::from_secs(1)
    ));
    assert!(heap_release_due(Some(start), start + HEAP_RELEASE_INTERVAL));
}

#[derive(Default)]
pub(super) struct ResourcesView {
    sample: Option<Sample>,
    history: BTreeMap<Option<String>, VecDeque<Reading>>,
    button_hovered: bool,
    card_hovered: bool,
    pressure: MemoryPressure,
    #[cfg(target_os = "macos")]
    last_heap_release: Option<Instant>,
    sampler: Option<(Sampler, Supervisor)>,
    last_sample: Option<Instant>,
    received: u32,
    pub(super) pending_stop: Option<hisyocode_core::agent::ThreadId>,
    /// 止めたスレッド。値は、止まった状態を見届けたかどうか。
    pub(super) stopped: BTreeMap<String, bool>,
    strain: StrainWatch,
    /// 画面に出している逼迫の知らせ。種類ごとの文面。
    pub(super) strained: Vec<(Strain, String)>,
}

impl ResourcesView {
    fn sample_due(&self, now: Instant, footer: bool, detail: bool) -> bool {
        let interval = match (detail, footer) {
            (true, _) => SAMPLE_EVERY,
            (false, true) if self.received < 2 => SAMPLE_EVERY,
            (false, true) => SAMPLE_FOOTER,
            (false, false) => SAMPLE_BACKGROUND,
        };
        self.last_sample.is_none_or(|last| now - last >= interval)
    }

    fn receive(&mut self, sample: Sample) {
        for domain in domains(&sample) {
            let readings = self.history.entry(domain.distro.clone()).or_default();
            if readings.back().is_none_or(|last| last.at < domain.at) {
                readings.push_back(Reading::from(domain));
            }
        }
        self.history.retain(|_, readings| {
            while readings
                .front()
                .is_some_and(|row| sample.host.at.saturating_duration_since(row.at) > HISTORY)
            {
                readings.pop_front();
            }
            !readings.is_empty()
        });
        self.sample = Some(sample);
        self.received += 1;
    }

    fn footer_usage(&self) -> Usage {
        self.sample.as_ref().map_or(Usage::default(), |sample| {
            sample
                .host
                .processes
                .iter()
                .filter(|proc| !matches!(proc.owner, Owner::WslVm))
                .map(|proc| proc.usage)
                .sum()
        })
    }

    fn compact_text(&self) -> String {
        self.footer_usage()
            .cpu
            .map(|cpu| format!("CPU {cpu:.0}%"))
            .unwrap_or_default()
    }

    fn footer_text(&self) -> String {
        let text = self.compact_text();
        if text.is_empty() { "CPU".to_owned() } else { text }
    }

    fn hovered(&self) -> bool {
        self.button_hovered || self.card_hovered
    }

    pub(super) fn close_card(&mut self) {
        self.button_hovered = false;
        self.card_hovered = false;
    }
}

#[cfg(feature = "bench")]
impl ResourcesView {
    /// Whether a sample exists, and how many host chart points the detail page draws.
    pub(super) fn bench_chart(&self) -> (bool, usize) {
        (
            self.sample.is_some(),
            self.history.get(&None).map_or(0, VecDeque::len),
        )
    }
}

fn domains(sample: &Sample) -> impl Iterator<Item = &Domain> {
    std::iter::once(&sample.host).chain(sample.guests.iter().map(AsRef::as_ref))
}

struct Reading {
    at: Instant,
    app: Usage,
    agents: Usage,
    vm: Usage,
    distro: Usage,
}

impl From<&Domain> for Reading {
    fn from(domain: &Domain) -> Self {
        Self {
            at: domain.at,
            app: sum(domain
                .processes
                .iter()
                .filter(|proc| matches!(proc.owner, Owner::App | Owner::Server))),
            agents: sum(domain
                .processes
                .iter()
                .filter(|proc| matches!(proc.owner, Owner::Agent(_)))),
            vm: sum(domain
                .processes
                .iter()
                .filter(|proc| matches!(proc.owner, Owner::WslVm))),
            distro: Usage {
                memory: domain.used_memory,
                ..Usage::default()
            },
        }
    }
}

fn sum<'a>(processes: impl Iterator<Item = &'a Process>) -> Usage {
    processes.map(|proc| proc.usage).sum()
}

impl RootView {
    pub(super) fn mcp_resource_status(&self) -> Option<hisyocode_server::phone_sidebar::ResourceSettingStatus> {
        let sample = self.resources.sample.as_ref()?;
        let usage = self.resources.footer_usage();
        Some(hisyocode_server::phone_sidebar::ResourceSettingStatus {
            cpu_percent: usage.cpu,
            memory_bytes: usage.memory,
            total_host_memory_bytes: sample.host.total_memory,
            sample_age_seconds: sample.host.at.elapsed().as_secs(),
        })
    }

    pub(super) fn start_resource_sampler(&mut self, supervisor: Supervisor, cx: &mut Context<Self>) {
        if Sampler::SUPPORTED {
            self.resources.sampler = Some((Sampler::default(), supervisor));
            self.refresh_resources(cx);
        }
    }

    fn resources_visible(&self) -> (bool, bool) {
        let active = self.unread.focused;
        let footer = active && !self.settings.open && self.fill.prefs.show_resources;
        let detail = active && ((footer && self.resources.hovered())
            || self.settings.open && self.settings.page() == crate::settings::Page::Resources);
        (footer, detail)
    }

    pub(super) fn refresh_resources(&mut self, cx: &mut Context<Self>) {
        let (footer, detail) = self.resources_visible();
        let now = cx.background_executor().now();
        if !self.resources.sample_due(now, footer, detail) {
            return;
        }
        let Some((mut sampler, supervisor)) = self.resources.sampler.take() else {
            return;
        };
        self.resources.last_sample = Some(now);
        cx.spawn(async move |root, cx| {
            let (sampler, supervisor, sample) = cx
                .background_executor()
                .spawn(async move {
                    let sample = sampler.sample(&supervisor.agent_processes(), detail);
                    let disk = hisyocode_core::sys::free_disk_bytes(&hisyocode_core::sys::home_dir());
                    (sampler, supervisor, (sample, disk))
                })
                .await;
            let (sample, disk) = sample;
            let _ = root.update(cx, |root, cx| {
                #[cfg(target_os = "macos")]
                if heap_release_due(root.resources.last_heap_release, Instant::now()) {
                    root.resources.last_heap_release = Some(Instant::now());
                    cx.background_executor().spawn(async move {
                        hisyocode_core::resources::release_unused_heap();
                    }).detach();
                }
                root.resources.sampler = Some((sampler, supervisor));
                let (footer, detail) = root.resources_visible();
                let before = footer.then(|| root.resources.compact_text());
                if let Some(rss) = sample.host.processes.iter()
                    .find(|process| matches!(process.owner, Owner::App))
                    .and_then(|process| process.usage.resident.or(process.usage.memory))
                {
                    if let Some(limit) = root.resources.pressure.threshold(sample.host.at, rss) {
                        root.release_memory_pressure(rss, limit, cx);
                    }
                }
                root.observe_strain(&sample, disk, cx);
                root.resources.receive(sample);
                if detail && !footer {
                    cx.notify();
                } else if footer && (detail || before.is_some_and(|text| text != root.resources.compact_text())) {
                    if let Some(views) = &root.window_regions {
                        gpui::App::notify(cx, views.sidebar.entity_id());
                    } else {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn observe_strain(&mut self, sample: &Sample, disk: Option<u64>, cx: &mut Context<Self>) {
        let used = sample.host.used_memory.zip(sample.host.total_memory);
        let entered = self.resources.strain.observe(used, disk);
        let active = self.resources.strain.active();
        self.resources.strained.retain(|(kind, _)| active.contains(kind));
        for kind in entered {
            let text = match kind {
                Strain::Memory => {
                    let top = sample.host.processes.iter()
                        .filter_map(|proc| match &proc.owner {
                            Owner::Agent(agent) => Some((agent, proc.usage.memory?)),
                            _ => None,
                        })
                        .max_by_key(|(_, bytes)| *bytes);
                    match top {
                        Some((agent, bytes)) => format!(
                            "メモリの空きが少なくなりました（{} が {}）",
                            self.resource_thread_title(agent).unwrap_or(agent.provider.as_str()),
                            memory(bytes),
                        ),
                        None => "メモリの空きが少なくなりました".into(),
                    }
                }
                Strain::Disk => match disk {
                    Some(free) => format!("ディスクの空きが少なくなりました（残り {}）", memory(free)),
                    None => "ディスクの空きが少なくなりました".into(),
                },
            };
            self.resources.strained.push((kind, text.clone()));
            if self.refresh.frame.features.notify && hisyocode_core::notify::os_enabled() {
                cx.background_executor().spawn(async move {
                    hisyocode_core::notify::post(
                        true, &mut hisyocode_core::notify::OsSink,
                        hisyocode_core::notify::Kind::Failed, &text,
                    );
                }).detach();
            }
        }
        if !self.resources.strained.is_empty() {
            cx.notify();
        }
    }

    pub(super) fn dismiss_strain(&mut self, kind: Strain) {
        self.resources.strained.retain(|(shown, _)| *shown != kind);
    }

    fn release_memory_pressure(&mut self, rss: u64, limit: u64, cx: &mut Context<Self>) {
        let markdown = self.markdown_cache.borrow_mut().trim(64);
        let github = self.github.trim_cache(8);
        let usage = self.trim_usage_report();
        let trim_history = self.trim_history_cache();
        let agy = self.usage_page.agy.clone();
        cx.spawn(async move |root, cx| {
            let started = Instant::now();
            let (owned, agy) = cx.background_executor().spawn(async move {
                let owned = trim_history();
                let agy = agy.lock().unwrap().trim(4);
                hisyocode_core::resources::release_unused_heap();
                (owned, agy)
            }).await;
            let _ = root.update(cx, |_root, _| {
                #[cfg(target_os = "macos")]
                {
                    _root.resources.last_heap_release = Some(Instant::now());
                }
            });
            hisyocode_core::dlog::kv("app.memory.trim", &[
                ("rss_bytes", &rss.to_string()), ("threshold_bytes", &limit.to_string()),
                ("markdown", &markdown.to_string()), ("github", &github.to_string()),
                ("owned", &owned.to_string()), ("agy", &agy.to_string()),
                ("usage_report", &usage.to_string()), ("ms", &started.elapsed().as_millis().to_string()),
            ]);
        }).detach();
    }

    pub(super) fn resource_footer(
        &self,
        collapsed: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let text = self.resources.footer_text();
        let mut button =
            ui::button_shell("resources-footer", ButtonVariant::Ghost, false, true, theme)
                .debug_selector(|| "resources-footer".into())
                .min_w_0()
                .px_2()
                .h(crate::theme::CONTROL_SM_H)
                .text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.fg[2]))
                .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                    let _ = root.dispatch("settings.resources");
                    cx.notify();
                }))
                .on_hover(track_hover(cx, false));
        if collapsed {
            button = button.child(
                div()
                    .debug_selector(|| "resources-icon".into())
                    .child(ui::icon(Icon::Activity, px(14.), theme.fg[1])),
            );
        } else {
            let selector = format!("resources-text-{text}");
            button = button.child(
                div()
                    .min_w(px(60.))
                    .truncate()
                    .debug_selector(move || selector)
                    .child(text),
            );
        }
        let card = self
            .resources
            .sample
            .as_ref()
            .filter(|_| {
                self.resources.hovered() && !self.palette.open && self.pending_confirm.is_none()
            })
            .map(|sample| {
                div().absolute().top_0().left_0().child(
                    gpui::deferred(
                        gpui::anchored()
                            .anchor(gpui::Corner::BottomLeft)
                            .snap_to_window_with_margin(SP_2)
                            .child(ui::surface_motion(
                                "resources-hover-motion",
                                ui::popover_surface(theme)
                                    .id("resources-hover")
                                    .debug_selector(|| "resources-hover".into())
                                    .w(px(450.))
                                    .max_h(px(342.))
                                    .overflow_y_scroll()
                                    .p_3()
                                    .on_hover(track_hover(cx, true))
                                    .child(self.resource_detail(sample, false, theme, cx)),
                                crate::theme::MOTION_POP,
                                crate::theme::MOTION_SHIFT,
                            )),
                    )
                    .with_priority(crate::theme::Z_FLOAT),
                )
            });
        div().relative().min_w_0().child(button).children(card)
    }

    pub(crate) fn resource_page(&self, theme: Theme, cx: &Context<Self>) -> Div {
        let Some(sample) = &self.resources.sample else {
            let label = if Sampler::SUPPORTED {
                "計測中…"
            } else {
                "この OS ではリソース計測に対応していません"
            };
            return div().py_4().text_color(rgb(theme.fg[1])).child(label);
        };
        div()
            .debug_selector(|| "resources-page".into())
            .py_4()
            .flex()
            .flex_col()
            .gap_4()
            .child(self.resource_detail(sample, true, theme, cx))
    }

    fn resource_detail(&self, sample: &Sample, large: bool, theme: Theme, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(if large { SP_4 } else { SP_3 })
            .children(domains(sample).map(|domain| {
                let readings = self.resources.history.get(&domain.distro);
                let label = domain
                    .distro
                    .as_ref()
                    .map_or_else(|| "この PC".to_owned(), |distro| format!("WSL · {distro}"));
                let totals = Reading::from(domain);
                let charts = |select| {
                    readings.filter(|_| large).and_then(|rows| {
                        charts(rows, sample.host.at, select, domain.total_memory, theme)
                    })
                };
                let sectioned = sample.guests.len() > 0 || domain.distro.is_some();
                let mut section = div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(if large { SP_3 } else { SP_2 })
                    .when(sectioned, |section| {
                        section.child(if large {
                            crate::settings::section_label(label, theme)
                        } else {
                            ui::section_heading(label, theme)
                        })
                    });

                let app: Vec<_> = domain
                    .processes
                    .iter()
                    .filter(|proc| matches!(proc.owner, Owner::App | Owner::Server))
                    .collect();
                if !app.is_empty() {
                    let app_has_breakdown = app.len() > 1;
                    section = section.child(
                        group(theme)
                            .child(summary(
                                "hisyocode 合計",
                                usage_text(totals.app, true),
                                theme,
                            ))
                            .children(charts(|row| row.app))
                            .children(app_has_breakdown.then(|| {
                                div().flex().flex_col().gap_1().children(
                                    app.into_iter()
                                        .map(|proc| process_row(proc, None, true, theme)),
                                )
                            })),
                    );
                }
                let mut providers = BTreeMap::<_, Vec<_>>::new();
                for proc in &domain.processes {
                    if let Owner::Agent(agent) = &proc.owner {
                        providers
                            .entry(agent.provider.as_str())
                            .or_default()
                            .push((proc, agent));
                    }
                }
                let agent_charts = charts(|row| row.agents);
                if !providers.is_empty() || agent_charts.is_some() {
                    section = section.child(
                        group(theme)
                            .child(summary("AI エージェント合計", usage_text(totals.agents, true), theme))
                            .children(agent_charts)
                            .children(providers.into_iter().map(|(provider, processes)| {
                                let total = sum(processes.iter().map(|(proc, _)| *proc));
                                let mut threads = BTreeMap::<_, Vec<_>>::new();
                                for (proc, agent) in processes {
                                    threads
                                        .entry(agent.thread.as_str())
                                        .or_default()
                                        .push((proc, agent));
                                }
                                group(theme)
                                    .child(summary(
                                        crate::live::provider_label(provider),
                                        usage_text(total, true),
                                        theme,
                                    ))
                                    .children(threads.into_values().map(|processes| {
                                        let title = self.resource_thread_title(processes[0].1);
                                        let thread = processes[0].1.thread.clone();
                                        let stop = self.stop_button(&thread, title.unwrap_or(provider), theme, cx);
                                        let grouped = processes.len() > 1;
                                        let head = title.filter(|_| grouped).map(|title| {
                                            summary(
                                                title,
                                                usage_text(sum(processes.iter().map(|(proc, _)| *proc)), true),
                                                theme,
                                            )
                                        });
                                        let mut rows = div().flex().flex_col().gap_1().min_w_0().flex_1();
                                        rows = rows.children(head);
                                        rows = rows.children(processes.into_iter().map(|(proc, _)| {
                                            process_row(proc, title, true, theme)
                                        }));
                                        div().flex().items_start().gap_1().child(rows).child(stop)
                                    }))
                            })),
                    );
                }
                let vm: Vec<_> = domain
                    .processes
                    .iter()
                    .filter(|proc| matches!(proc.owner, Owner::WslVm))
                    .collect();
                if !vm.is_empty() {
                    section = section.child(
                        group(theme)
                            .child(summary("WSL VM", usage_text(totals.vm, true), theme))
                            .children(charts(|row| row.vm))
                            .children((vm.len() > 1).then(|| {
                                div().flex().flex_col().gap_1().children(
                                    vm.into_iter()
                                        .map(|proc| process_row(proc, None, true, theme)),
                                )
                            })),
                    );
                }
                if let Some(bytes) = domain.used_memory {
                    section = section.child(
                        group(theme)
                            .child(summary(
                                if domain.distro.is_some() { "WSL 全体のメモリ" } else { "システムメモリ" },
                                memory(bytes),
                                theme,
                            ))
                            .children(charts(|row| row.distro)),
                    );
                }
                section
            }))
    }
    fn stop_button(
        &self,
        thread: &hisyocode_core::agent::ThreadId,
        name: &str,
        theme: Theme,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let id = SharedString::from(format!("resources-stop-{}", thread.as_str()));
        let selector = id.to_string();
        let thread = thread.clone();
        let name = name.to_owned();
        ui::icon_button(id, Icon::CircleStop, "停止", ButtonVariant::Danger, false, true, theme)
            .debug_selector(move || selector)
            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                root.ask_resource_stop(thread.clone(), &name);
                cx.notify();
            }))
    }

    pub(super) fn ask_resource_stop(&mut self, thread: hisyocode_core::agent::ThreadId, name: &str) {
        self.resources.close_card();
        self.pending_confirm = Some(super::PendingConfirm {
            command: "resource.stop".into(),
            title: format!("「{name}」を停止"),
            detail: "実行中の作業は中断されます".into(),
            thread_keys: Vec::new(),
        });
        self.resources.pending_stop = Some(thread);
    }

    pub(super) fn confirm_resource_stop(&mut self) -> Result<(), String> {
        let thread = self.resources.pending_stop.take().ok_or("止める対象がありません")?;
        let client = self.live.client();
        let id = thread.as_str().to_owned();
        self.manual_command("resource.stop", move || client.stop(&thread), move |root, ()| {
            root.resources.stopped.insert(id, false);
            root.fill.note("止めました");
            Ok(())
        })
    }

    fn resource_thread_title<'a>(&'a self, agent: &'a AgentProcess) -> Option<&'a str> {
        self.list
            .sessions
            .iter()
            .find(|session| session.id.0 == agent.thread.as_str()
                || agent.native_session_id.as_deref() == Some(session.id.0.as_str()))
            .map(|session| self.presented_title(session))
            .or(agent.title.as_deref())
    }
}

fn track_hover(
    cx: &Context<RootView>,
    card: bool,
) -> impl Fn(&bool, &mut gpui::Window, &mut gpui::App) + 'static {
    let root = cx.entity().downgrade();
    move |&hovered, _, cx| {
        let _ = root.update(cx, |root, cx| {
            if card {
                root.resources.card_hovered = hovered;
            } else {
                root.resources.button_hovered = hovered;
            }
            cx.notify();
        });
    }
}

fn group(theme: Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap_1()
        .pt_2()
        .border_t_1()
        .border_color(rgb(theme.line))
}

fn summary(label: &str, text: String, theme: Theme) -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x_2()
        .text_size(TEXT_XS)
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(label.to_owned()),
        )
        .child(
            div()
                .text_color(rgb(theme.fg[1]))
                .child(text),
        )
}

fn process_row(
    proc: &Process,
    title: Option<&str>,
    show_usage: bool,
    theme: Theme,
) -> impl gpui::IntoElement {
    let pid = proc.pid;
    let name = proc.name.clone();
    let logo = match &proc.owner {
        Owner::Agent(agent) => ui::provider_logo(agent.provider.as_str(), px(13.)),
        _ => None,
    };
    div()
        .id(SharedString::from(format!("resources-pid-{pid}")))
        .debug_selector(move || format!("resources-pid-{pid}"))
        .tooltip(crate::theme::tooltip(format!("PID {pid}")))
        .flex()
        .flex_wrap()
        .justify_between()
        .items_center()
        .gap_x_2()
        .pl_2()
        .text_size(TEXT_XS)
        .child(
            div()
                .min_w_0()
                .flex()
                .flex_wrap()
                .gap_x_1()
                .items_center()
                .children(logo)
                .children(title.map(|title| {
                    let selector = format!("resources-thread-{}-{title}", proc.pid);
                    div()
                        .min_w_0()
                        .truncate()
                        .debug_selector(move || selector)
                        .child(title.to_owned())
                }))
                .child(div().text_color(rgb(theme.fg[1])).child(name)),
        )
        .when(show_usage, |row| row.child(usage_text(proc.usage, true)))
}

fn usage_text(usage: Usage, detail: bool) -> String {
    let percentage = |value: f64| {
        if detail {
            format!("{value:.1}%")
        } else {
            format!("{value:.0}%")
        }
    };
    [
        usage.cpu.map(|value| format!("CPU {}", percentage(value))),
        usage.memory.map(memory),
        usage
            .gpu
            .map(|value| format!("GPU {}", percentage(value))),
        usage.gpu_memory.filter(|_| detail).map(|value| format!("VRAM {}", memory(value))),
        usage
            .private_memory
            .filter(|_| detail)
            .map(|value| format!("プライベート {}", memory(value))),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

fn memory(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{:.0} MiB", bytes as f64 / MIB as f64)
    }
}

/// 1・2・4・5・8 の倍数で上端を切り上げる。
fn nice_ceil(value: f64) -> f64 {
    let exponent = 10f64.powf(value.max(1.).log10().floor());
    let unit = value / exponent;
    let step = [1., 2., 4., 5., 8., 10.]
        .into_iter()
        .find(|step| *step >= unit - 1e-9)
        .unwrap_or(10.);
    step * exponent
}

fn nice_memory(bytes: f64) -> f64 {
    const GIB: f64 = 1024. * 1024. * 1024.;
    const MIB: f64 = 1024. * 1024.;
    let unit = if bytes >= GIB { GIB } else { MIB };
    let top = nice_ceil(bytes / unit) * unit;
    if unit == MIB && top >= GIB { GIB } else { top }
}

/// 上端に合わせた単位で目盛りをそろえる。
fn memory_axis(value: f64, top: f64) -> String {
    const MIB: f64 = 1024. * 1024.;
    const GIB: f64 = 1024. * MIB;
    if top >= GIB {
        format!("{} GiB", trim_number(value / GIB))
    } else {
        format!("{} MiB", trim_number(value / MIB))
    }
}

fn trim_number(value: f64) -> String {
    let text = format!("{value:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

#[derive(Clone, Copy)]
struct Metric {
    label: &'static str,
    value: fn(Usage) -> Option<f64>,
    axis: fn(f64, f64) -> String,
    nice: fn(f64) -> f64,
    axis_min: f64,
}

const METRICS: [Metric; 4] = [
    Metric {
        label: "CPU",
        value: |u| u.cpu,
        axis: |v, _| format!("{v:.0}%"),
        nice: nice_ceil,
        axis_min: 100.,
    },
    Metric {
        label: "メモリ",
        value: |u| u.memory.map(|v| v as f64),
        axis: memory_axis,
        nice: nice_memory,
        axis_min: (1024 * 1024) as f64,
    },
    Metric {
        label: "GPU",
        value: |u| u.gpu,
        axis: |v, _| format!("{v:.0}%"),
        nice: nice_ceil,
        axis_min: 100.,
    },
    Metric {
        label: "専用 GPU メモリ",
        value: |u| u.gpu_memory.map(|v| v as f64),
        axis: memory_axis,
        nice: nice_memory,
        axis_min: (1024 * 1024) as f64,
    },
];

fn charts(
    rows: &VecDeque<Reading>,
    now: Instant,
    select: fn(&Reading) -> Usage,
    total_memory: Option<u64>,
    theme: Theme,
) -> Option<Div> {
    let cards: Vec<_> = METRICS
        .into_iter()
        .filter_map(|metric| {
            let series: Vec<_> = rows
                .iter()
                .map(|row| {
                    let x = (1.
                        - now.saturating_duration_since(row.at).as_secs_f32()
                            / HISTORY.as_secs_f32())
                    .max(0.);
                    (x, (metric.value)(select(row)))
                })
                .collect();
            series
                .iter()
                .any(|(_, value)| value.is_some())
                .then(|| chart(metric, series, total_memory, theme))
        })
        .collect();
    if cards.is_empty() {
        return None;
    }
    let mut cards = cards.into_iter();
    let mut grid = div().flex().flex_col().gap_2();
    while let Some(left) = cards.next() {
        grid = grid.child(
            div()
                .flex()
                .gap_3()
                .child(left)
                .child(cards.next().unwrap_or_else(|| div().flex_1())),
        );
    }
    Some(grid)
}

fn chart(
    metric: Metric,
    series: Vec<(f32, Option<f64>)>,
    total_memory: Option<u64>,
    theme: Theme,
) -> Div {
    let memory_top = total_memory
        .filter(|_| metric.label == "メモリ")
        .map(|bytes| bytes as f64);
    let top = (metric.nice)(memory_top.unwrap_or_else(|| {
        series
            .iter()
            .filter_map(|(_, value)| *value)
            .fold(metric.axis_min, f64::max)
    }));
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .text_size(TEXT_MICRO)
        .debug_selector(move || format!("resources-chart-{}", metric.label))
        .child(ui::section_heading(metric.label, theme))
        .child(
            div()
                .flex()
                .gap_1()
                .h(px(52.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .justify_between()
                        .w(crate::theme::SP_12)
                        .flex_shrink_0()
                        .text_right()
                        .font_family(crate::theme::font_mono())
                        .text_color(rgb(theme.fg[1]))
                        .child((metric.axis)(top, top))
                        .child((metric.axis)(0., top)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .relative()
                        .border_b_1()
                        .border_t_1()
                        .border_color(rgb(theme.line))
                        .child(
                            gpui::canvas(
                                |_, _, _| (),
                                move |bounds, (), window, _| {
                                    let mut path = PathBuilder::stroke(px(1.5));
                                    let mut previous = None;
                                    for (x, value) in series {
                                        let Some(value) = value else {
                                            previous = None;
                                            continue;
                                        };
                                        let x_pos = bounds.left()
                                            + px(1.)
                                            + (bounds.size.width - px(2.)).max(px(0.)) * x;
                                        let y_pos = bounds.top()
                                            + px(1.)
                                            + (bounds.size.height - px(2.))
                                                * (1. - (value / top).clamp(0., 1.) as f32);
                                        let p = point(x_pos, y_pos);
                                        if previous.is_some_and(|last| {
                                            x - last
                                                <= (SAMPLE_BACKGROUND + Duration::from_secs(2)).as_secs_f32()
                                                    / HISTORY.as_secs_f32()
                                        }) {
                                            path.line_to(p);
                                        } else {
                                            path.move_to(p);
                                            window.paint_quad(gpui::fill(
                                                Bounds::new(
                                                    p - point(px(1.), px(1.)),
                                                    size(px(2.), px(2.)),
                                                ),
                                                rgb(theme.fg[1]),
                                            ));
                                        }
                                        previous = Some(x);
                                    }
                                    if let Ok(path) = path.build() {
                                        window.paint_path(path, rgb(theme.fg[1]));
                                    }
                                },
                            )
                            .size_full(),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .justify_between()
                .text_color(rgb(theme.fg[1]))
                .child("5 分前")
                .child("現在"),
        )
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use hisyocode_core::agent::{location::Location, ProviderId, ThreadId};

    #[test]
    fn inactive_resources_skip_footer_samples_and_resume_when_opened() {
        let mut root = RootView::with_sessions(Vec::new());
        let at = Instant::now();
        root.resources.last_sample = Some(at);
        root.resources.button_hovered = true;
        root.fill.prefs.show_resources = true;
        root.unread.focused = false;
        assert_eq!(root.resources_visible(), (false, false));
        assert!(!root.resources.sample_due(at + SAMPLE_FOOTER, false, false));
        assert!(root.resources.sample_due(at + SAMPLE_BACKGROUND, false, false));

        root.unread.focused = true;
        assert_eq!(root.resources_visible(), (true, true));
        assert!(root.resources.sample_due(at + SAMPLE_EVERY, true, true));
        root.resources.close_card();
        assert_eq!(root.resources_visible(), (true, false));
        assert!(root.resources.sample_due(at + SAMPLE_EVERY, true, false));
        root.resources.received = 2;
        assert!(!root.resources.sample_due(at + SAMPLE_EVERY, true, false));
        assert!(root.resources.sample_due(at + SAMPLE_FOOTER, true, false));
    }

    #[test]
    fn resources_distinguish_unavailable_gpu_from_measured_zero() {
        assert_eq!(usage_text(Usage::default(), true), "");
        let zero = Usage {
            gpu: Some(0.),
            gpu_memory: Some(0),
            ..Usage::default()
        };
        assert_eq!(usage_text(zero, true), "GPU 0.0% · VRAM 0 MiB");
    }
    fn fake_sample(at: Instant) -> Sample {
        let agent = AgentProcess {
            pid: 415,
            provider: ProviderId("codex".into()),
            thread: ThreadId("fake-thread".into()),
            title: Some("動作確認".into()),
            native_session_id: None,
            location: Location::Wsl {
                distro: "Ubuntu".into(),
            },
            guest_pid: Some(416),
        };
        Sample {
            host: Domain {
                at,
                distro: None,
                used_memory: None,
                total_memory: Some(16 * 1024 * 1024 * 1024),
                processes: vec![
                    Process {
                        pid: 412,
                        name: "hisyocode".into(),
                        owner: Owner::App,
                        usage: Usage {
                            cpu: Some(1.),
                            memory: Some(400 * 1024 * 1024),
                            gpu: Some(4.),
                            ..Usage::default()
                        },
                    },
                    Process {
                        pid: 413,
                        name: "hisyocode-server".into(),
                        owner: Owner::Server,
                        usage: Usage {
                            cpu: Some(1.),
                            memory: Some(10 * 1024 * 1024),
                            ..Usage::default()
                        },
                    },
                    Process {
                        pid: 414,
                        name: "vmmemWSL".into(),
                        owner: Owner::WslVm,
                        usage: Usage {
                            cpu: Some(31.),
                            memory: Some(4 * 1024 * 1024 * 1024),
                            ..Usage::default()
                        },
                    },
                    Process {
                        pid: 415,
                        name: "wsl.exe".into(),
                        owner: Owner::Agent(agent.clone()),
                        usage: Usage {
                            cpu: Some(1.),
                            memory: Some(10 * 1024 * 1024),
                            ..Usage::default()
                        },
                    },
                ],
            },
            guests: vec![std::sync::Arc::new(Domain {
                at,
                distro: Some("Ubuntu".into()),
                used_memory: Some(3 * 1024 * 1024 * 1024),
                total_memory: Some(8 * 1024 * 1024 * 1024),
                processes: vec![Process {
                    pid: 416,
                    name: "codex".into(),
                    owner: Owner::Agent(agent),
                    usage: Usage {
                        cpu: Some(20.),
                        memory: Some(800 * 1024 * 1024),
                        ..Usage::default()
                    },
                }],
            })],
        }
    }

    #[gpui::test]
    fn resources_footer_and_immediate_hover_render_owned_processes(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.fill.prefs.show_resources = true;
            root.fill.sidebar.width = 320;
            root.sidebar.collapsed = false;
            root.resources.receive(fake_sample(Instant::now()));
            root
        });
        cx.simulate_resize(size(px(720.), px(480.)));
        let draw = |cx: &mut VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let move_to = |cx: &mut VisualTestContext, position| {
            cx.simulate_mouse_move(position, None, Modifiers::default());
            draw(cx);
        };
        draw(cx);
        assert!(cx.debug_bounds("resources-text-CPU 3%").is_some());
        assert!(cx.debug_bounds("resources-hover").is_none());

        let footer = cx.debug_bounds("sidebar-footer").unwrap();
        let terminal = cx.debug_bounds("sidebar-terminal").unwrap();
        assert_eq!(footer.right() - terminal.right(), SP_2);
        assert_eq!(terminal.size.height, terminal.size.width);
        for selector in ["settings.open", "usage.open", "resources-footer"] {
            let button = cx.debug_bounds(selector).unwrap();
            assert_eq!(button.top(), terminal.top(), "{selector}");
            assert_eq!(button.bottom(), terminal.bottom(), "{selector}");
            assert!(button.right() < terminal.left(), "{selector}");
        }

        let trigger = cx.debug_bounds("resources-footer").unwrap().center();
        move_to(cx, trigger);
        let card = cx.debug_bounds("resources-hover").unwrap();
        assert!(card.left() >= px(0.) && card.right() <= px(720.));
        assert!(card.top() >= px(0.) && card.bottom() <= px(480.));
        for selector in [
            "resources-pid-412",
            "resources-pid-413",
            "resources-pid-415",
            "resources-pid-416",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "{selector}");
        }
        assert!(cx.debug_bounds("resources-thread-416-動作確認").is_some());
        assert!(cx.debug_bounds("resources-pid-414").is_none());
        move_to(cx, card.center());
        assert!(view.read_with(cx, |root, _| root.resources.card_hovered));
        move_to(cx, point(px(700.), px(30.)));
        assert!(!view.read_with(cx, |root, _| root.resources.hovered()));

        view.update(cx, |root, cx| {
            root.sidebar.collapsed = true;
            cx.notify();
        });
        draw(cx);
        let icon = cx.debug_bounds("resources-icon").unwrap();
        let button = cx.debug_bounds("resources-footer").unwrap();
        assert!(button.size.width < px(36.));
        assert!(button.contains(&icon.center()));
        let trigger = button.center();
        move_to(cx, trigger);
        assert!(cx.debug_bounds("resources-hover").is_some());

        view.update(cx, |root, cx| {
            root.fill.prefs.show_resources = false;
            root.resources.close_card();
            cx.notify();
        });
        draw(cx);
        move_to(cx, trigger);
        cx.simulate_click(trigger, Modifiers::default());
        view.read_with(cx, |root, _| {
            assert!(!root.resources.hovered());
            assert!(!root.settings.open);
        });
    }

    #[gpui::test]
    fn agent_rows_ask_before_stopping_their_thread(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.fill.prefs.show_resources = false;
            root
        });
        view.update(cx, |root, cx| {
            root.resources.receive(fake_sample(Instant::now()));
            root.dispatch("settings.resources").unwrap();
            cx.notify();
        });
        cx.simulate_resize(size(px(960.), px(1400.)));
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("resources-stop-fake-thread").is_some());
        view.update(cx, |root, cx| {
            root.ask_resource_stop(ThreadId("fake-thread".into()), "動作確認");
            cx.notify();
        });
        view.read_with(cx, |root, _| {
            let pending = root.pending_confirm.as_ref().unwrap();
            assert_eq!(pending.command, "resource.stop");
            assert_eq!(root.resources.pending_stop.as_ref().map(|id| id.as_str()), Some("fake-thread"));
        });
    }

    #[gpui::test]
    fn footer_keeps_its_width_before_the_first_cpu_value(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.fill.prefs.show_resources = true;
            root.fill.sidebar.width = 320;
            root.sidebar.collapsed = false;
            root
        });
        cx.simulate_resize(size(px(720.), px(480.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let before = cx.debug_bounds("resources-footer").unwrap();
        assert!(cx.debug_bounds("resources-icon").is_none());
        view.update(cx, |root, cx| {
            root.resources.receive(fake_sample(Instant::now()));
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let after = cx.debug_bounds("resources-footer").unwrap();
        assert_eq!(before.size.width, after.size.width);
        assert_eq!(before.origin, after.origin);
    }

    #[gpui::test]
    fn resource_settings_page_draws_history_with_footer_hidden(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.fill.prefs.show_resources = false;
            root
        });
        view.update(cx, |root, cx| {
            let at = Instant::now();
            root.resources.receive(fake_sample(at - SAMPLE_EVERY));
            root.resources.receive(fake_sample(at));
            root.dispatch("settings.resources").unwrap();
            assert_eq!(root.settings.page(), crate::settings::Page::Resources);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("resources-page").is_some());
        assert!(cx.debug_bounds("resources-chart-CPU").is_some());
        assert!(cx.debug_bounds("resources-chart-メモリ").is_some());
        assert!(cx.debug_bounds("resources-chart-GPU").is_some());
        assert!(cx.debug_bounds("resources-footer").is_none());
    }
}

#[cfg(test)]
mod axis_tests {
    use super::*;

    #[test]
    fn axis_labels_use_round_values_and_one_unit() {
        let gib = 1024. * 1024. * 1024.;
        let top = nice_memory(39.17 * gib);
        assert_eq!(memory_axis(top, top), "40 GiB");
        assert_eq!(memory_axis(0., top), "0 GiB");
        let top = nice_memory(300. * 1024. * 1024.);
        assert_eq!(memory_axis(top, top), "400 MiB");
        assert_eq!(nice_ceil(100.), 100.);
        assert_eq!(nice_ceil(130.), 200.);
    }
}
