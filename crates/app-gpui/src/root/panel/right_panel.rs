//! One project panel for files, diffs and thread details.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::sync::{Arc, Weak};

use gpui::prelude::*;
use gpui::{
    div, px, rgb, AnyElement, ClickEvent, ClipboardItem, Context, CursorStyle, Font, MouseButton,
    MouseDownEvent, Pixels, Window,
};
use hisyocode_core::{
    agent::location::Location,
    text::file_view, project::project_actions, project::project_files, project::project_ports,
    session::{Session, Timestamp, Turn, TurnItem},
    session::session_hooks,
    session::session_prompts::{self, InjectedPrompt, Prompts},
    subagents::{self, agy},
    terminal::ProjectDirectory,
    session::thread_details::{self, ArtifactSource},
    threads::ThreadKey,
};

use super::link_menu::{with_link_actions, LinkItem};
use crate::latest::Latest;
use crate::remote::{RemoteAgent, RemoteThread};
use super::{
    input_field, toolbar_button, Focus, InputField,
    RootView, Theme,
};
use crate::{session_list, theme::{self, single_line}, ui::{self, icon_button, ButtonVariant, Icon}};

mod hooks;
use hooks::{Disclosure, HookListItem, HookRow};

pub(in crate::root) mod lsp_panel;
mod mcp;

mod device_panel;

mod shell_subagents;
use shell_subagents::ShellSubagents;

mod development_preview;
pub(in crate::root) use development_preview::PreviewField;
use development_preview::{preview_button, DevelopmentPreview};

pub(in crate::root) use hisyocode_core::ui_prefs::PanelTab;

mod agy_view;
mod artifacts;
mod rows;
mod swarm_view;

use agy_view::{AgySource, AgySubagents};
use artifacts::Artifacts;
#[cfg(test)]
use artifacts::ArtifactRow;
use rows::{
    agy_subagent_detail, elapsed_time, expandable_panel_row, panel_heading, panel_message,
    panel_row_text, prompt_heading, prompt_row, provider_status, subagent_row,
};
pub(in crate::root) use rows::panel_scroll;

const TABS: [(PanelTab, &str); 16] = [
    (PanelTab::Files, "ファイル"),
    (PanelTab::Diff, "差分"),
    (PanelTab::Plan, "計画"),
    (PanelTab::Browser, "ブラウザ"),
    (PanelTab::Artifacts, "成果物"),
    (PanelTab::Subagents, "サブエージェント"),
    (PanelTab::Issue, "Issue"),
    (PanelTab::Pull, "PR"),
    (PanelTab::Actions, "Actions"),
    (PanelTab::Projects, "Projects"),
    (PanelTab::Tracker, "課題"),
    (PanelTab::Hooks, "フック"),
    (PanelTab::Prompts, "プロンプト"),
    (PanelTab::Mcp, "MCP"),
    (PanelTab::Lsp, "LSP"),
    (PanelTab::Devices, "エミュレーター"),
];

#[derive(Default)]
pub(in crate::root) struct RightPanel {
    pub(in crate::root) address: String,
    pub(in crate::root) preview: DevelopmentPreview,
    pub(in crate::root) popout: crate::root::preview::popout::PopoutState,
    browser_actions: Vec<(PathBuf, project_actions::ProjectAction)>,
    pub(in crate::root) overflow_open: bool,
    tab_widths: RefCell<Option<TabWidths>>,
    visible_tab: Option<PanelTab>,
    reveal: f32,
    reveal_motion: Option<PanelReveal>,
    reveal_initialized: bool,
    port_project: Option<PanelSource<ProjectDirectory>>,
    port_read_at: Option<Instant>,
    ports: Latest<BTreeMap<u16, String>>,
    port_reading: bool,
    expanded: BTreeSet<(ThreadKey, String)>,
    agy: AgySubagents,
    swarm: swarm_view::SwarmPanel,
    shell: ShellSubagents,
    filesystems: session_hooks::Filesystems,
    hooks: HookPanel,
    mcp: mcp::McpPanel,
    pub(in crate::root) lsp: lsp_panel::LspPanel,
    devices: device_panel::DevicePanel,
    prompts: PromptPanel,
    artifacts: Artifacts,
}

struct TabWidths {
    font: Font,
    font_size: Pixels,
    choices: Vec<(PanelTab, &'static str)>,
    sizes: Vec<Pixels>,
}

impl RightPanel {
    pub(in crate::root) fn device_text(&self) -> &str {
        self.devices.text()
    }

    pub(in crate::root) fn set_device_text(&mut self, text: String) {
        self.devices.set_text(text);
    }
}

struct PanelReveal {
    from: f32,
    to: f32,
    started: Instant,
}

impl PanelReveal {
    fn fraction(&self, now: Instant) -> f32 {
        let progress = (now.saturating_duration_since(self.started).as_secs_f32()
            / theme::MOTION_BASE.as_secs_f32()).min(1.);
        self.from + (self.to - self.from) * theme::ease_out(progress)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PromptSessionStamp {
    id: String,
    turns: usize,
    updated_at: Option<Timestamp>,
    last_turn_active: bool,
}

#[derive(Default)]
struct PromptPanel {
    source: Option<PanelSource<session_prompts::Query>>,
    reader: Option<session_prompts::Reader>,
    checked_at: Option<Instant>,
    read_stamp: Option<PromptSessionStamp>,
    reading: bool,
    data: Prompts,
    error: bool,
}

#[derive(Clone, PartialEq, Eq)]
enum PanelSource<T> {
    Local(T),
    Remote(RemoteThread),
}

/// 接続や休止で変わる native_id を除いて比べる。同じ会話なら、読めた内容を残したまま読み直す。
trait SameThread {
    fn same_thread(&self, other: &Self) -> bool;
}

impl<T: SameThread> SameThread for PanelSource<T> {
    fn same_thread(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local(old), Self::Local(new)) => old.same_thread(new),
            (Self::Remote(old), Self::Remote(new)) => old == new,
            _ => false,
        }
    }
}

impl SameThread for session_prompts::Query {
    fn same_thread(&self, other: &Self) -> bool {
        Self { native_id: other.native_id.clone(), ..self.clone() } == *other
    }
}

impl SameThread for AgySource {
    fn same_thread(&self, other: &Self) -> bool {
        Self { native_id: other.native_id.clone(), ..self.clone() } == *other
    }
}

#[derive(Clone, PartialEq, Eq)]
struct HookSource {
    thread: Option<String>,
    provider: session_hooks::Provider,
    location: Location,
    cwd: Option<PathBuf>,
}

struct HookPanel {
    source: Option<PanelSource<HookSource>>,
    reader: Option<session_hooks::Reader>,
    reading: bool,
    /// 次に表示したとき、同じ会話でも読み直す。
    stale: bool,
    rows: Vec<HookRow>,
    toggled: BTreeSet<Disclosure>,
    error: bool,
    list: gpui::ListState,
    list_items: RefCell<Vec<HookListItem>>,
    list_thread: RefCell<Option<ThreadKey>>,
    reset_list: Cell<bool>,
}

impl Default for HookPanel {
    fn default() -> Self {
        Self {
            source: None,
            reader: None,
            reading: false,
            stale: false,
            rows: Vec::new(),
            toggled: BTreeSet::new(),
            error: false,
            list: gpui::ListState::new(0, gpui::ListAlignment::Top, px(160.)),
            list_items: RefCell::new(Vec::new()),
            list_thread: RefCell::new(None),
            reset_list: Cell::new(false),
        }
    }
}

impl HookPanel {
    fn sync_list(&self, items: Vec<HookListItem>, thread: Option<ThreadKey>) {
        let mut previous = self.list_items.borrow_mut();
        let mut previous_thread = self.list_thread.borrow_mut();
        if self.reset_list.replace(false) || *previous_thread != thread {
            self.list.reset(items.len());
        } else if *previous != items {
            let prefix = previous.iter().zip(&items).take_while(|(a, b)| a == b).count();
            let suffix = previous[prefix..]
                .iter()
                .rev()
                .zip(items[prefix..].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            self.list.splice(
                prefix..previous.len() - suffix,
                items.len() - prefix - suffix,
            );
        }
        *previous = items;
        *previous_thread = thread;
    }
}

fn panel_tab_selector(tab: PanelTab, index: usize) -> String {
    match tab {
        PanelTab::Worker => "right-panel-tab-worker".into(),
        PanelTab::Swarm => "right-panel-tab-swarm".into(),
        PanelTab::Plan => "right-panel-tab-plan".into(),
        PanelTab::Hermes => "right-panel-tab-hermes".into(),
        _ => format!("right-panel-tab-{}", index.saturating_sub(usize::from(index > 2))),
    }
}

fn panel_tab_layout(
    choices: &[(PanelTab, &str)],
    sizes: &[gpui::Pixels],
    active: PanelTab,
    available: gpui::Pixels,
    control: gpui::Pixels,
) -> (Vec<usize>, Vec<usize>) {
    let used = |index: usize| sizes[index] + theme::SP_1;
    if (0..choices.len()).map(used).fold(px(0.), |sum, size| sum + size) - theme::SP_1 <= available {
        return ((0..choices.len()).collect(), Vec::new());
    }

    let capacity = available - control;
    let mut left = capacity;
    let mut visible: Vec<_> = (0..choices.len()).take_while(|&index| {
        let fits = left >= used(index);
        if fits {
            left -= used(index);
        }
        fits
    }).collect();
    if let Some(active) = choices.iter().position(|(tab, _)| *tab == active)
        .filter(|index| !visible.contains(index))
    {
        // Keep the current tab in the strip even when it came from the menu.
        while left < used(active) {
            let Some(last) = visible.pop() else { break };
            left += used(last);
        }
        visible.push(active);
    }
    let overflow = (0..choices.len()).filter(|index| !visible.contains(index)).collect();
    (visible, overflow)
}

impl RootView {
    pub(in crate::root) fn sync_right_panel_reveal(&mut self, window: &Window, cx: &mut Context<Self>) {
        let tab = self.panel_tab();
        let visible = !self.settings.open && !self.usage_page.open;
        let animate = visible && window.is_window_active() && !theme::reduce_motion(cx);
        let now = cx.background_executor().now();
        let state = &mut self.right_panel;
        let target = if tab.is_some() { 1. } else { 0. };
        if !state.reveal_initialized || !animate {
            state.reveal_initialized = true;
            state.reveal = target;
            state.reveal_motion = None;
        } else {
            if let Some(motion) = &state.reveal_motion {
                state.reveal = motion.fraction(now);
            }
            if state.reveal == target {
                state.reveal_motion = None;
            } else {
                if state.reveal_motion.as_ref().is_none_or(|motion| motion.to != target) {
                    state.reveal_motion = Some(PanelReveal { from: state.reveal, to: target, started: now });
                }
                window.request_animation_frame();
            }
        }
        if tab.is_some() || state.reveal_motion.is_none() {
            state.visible_tab = tab;
        }
        if tab.is_none() || !visible {
            state.overflow_open = false;
        }
    }

    pub(in crate::root) fn sync_right_panel_content(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Keep the current tab's data until the clip reaches zero on close.
        self.sync_session_mcp(cx);
        self.sync_lsp_panel(cx);
        if self.panel_tab().is_none() && self.right_panel.visible_tab.is_some() {
            if self.thread_context_breakdown_visible() {
                self.sync_session_prompts(cx);
            }
            return;
        }
        self.sync_project_files(cx);
        self.sync_artifacts(cx);
        self.sync_session_hooks(cx);
        self.sync_session_prompts(cx);
        self.sync_devices(window, cx);
        if !self.desktop_services || self.is_any_window_active(window, cx) {
            if !self.settings.open && !self.usage_page.open {
                self.sync_browser_ports(cx);
                self.sync_agy_subagents(cx);
                self.sync_agy_swarm(cx);
                self.sync_shell_subagents(cx);
            }
            self.sync_github(cx);
        }
    }

    pub(in crate::root) fn rendered_right_panel_tab(&self) -> Option<PanelTab> {
        self.panel_tab().or(self.right_panel.visible_tab)
    }

    pub(in crate::root) fn right_panel_fraction(&self) -> f32 {
        if self.right_panel.reveal_initialized {
            self.right_panel.reveal
        } else if self.panel_tab().is_some() {
            1.
        } else {
            0.
        }
    }

    pub(in crate::root) fn render_right_panel_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let open = self.panel_tab().is_some();
        let label = if open {
            "右パネルを閉じる"
        } else {
            "右パネルを開く"
        };
        let toggle = icon_button("right-panel-toggle", Icon::PanelRight, self.label(label), ButtonVariant::Ghost, open, true, theme)
            .debug_selector(|| "right-panel-toggle".into())
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.toggle_right_panel();
                root.ensure_focus_for_window(window, cx).focus(window);
                cx.notify();
            }));
        div().flex().items_center().gap(theme::SP_1)
            .child(self.render_side_toggle(cx))
            .child(toggle)
            .into_any_element()
    }

    pub(in crate::root) fn render_right_panel(
        &self,
        tab: PanelTab,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current();
        let mut choices = TABS.to_vec();
        if self.is_agy_panel_session() {
            choices.push((PanelTab::Worker, "ワーカー"));
            choices.push((PanelTab::Swarm, "Swarm"));
        }
        if self.hermes.enabled() || self.displaying_hermes() || tab == PanelTab::Hermes {
            choices.push((PanelTab::Hermes, "Hermes"));
        }

        let rem = window.rem_size();
        let mut text = window.text_style();
        text.font_weight = gpui::FontWeight::MEDIUM;
        let font = text.font();
        let font_size = theme::TEXT_SM.to_pixels(rem);
        let mut widths = self.right_panel.tab_widths.borrow_mut();
        if widths.as_ref().is_none_or(|widths|
            widths.font != font || widths.font_size != font_size || widths.choices != choices
        ) {
            let sizes = choices.iter().map(|(_, label)| {
                let run = text.to_run(label.len());
                window.text_system()
                    .shape_line((*label).into(), font_size, &[run], None)
                    .width.ceil() + theme::SP_2 * 2. + theme::SP_HALF
            }).collect();
            *widths = Some(TabWidths { font, font_size, choices: choices.clone(), sizes });
        }
        let sizes = &widths.as_ref().unwrap().sizes;
        let control = theme::CONTROL_SM_H.to_pixels(rem);
        let popout_button = !self.popout_open();
        let reserved = control + if popout_button { control + theme::SP_1 } else { px(0.) };
        let available = px(width) - theme::SP_2 * 2. - reserved - theme::SP_1 - px(1.);
        let (visible, overflow) = panel_tab_layout(&choices, sizes, tab, available, control);
        let strip = ui::tabs("right-panel-tabs", theme);
        let tabs = visible.into_iter().map(|index| {
            let (item, label) = choices[index];
            let selector = panel_tab_selector(item, index);
            strip.item(("right-panel-tab", index), label, item == tab, true)
                .w(sizes[index]).flex_shrink_0()
                .debug_selector(move || selector.clone())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.select_right_panel_tab(item);
                    root.notify_right_panel(cx);
                }))
        });
        let tabs = strip.row(tabs).flex_1().min_w_0();
        let other = (!overflow.is_empty()).then(|| {
            let open = self.right_panel.overflow_open;
            crate::ui::trigger_icon_button("right-panel-more", Icon::Ellipsis, "その他", open, theme)
                .debug_selector(|| "right-panel-more".into())
                .relative()
                .tab_index(0)
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.right_panel.overflow_open = !root.right_panel.overflow_open;
                    root.notify_right_panel(cx);
                }))
                .when(open, |trigger| trigger.child(ui::trigger_popover(
                    gpui::Corner::TopRight,
                    ui::popover_surface(theme).id("right-panel-more-menu")
                        .w(theme::MENU_W_MIN).p(theme::SP_1)
                        .flex().flex_col().overflow_y_scroll()
                        .children(overflow.into_iter().map(|index| {
                            let (item, label) = choices[index];
                            let selector = panel_tab_selector(item, index);
                            ui::menu_row(("right-panel-more-item", index), None, label, item == tab, true, theme)
                                .tab_index(0)
                                .debug_selector(move || selector.clone())
                                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                    cx.stop_propagation();
                                    root.select_right_panel_tab(item);
                                    root.ensure_focus_for_window(window, cx).focus(window);
                                    root.notify_right_panel(cx);
                                }))
                        })),
                    None,
                )))
        });
        let body = match tab {
            PanelTab::Files => self.render_project_files(cx),
            PanelTab::Diff if self.archived_worktree_in_panel() => self.render_file_view(cx),
            PanelTab::Diff => self.render_diff_panel(cx),
            PanelTab::Plan => self.render_plan_tab(theme, cx),
            PanelTab::Browser => self.render_browser_tab(theme, cx),
            PanelTab::Artifacts => self.render_artifacts_tab(theme, cx),
            PanelTab::Subagents => self.render_subagents_tab(theme, cx),
            PanelTab::Hooks => self.render_hooks_tab(theme, cx),
            PanelTab::Prompts => self.render_prompts_tab(theme, cx),
            PanelTab::Mcp => self.render_mcp_tab(theme, cx),
            PanelTab::Lsp => self.render_lsp_tab(theme, cx),
            PanelTab::Devices => self.render_devices_tab(theme, cx),
            PanelTab::Worker => self.render_agy_worker_tab(theme, cx),
            PanelTab::Swarm => self.render_swarm_tab(theme, cx),
            PanelTab::Tracker => self.render_tracker_tab(theme, cx),
            PanelTab::Issue | PanelTab::Pull | PanelTab::Actions | PanelTab::Projects => self.render_github_tab(tab, theme, cx),
            PanelTab::Hermes => self.render_hermes_right_panel(theme, cx),
        };
        div()
            .id("right-panel")
            .debug_selector(|| "right-panel".into())
            .relative()
            .w(px(width))
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .bg(rgb(theme.bg[0]))
            .child(div().absolute().left_0().top_0().bottom_0().w(px(1.)).bg(rgb(theme.line)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_shrink_0()
                    .h(theme::TOPBAR_H)
                    .gap(theme::SP_1)
                    .px(theme::SP_2)
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .child(tabs)
                    .children(other)
                    .when(popout_button, |bar| {
                        bar.child(
                            icon_button(
                                "right-panel-popout",
                                Icon::ExternalLink,
                                "別ウィンドウで開く",
                                ButtonVariant::Ghost,
                                false,
                                true,
                                theme,
                            )
                            .debug_selector(|| "right-panel-popout".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, _| {
                                root.request_toggle_popout();
                            })),
                        )
                    })
                    .child(
                        crate::ui::icon_close_button("right-panel-close", "パネルを閉じる", theme)
                            .debug_selector(|| "right-panel-close".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                if let Some(tab) = root.panel_tab() {
                                    let _ = root.toggle_panel_tab(tab);
                                    root.ensure_focus_for_window(window, cx).focus(window);
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(ui::surface_motion(
                ("right-panel-body", tab as usize),
                div().flex().flex_col().flex_1().min_w_0().min_h_0().child(body),
                theme::MOTION_FAST,
                px(0.),
            ))
            .child(
                div()
                    .id("right-panel-resize")
                    .debug_selector(|| "right-panel-resize".into())
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(theme::SP_1)
                    .cursor(CursorStyle::ResizeLeftRight)
                    .hover(|edge| edge.bg(rgb(theme.line_strong)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |root, event: &MouseDownEvent, _, _| {
                            root.begin_right_panel_drag(event.position.x, width)
                        }),
                    ),
            )
            .into_any_element()
    }

    fn select_right_panel_tab(&mut self, tab: PanelTab) {
        self.right_panel.overflow_open = false;
        if tab == PanelTab::Hermes {
            self.open_hermes_panel();
        } else if self.panel_tab() != Some(tab) {
            self.show_panel_tab(tab);
        }
    }

    fn panel_key(&self) -> Option<ThreadKey> {
        if self.displaying_web_plugin() {
            self.plugins.context_key.clone()
        } else {
            self.displayed_key()
        }
    }

    fn panel_remote(&self) -> Option<(&super::RemotePanel, &super::ThreadId)> {
        if self.displaying_web_plugin() {
            let (remote_id, thread) = self.plugins.context_remote.as_ref()?;
            let remote = self.remotes.iter().find(|remote| remote.remote.id == *remote_id)?;
            Some((remote, thread))
        } else {
            self.selected_remote()
        }
    }

    fn panel_session(&self) -> Option<&Session> {
        if self.new_thread.open {
            None
        } else if let Some((remote, thread)) = self.panel_remote() {
            remote.session(thread)
        } else if self.displaying_web_plugin() {
            self.plugins.context_session.as_deref()
        } else {
            self.list.selected_session()
        }
    }

    pub(in crate::root) fn panel_remote_thread(&self) -> Option<RemoteThread> {
        let (remote, thread) = self.panel_remote()?;
        Some(remote.thread_source(thread))
    }

    pub(in crate::root) fn panel_remote_agent(&self, source: &RemoteThread) -> Option<RemoteAgent> {
        self.remotes.iter().find(|remote| remote.owns(source)).map(|remote| remote.agent())
    }

    pub(in crate::root) fn provider_config_query(&self) -> Option<session_prompts::Query> {
        if self.displaying_hermes() || self.panel_remote_thread().is_some()
            || self.composer_remote().is_some() || self.terminal_remote() || self.displaying_web_plugin()
        {
            return None;
        }
        if let Some(session) = self.panel_session() {
            return Some(session_prompts::Query {
                provider: session_prompts::Query::provider(&session.agent)?,
                location: self.live.session_location(session),
                cwd: session.cwd.clone(),
                thread: session.id.0.clone(),
                native_id: None,
            });
        }
        let cwd = self.current_workspace().map(|workspace| workspace.folder.as_str())
            .unwrap_or_else(|| self.new_thread.cwd.trim());
        Some(session_prompts::Query {
            provider: session_prompts::Provider::for_id(self.composer_provider()?.as_str())?,
            location: self.composer_location(),
            cwd: (!cwd.is_empty()).then(|| PathBuf::from(cwd)),
            thread: String::new(),
            native_id: None,
        })
    }

    pub(in crate::root) fn provider_config_hook_provider(&self) -> Option<session_hooks::Provider> {
        if let Some(session) = self.panel_session() {
            session_hooks::Provider::for_agent(&session.agent)
        } else {
            session_hooks::Provider::for_id(self.composer_provider()?.as_str())
        }
    }

    pub(in crate::root) fn provider_config_filesystems(&self) -> session_hooks::Filesystems {
        self.right_panel.filesystems.clone()
    }

    pub(in crate::root) fn refresh_provider_config_panels(&mut self, cx: &mut Context<Self>) {
        self.right_panel.prompts.checked_at = None;
        self.right_panel.hooks.stale = true;
        self.sync_session_prompts(cx);
        self.sync_session_hooks(cx);
        self.notify_right_panel(cx);
    }

    fn hook_source(&self) -> Option<PanelSource<HookSource>> {
        if self.displaying_hermes() {
            return None;
        }
        if let Some(session) = self.panel_session() {
            let provider = session_hooks::Provider::for_agent(&session.agent)?;
            if let Some(remote) = self.panel_remote_thread() {
                return Some(PanelSource::Remote(remote));
            }
            return Some(PanelSource::Local(HookSource {
                thread: Some(session.id.0.clone()),
                provider,
                location: self.live.session_location(session),
                cwd: session.cwd.clone(),
            }));
        }
        if self.displaying_web_plugin() || self.terminal_remote() || self.composer_remote().is_some() {
            return None;
        }
        let cwd = self.current_workspace().map(|workspace| workspace.folder.as_str())
            .unwrap_or_else(|| self.new_thread.cwd.trim());
        let provider = session_hooks::Provider::for_id(self.composer_provider()?.as_str())?;
        Some(PanelSource::Local(HookSource {
            thread: None,
            provider,
            location: self.composer_location(),
            cwd: (!cwd.is_empty()).then(|| PathBuf::from(cwd)),
        }))
    }

    pub(in crate::root) fn sync_session_hooks(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Hooks) {
            self.right_panel.hooks.stale = true;
            return;
        }
        let source = self.hook_source();
        let remote = match &source {
            Some(PanelSource::Remote(source)) => self.panel_remote_agent(source),
            _ => None,
        };
        let state = &mut self.right_panel.hooks;
        if state.source != source {
            state.rows.clear();
            state.toggled.clear();
            state.reset_list.set(true);
            state.error = false;
            state.source = source.clone();
            state.stale = true;
        }
        // Retry for the current selection once the cache returns.
        if state.reading || !std::mem::take(&mut state.stale) {
            return;
        }
        let Some(source) = source else { return };
        let home = self.term_base.clone();
        let filesystems = self.right_panel.filesystems.clone();
        let mut reader = state.reader.take().unwrap_or_default();
        state.reading = true;
        cx.spawn(async move |view, cx| {
            let query = source.clone();
            let (reader, rows) = cx.background_executor().spawn(async move {
                let rows = match query {
                    PanelSource::Local(query) => {
                        let home = home.unwrap_or_else(hisyocode_core::sys::home_dir);
                        Ok(filesystems.resolve(home, &query.location).map_or_else(Vec::new, |fs| {
                            let rows = reader.read(&[query.provider], &fs, &query.location, query.cwd.as_deref());
                            hooks::prepare_rows(rows, &fs, &query.location, query.cwd.as_deref())
                        }))
                    }
                    PanelSource::Remote(query) => remote.ok_or_else(|| "接続先が見つかりません".to_owned())
                        .and_then(|agent| agent.session_hooks(&query.thread))
                        .map(|data| hooks::prepare_configured_rows(data.hooks, &data.home)),
                };
                (reader, rows)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.right_panel.hooks;
                state.reader = Some(reader);
                state.reading = false;
                if state.source.as_ref() == Some(&source) && !state.stale {
                    match rows {
                        Ok(rows) => {
                            state.rows = rows;
                            state.error = false;
                        }
                        Err(error) => {
                            hisyocode_core::dlog::err("remote.session_hooks", &error);
                            state.error = true;
                        }
                    }
                    root.notify_right_panel(cx);
                } else {
                    root.sync_session_hooks(cx);
                }
            });
        }).detach();
    }

    pub(in crate::root) fn panel_turns(&self) -> impl DoubleEndedIterator<Item = (&Turn, &[TurnItem])> {
        let archived = self.history_hooks();
        self.panel_session().into_iter().flat_map(move |session| {
            session.turns.iter().enumerate().map(move |(pos, turn)| {
                let items = archived.and_then(|hooks| hooks.get(&pos)).map_or(turn.items.as_slice(), |items| items);
                (turn, items)
            })
        })
    }

    fn thread_context_breakdown_visible(&self) -> bool {
        self.thread_info_open || self.context_gauge_hovered
            || !self.thread_info_card_collapsed()
                && self.show_thread_info_card(false)
                && !self.fill.prefs.thread_info.hidden.contains(&super::ThreadInfoItem::Model)
    }

    pub(in crate::root) fn thread_context_breakdown(&self) -> Option<&session_prompts::ContextBreakdown> {
        let state = &self.right_panel.prompts;
        let source = self.prompt_source()?;
        state.source.as_ref().is_some_and(|loaded| loaded.same_thread(&source))
            .then_some(state.data.context_breakdown.as_ref())
            .flatten()
            .filter(|data| !data.categories.is_empty())
    }

    fn prompt_source(&self) -> Option<PanelSource<session_prompts::Query>> {
        if self.displaying_hermes() {
            return None;
        }
        let session = self.panel_session()?;
        let provider = session_prompts::Query::provider(&session.agent)?;
        if let Some(remote) = self.panel_remote_thread() {
            return Some(PanelSource::Remote(remote));
        }
        let info = self.live.thread_info(&session.id.0);
        Some(PanelSource::Local(session_prompts::Query {
            provider,
            location: self.live.session_location(session),
            cwd: session.cwd.clone(),
            thread: info.map_or_else(|| session.id.0.clone(), |info| info.thread_id.0.clone()),
            native_id: info.and_then(|info| info.native_session_id.clone()),
        }))
    }

    pub(in crate::root) fn sync_session_prompts(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Prompts) && !self.thread_context_breakdown_visible() {
            return;
        }
        let source = self.prompt_source();
        let active_view = self.panel_tab() == Some(PanelTab::Prompts)
            || self.thread_info_open || self.context_gauge_hovered;
        let interval = if active_view {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(10)
        };
        let session_stamp = self.panel_session().map(|session| PromptSessionStamp {
            id: session.id.0.clone(),
            turns: session.turns.len(),
            updated_at: session.updated_at,
            last_turn_active: session.turns.last().is_some_and(|turn| turn.status.is_active()),
        });
        let remote = match &source {
            Some(PanelSource::Remote(source)) => self.panel_remote_agent(source),
            _ => None,
        };
        let state = &mut self.right_panel.prompts;
        if state.source != source {
            if !state.source.as_ref().zip(source.as_ref()).is_some_and(|(old, new)| old.same_thread(new)) {
                state.data = Prompts::default();
                state.error = false;
                state.read_stamp = None;
            }
            state.source = source.clone();
            state.checked_at = None;
        }
        if state.reading || state.checked_at.is_some_and(|at| at.elapsed() < interval) {
            return;
        }
        if !active_view
            && state.checked_at.is_some()
            && state.read_stamp.is_some()
            && state.read_stamp == session_stamp
        {
            return;
        }
        let Some(source) = source else { return };
        let home = self.term_base.clone();
        let filesystems = self.right_panel.filesystems.clone();
        let mut reader = state.reader.take().unwrap_or_default();
        state.reading = true;
        cx.spawn(async move |view, cx| {
            let query = source.clone();
            let (reader, data) = cx.background_executor().spawn(async move {
                let data = match query {
                    PanelSource::Local(query) => {
                        let home = home.unwrap_or_else(hisyocode_core::sys::home_dir);
                        filesystems.resolve(home.clone(), &query.location)
                            .ok_or_else(|| "設定を読めません".to_owned())
                            .map(|fs| reader.read(&home, &query, &fs))
                    }
                    PanelSource::Remote(query) => remote.ok_or_else(|| "接続先が見つかりません".to_owned())
                        .and_then(|agent| agent.session_prompts(&query.thread)),
                };
                (reader, data)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.right_panel.prompts;
                state.reader = Some(reader);
                state.reading = false;
                if state.source.as_ref() != Some(&source) {
                    root.sync_session_prompts(cx);
                    return;
                }
                let first_read = state.checked_at.replace(Instant::now()).is_none();
                let changed = match data {
                    Ok(data) => {
                        state.read_stamp = session_stamp;
                        let recovered = std::mem::take(&mut state.error);
                        if state.data != data || recovered {
                            state.data = data;
                            true
                        } else {
                            false
                        }
                    }
                    Err(error) if !state.error => {
                        hisyocode_core::dlog::err("session_prompts.panel_error", &error);
                        state.error = true;
                        true
                    }
                    Err(_) => false,
                };
                if changed || first_read {
                    if root.panel_tab() == Some(PanelTab::Prompts) {
                        root.notify_right_panel(cx);
                    }
                    if root.thread_context_breakdown_visible() {
                        cx.notify();
                    }
                }
            });
        }).detach();
    }

    fn render_prompts_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut body = panel_scroll("session-prompts").gap(theme::SP_1);
        let editable = self.provider_config_query().is_some();
        if editable {
            body = body.child(crate::root::command_button(cx, "instructions.edit", self.label("指示ファイルを編集"), theme));
        }
        let Some(thread) = self.panel_key() else {
            return body.into_any_element();
        };
        let state = &self.right_panel.prompts;
        if state.error {
            body = body.child(div().py(theme::SP_2).child(
                ui::error_banner_shell(theme).id("prompts-error").child("指示文を読み込めませんでした")));
        }
        let data = &state.data;
        if !data.instructions.is_empty() {
            body = body.child(prompt_heading("prompt-instructions", "指示ファイル", theme));
            for file in data.instructions.iter() {
                let key = (thread.clone(), format!("prompt-file:{}", file.source));
                let condition = session_prompts::application(Path::new(&file.source), &file.text);
                body = body.child(prompt_row(
                    key, file.source.clone(), std::iter::once((None, file.text.as_ref())),
                    "prompt-file", self, theme, cx,
                )).when(!matches!(&condition, session_prompts::Application::Always), |body| {
                    body.child(super::provider_config::application_label(self, condition))
                });
            }
        }
        let mut turns: BTreeMap<_, _> = data.turns.iter().map(|turn| {
            let prompts = turn.context.iter().map(|prompt| {
                let event = match prompt {
                    InjectedPrompt::Hook(context) => Some(context.event.as_str()),
                    InjectedPrompt::Text(_) => None,
                };
                (event, prompt.text())
            }).collect::<Vec<_>>();
            (turn.number, (turn.timestamp.as_deref(), prompts))
        }).collect();
        for (turn, items) in self.panel_turns() {
            for item in items {
                if let TurnItem::HookContext(context) = item {
                    let (_, prompts) = turns.entry(turn.index as usize + 1).or_default();
                    let prompt = (Some(context.event.as_str()), context.text.as_str());
                    if !prompts.contains(&prompt) {
                        prompts.push(prompt);
                    }
                }
            }
        }
        if turns.is_empty() && data.instructions.is_empty() && !state.error {
            if self.prompt_source().is_some() && state.checked_at.is_none() {
                body = body.child(ui::empty_message(Some(self.label("読み込み中").into()), theme));
            } else if !editable {
                body = body.child(ui::empty_message(None, theme));
            }
        }
        if !turns.is_empty() {
            body = body.child(prompt_heading("prompt-turns", "ターンごとの追加プロンプト", theme));
            for (number, (timestamp, prompts)) in turns {
                let key = (thread.clone(), format!("prompt-turn:{number}"));
                let mut title = format!("ターン {number}");
                if let Some(at) = timestamp {
                    title.push_str(" · ");
                    title.push_str(&at.replace('T', " "));
                }
                body = body.child(prompt_row(
                    key, title, prompts.into_iter(), "prompt-turn",
                    self, theme, cx,
                ));
            }
        }
        body.into_any_element()
    }

}

#[cfg(test)]
mod tests;
